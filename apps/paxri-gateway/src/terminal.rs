//! Host paired terminal sessions and piped commands under the gateway account.
pub(crate) mod forwarding;
mod pipe;
mod tools;
pub(crate) use tools::SessionTools;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub(crate) use windows::launch_if_requested;

use crate::STREAM_TIMEOUT;
use anyhow::{Result, bail};
use paxri_config::{Config, shell::Shell};
use paxri_core::StreamKind;
use paxri_terminal::{
    self as wire, Frame, Size,
    exec::Invocation,
    pty::{CommandBuilder, Output, Session},
};
use std::sync::Arc;
use tokio::{
    io::AsyncWriteExt,
    sync::{Semaphore, watch},
    time::timeout,
};

pub use paxri_terminal::{open, open_shell};

pub(super) fn capabilities() -> paxri_config::DeviceCapabilities {
    let exec = crate::account::can_launch();
    #[cfg(unix)]
    let shell = exec && std::path::Path::new(&CommandBuilder::new_default_prog().get_shell()).is_file();
    #[cfg(windows)]
    let shell = exec && windows::has_shell();
    let forwarding = cfg!(unix) && shell && crate::account::is_standard_user().unwrap_or(false);
    paxri_config::DeviceCapabilities { shell, exec, managed_terminals: shell, shell_selection: shell, terminal_heartbeat: shell, terminal_forwarding: forwarding, terminal_forwarding_info: forwarding, forward_rules: Some(true), create_forward_rules: true, create_paused_forwards: true, udp_forwarding: true, dual_forwarding: true, ..Default::default() }
}

pub(super) async fn watch_capabilities(transport: Arc<paxri_native::gateway::NativeTransport>) {
    loop {
        tokio::time::sleep(std::time::Duration::from_secs(10)).await;
        if let Ok(available) = tokio::task::spawn_blocking(capabilities).await {
            transport.set_capabilities(available);
        }
    }
}

pub(super) async fn managed_shell(
    tools: SessionTools,
    caller: String,
    forwards: bool,
    shell: Shell,
) -> Result<CommandBuilder> {
    anyhow::ensure!(crate::account::can_launch(), "No regular shell account is configured on this gateway");
    anyhow::ensure!(!forwards || crate::account::is_standard_user()?,
        "Desktop socket forwarding requires a regular gateway account");
    command_for(None, shell, &tools, &caller).await
}

async fn command_for(
    invocation: Option<Invocation>,
    choice: Shell,
    tools: &SessionTools,
    caller_id: &str,
) -> Result<CommandBuilder> {
    #[cfg(unix)]
    let selected = choice.program();
    #[cfg(unix)]
    if !crate::account::is_standard_user()? {
        return crate::account::unix::command(invocation, selected.as_deref(), caller_id);
    }
    let mut builder = match invocation {
        Some(Invocation::Program { program, args }) => {
            let mut builder = CommandBuilder::new(program);
            builder.args(args);
            builder
        }
        #[cfg(windows)]
        Some(Invocation::Shell { script }) => windows::shell_command(Some(&script), Shell::Default).await?,
        #[cfg(windows)]
        None => windows::shell_command(None, choice).await?,
        #[cfg(unix)]
        default_or_script => {
            let mut shell = CommandBuilder::new_default_prog();
            if let Some(Invocation::Shell { script }) = default_or_script {
                shell = CommandBuilder::new(shell.get_shell());
                shell.arg("-c");
                shell.arg(script);
            } else if let Some(path) = &selected {
                shell.env("SHELL", path);
            }
            shell
        }
    };
    tools.apply(&mut builder, caller_id);
    #[cfg(windows)]
    if let Some(home) = std::env::var_os("USERPROFILE") {
        builder.cwd(home);
    }
    Ok(builder)
}

#[derive(Debug)]
pub(super) struct Terminals {
    config: watch::Receiver<Arc<Config>>,
    tools: SessionTools,
    slots: Arc<Semaphore>,
}

impl Terminals {
    pub(super) fn new(
        config: watch::Receiver<Arc<Config>>,
        tools: SessionTools,
        slots: Arc<Semaphore>,
    ) -> Self {
        Self {
            config,
            tools,
            slots,
        }
    }

    pub async fn serve(
        &self,
        id: String,
        kind: StreamKind,
        stream: impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    ) -> Result<()> {
        let allowed = |cfg: &Config| cfg.allows_commands(&id);
        let mut config = self.config.clone();
        let (mut recv, mut send) = tokio::io::split(stream);
        let size = if kind == StreamKind::Pipe {
            None
        } else {
            Some(timeout(STREAM_TIMEOUT, Size::read(&mut recv)).await??)
        };
        let admission = if !allowed(&config.borrow_and_update()) {
            Err(wire::DENIED)
        } else if !crate::account::can_launch() {
            Err(wire::PRIVILEGED)
        } else {
            self.slots.try_acquire().map_err(|_| wire::BUSY)
        };
        let _slot = match admission {
            Ok(slot) => slot,
            Err(code) => {
                send.write_u8(code).await?;
                send.shutdown().await?;
                return Ok(());
            }
        };
        let invocation = timeout(STREAM_TIMEOUT, Invocation::read(&mut recv)).await??;
        let command = command_for(Some(invocation), Shell::Default, &self.tools, &id).await;
        let Some(size) = size else {
            return pipe::serve(command, recv, send, config, &id).await;
        };
        let latest = config.clone();
        let peer_id = id.clone();
        let prepared = tokio::task::spawn_blocking(move || {
            let config = latest.borrow();
            if !config.allows_commands(&peer_id) {
                return Err(wire::DENIED);
            }
            command
                .and_then(|cmd| Session::spawn(cmd, size.into()))
                .map_err(|e| {
                    log::warn!("start native terminal: {e:#}");
                    wire::UNAVAILABLE
                })
        })
        .await?;
        match prepared {
            Ok((session, output)) if allowed(&config.borrow_and_update()) => {
                send.write_u8(wire::READY).await?;
                let input = async {
                    loop {
                        match Frame::read(&mut recv).await? {
                            Frame::Data(bytes) => {
                                if session.input.send(bytes).await.is_err() {
                                    // The shell is exiting. The output task still owns its trailing bytes and status.
                                    return std::future::pending().await;
                                }
                            }
                            Frame::Resize(size) => session.resize(size.into()),
                            Frame::Exit(_) => {
                                return Err(anyhow::anyhow!(
                                    "unexpected exit from terminal client"
                                ));
                            }
                        }
                    }
                };
                let stream_output = async {
                    loop {
                        match output.recv().await? {
                            Output::Bytes(bytes) | Output::Replay(bytes) => Frame::Data(bytes).write(&mut send).await?,
                            Output::Exited(result) => {
                                return Frame::Exit(result?.exit_code()).write(&mut send).await;
                            }
                            Output::Error(error) => bail!("terminal I/O: {error}"),
                        }
                    }
                };
                let result = tokio::select! {
                    biased;
                    _ = config.wait_for(|cfg| !allowed(cfg)) => Ok(()),
                    result = stream_output => result,
                    result = input => result,
                };
                drop(session);
                result?;
            }
            Ok(_) => send.write_u8(wire::DENIED).await?,
            Err(code) => send.write_u8(code).await?,
        }
        send.shutdown().await?;
        Ok(())
    }
}
