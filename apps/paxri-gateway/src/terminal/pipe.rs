use anyhow::{Context, Result, bail};
use paxri_config::Config;
use paxri_terminal::{self as wire, pipe, pty::CommandBuilder};
use std::{io, process::Stdio, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    process::{Child, ChildStdin, Command},
    sync::watch,
};

mod cleanup;

const MAX_DISCONNECT_CLEANUP: Duration = Duration::from_secs(10);

struct Process {
    child: Child,
    #[cfg(windows)]
    job: std::os::windows::io::OwnedHandle,
}

impl Process {
    fn spawn(builder: CommandBuilder) -> Result<Self> {
        let (program, args) = builder
            .get_argv()
            .split_first()
            .context("missing pipe program")?;
        let mut cmd = Command::new(program);
        #[cfg(unix)]
        if !crate::account::is_standard_user()? { cmd.env_clear(); }
        cmd.env_remove("PAXRI_IPC").args(args)
            .envs(builder.iter_full_env_as_str())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        // Keep native (possibly non-UTF-8) session paths intact.
        for key in ["PATH", "PAXRI_IPC"] {
            if let Some(value) = builder.get_env(key) {
                cmd.env(key, value);
            }
        }
        if let Some(home) = builder
            .get_cwd()
            .map(std::path::PathBuf::from)
            .or_else(std::env::home_dir)
        {
            cmd.current_dir(home);
        }
        #[cfg(unix)]
        cmd.process_group(0);
        #[cfg(windows)]
        cmd.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
        let child = cmd.spawn()?;
        #[cfg(windows)]
        let job = super::windows::pipe_job(&child)?;
        Ok(Self {
            child,
            #[cfg(windows)]
            job,
        })
    }

    async fn exchange(
        &mut self,
        recv: &mut (impl AsyncRead + Unpin),
        send: &mut (impl AsyncWrite + Unpin),
    ) -> Result<()> {
        let stdin = self.child.stdin.take().context("missing command stdin")?;
        send.write_u8(wire::READY).await?;
        send.flush().await?;
        tokio::select! {
            result = drain_output(&mut self.child, send) => result,
            result = forward_input(recv, stdin) => result,
        }
    }

    async fn finish_disconnected(&mut self) {
        // exchange has closed stdin. Keep both output pipes readable while the
        // command saves partial work, even if its cleanup writes diagnostics.
        #[cfg(unix)]
        if let Some(pid) = self.child.id().and_then(|id| rustix::process::Pid::from_raw(id as i32))
        {
            let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::TERM);
        }
        let (Some(mut stdout), Some(mut stderr)) = (self.child.stdout.take(), self.child.stderr.take()) else {
            return;
        };
        let discard = async {
            let (mut out, mut err) = (tokio::io::sink(), tokio::io::sink());
            let _ = tokio::join!(
                tokio::io::copy(&mut stdout, &mut out),
                tokio::io::copy(&mut stderr, &mut err),
            );
        };
        let finished = tokio::time::timeout(MAX_DISCONNECT_CLEANUP, cleanup::wait_for_exit(self));
        tokio::pin!(finished);
        tokio::select! {
            _ = &mut finished => {}
            _ = discard => { let _ = finished.await; }
        }
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        // The leader is reaped only after both output pipes drain. Its group can
        // still contain a foreground program launched through a shell.
        if let Some(_id) = self.child.id() {
            #[cfg(unix)]
            if let Some(pid) = rustix::process::Pid::from_raw(_id as i32) {
                let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
            }
            #[cfg(windows)]
            unsafe {
                use std::os::windows::io::AsRawHandle;
                windows_sys::Win32::System::JobObjects::TerminateJobObject(
                    self.job.as_raw_handle(),
                    1,
                );
            }
        }
    }
}

pub(super) async fn serve(
    builder: Result<CommandBuilder>,
    mut recv: impl AsyncRead + Unpin,
    mut send: impl AsyncWrite + Unpin,
    mut config: watch::Receiver<Arc<Config>>,
    peer: &str,
) -> Result<()> {
    let started = {
        let cfg = config.borrow_and_update();
        if cfg.allows_commands(peer) {
            builder.and_then(Process::spawn).map_err(|e| {
                log::warn!("start piped command: {e:#}");
                wire::UNAVAILABLE
            })
        } else {
            Err(wire::DENIED)
        }
    };
    let mut process = match started {
        Ok(process) => process,
        Err(code) => {
            send.write_u8(code).await?;
            send.shutdown().await?;
            return Ok(());
        }
    };
    tokio::select! {
        biased;
        _ = config.wait_for(|cfg| !cfg.allows_commands(peer)) => Ok(()),
        result = async {
            let result = process.exchange(&mut recv, &mut send).await;
            if result.is_err() && process.child.id().is_some() {
                process.finish_disconnected().await;
            }
            result
        } => result,
    }
}

async fn forward_input(input: &mut (impl AsyncRead + Unpin), stdin: ChildStdin) -> Result<()> {
    let mut stdin = Some(stdin);
    let mut buf = vec![0; wire::MAX_DATA];
    loop {
        let n = pipe::read_chunk(input, &mut buf).await?;
        if n == 0 {
            drop(stdin);
            // EOF on the transport itself cancels a command even after stdin EOF.
            input.read_u8().await?;
            bail!("unexpected data after stdin EOF");
        }
        if let Some(dest) = &mut stdin
            && let Err(e) = dest.write_all(&buf[..n]).await
        {
            if e.kind() != io::ErrorKind::BrokenPipe {
                return Err(e.into());
            }
            stdin = None;
        }
    }
}

async fn drain_output(child: &mut Child, send: &mut (impl AsyncWrite + Unpin)) -> Result<()> {
    let stdout = child.stdout.as_mut().context("missing command stdout")?;
    let stderr = child.stderr.as_mut().context("missing command stderr")?;
    let (mut out_open, mut err_open) = (true, true);
    let mut out = vec![0; wire::MAX_DATA];
    let mut err = vec![0; wire::MAX_DATA];
    while out_open || err_open {
        let (kind, bytes) = tokio::select! {
            n = stdout.read(&mut out), if out_open => (pipe::STDOUT, &out[..n?]),
            n = stderr.read(&mut err), if err_open => (pipe::STDERR, &err[..n?]),
        };
        if bytes.is_empty() {
            if kind == pipe::STDOUT {
                out_open = false
            } else {
                err_open = false
            }
        } else {
            send.write_u8(kind).await?;
            pipe::write_chunk(send, bytes).await?;
        }
    }
    let status = child.wait().await?;
    #[cfg(unix)]
    let code = {
        use std::os::unix::process::ExitStatusExt;
        status
            .code()
            .unwrap_or_else(|| 128 + status.signal().unwrap_or(0))
    };
    #[cfg(windows)]
    let code = status.code().unwrap_or(1);
    send.write_u8(pipe::EXIT).await?;
    send.write_u32(code as u32).await?;
    send.shutdown().await?;
    Ok(())
}
