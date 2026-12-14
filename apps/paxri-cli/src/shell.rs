//! Interactive local console for a gateway-hosted PTY.
use anyhow::{Context, Result, bail, ensure};
use std::io::IsTerminal;
use tokio::io::{AsyncReadExt, AsyncWrite, AsyncWriteExt};
use paxri_control::terminal::{Frame, Size, exec::Invocation};
mod capture;
mod history;
mod modes;
use paxri_client::terminal_forwarding as forwarding;
mod sessions;
use paxri_args::ShellOptions;
#[cfg(unix)]
mod unix;
#[cfg(unix)]
use unix as platform;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows as platform;

pub(super) fn terminal_columns() -> Option<usize> {
    terminal_size().map(|size| usize::from(size.cols))
}

pub(super) fn terminal_size() -> Option<Size> {
    platform::size().ok()
}

pub async fn pipe(ipc: &paxri_control::Endpoint, peer: String, invocation: Invocation) -> Result<u32> {
    let stream = paxri_control::open_pipe(ipc, peer, invocation).await?;
    pipe_io(stream).await
}

pub(super) async fn pipe_io(stream: impl tokio::io::AsyncRead + AsyncWrite + Unpin) -> Result<u32> {
    let stdout: Box<dyn AsyncWrite + Unpin> = if std::io::stdout().is_terminal() {
        Box::new(tokio::io::stdout())
    } else {
        Box::new(crate::stdio::output()?)
    };
    paxri_control::terminal::pipe::client(
        stream,
        crate::stdio::input()?,
        stdout,
        crate::stdio::error()?,
    )
    .await
}

pub async fn run(ipc: &paxri_control::Endpoint, peer: Option<String>, invocation: Option<Invocation>, options: ShellOptions) -> Result<u32> {
    if options.list_shells {
        sessions::list_shells(ipc, peer.as_deref()).await?;
        return Ok(0);
    }
    if options.list {
        sessions::list(ipc, peer.as_deref()).await?;
        return Ok(0);
    }
    let console_output = std::io::stdout().is_terminal();
    let attached = std::io::stdin().is_terminal() && console_output;
    ensure!(
        attached || invocation.is_some(),
        "Open a terminal window to start an interactive shell"
    );
    let size = if console_output {
        platform::size()?
    } else {
        Size { rows: 24, cols: 80 }
    };
    let managed_shell = invocation.is_none();
    let (socket, replay, _forwarding) = match invocation {
        Some(command) => (paxri_control::open_pty(ipc, peer.clone().context("Missing command target")?, size, Some(command)).await?, Vec::new(), None),
        None => sessions::open(options, ipc, peer.as_deref(), size).await?,
    };
    #[cfg(unix)]
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    #[cfg(unix)]
    let mut hangup = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())?;
    let _mode = attached.then(platform::RawMode::enter).transpose()?;
    let (mut reader, mut writer) = tokio::io::split(socket);
    let (replies, mut terminal_replies) = tokio::sync::mpsc::channel(4);
    let detached = std::cell::Cell::new(false);
    let send = async {
        if !attached {
            let mut input = crate::stdio::input()?;
            let mut bytes = [0; paxri_control::terminal::TERMINAL_READ_BYTES];
            let mut open = true;
            loop {
                let data = tokio::select! {
                    biased;
                    reply = terminal_replies.recv() => reply.context("terminal reply channel closed")?,
                    read = input.read(&mut bytes), if open => {
                        let n = read?;
                        if n == 0 {
                            // The PTY can still issue queries and send output after local EOF.
                            open = false;
                            continue;
                        }
                        bytes[..n].to_vec()
                    }
                };
                Frame::Data(data).write(&mut writer).await?;
            }
        }
        let mut changes = platform::Resize::new()?;
        let mut input = platform::Input::new();
        let mut escapes = sessions::Escapes::new();
        // The window may have changed while connecting.
        let mut current = platform::size()?;
        if current != size {
            Frame::Resize(current).write(&mut writer).await?;
        }
        loop {
            let frame = tokio::select! {
                data = input.next() => {
                    let Some(bytes) = data? else { return Ok(0); };
                    if managed_shell {
                        let (bytes, detach) = escapes.input(&bytes);
                        if !bytes.is_empty() { Frame::Data(bytes).write(&mut writer).await?; }
                        if detach {
                            detached.set(true);
                            return Ok(0);
                        }
                        continue;
                    }
                    Frame::Data(bytes)
                }
                result = changes.next() => {
                    result?;
                    let next = platform::size()?;
                    if next == current { continue; }
                    current = next;
                    Frame::Resize(next)
                }
            };
            frame.write(&mut writer).await?;
        }
    };
    let receive = async {
        let mut capture = (!attached).then(|| capture::RedirectedTerminal::new(size));
        let mut output: Box<dyn AsyncWrite + Unpin> = if console_output {
            Box::new(tokio::io::stdout())
        } else {
            Box::new(crate::stdio::output()?)
        };
        #[cfg(windows)]
        let mut pending = Vec::new();
        let mut restore = history::Restore::default();
        let mut modes = (managed_shell && attached).then(modes::ConsoleModes::default);
        if !replay.is_empty() {
            let replay = restore.history(&replay);
            if let Some(modes) = &mut modes { modes.observe(&replay); }
            #[cfg(unix)]
            output.write_all(&replay).await?;
            #[cfg(windows)]
            windows::write_console(&mut output, &mut pending, &replay).await?;
            output.flush().await?;
        }
        loop {
            match Frame::read(&mut reader)
                .await
                .context("remote terminal disconnected")?
            {
                Frame::Data(bytes) => {
                    let bytes = restore.live(&bytes);
                    if let Some(modes) = &mut modes { modes.observe(&bytes); }
                    if let Some(term) = &mut capture {
                        let reply = term.replies(&bytes);
                        if !reply.is_empty() {
                            replies.send(reply).await?;
                        }
                    }
                    #[cfg(unix)]
                    output.write_all(&bytes).await?;
                    #[cfg(windows)]
                    if console_output {
                        windows::write_console(&mut output, &mut pending, &bytes).await?;
                    } else {
                        output.write_all(&bytes).await?;
                    }
                    output.flush().await?;
                }
                Frame::Exit(code) => return Ok(code),
                Frame::Resize(_) => bail!("unexpected resize from terminal host"),
            }
        }
    };
    let session = async {
        tokio::select! { biased; result = receive => result, result = send => result }
    };
    #[cfg(unix)]
    let result = tokio::select! { result = session => result, _ = terminate.recv() => Ok(143), _ = hangup.recv() => Ok(129) };
    #[cfg(windows)]
    let result = session.await;
    drop(_mode);
    if detached.get() {
        let target = peer.map_or(String::new(), |p| format!(" {p}"));
        eprintln!("Detached. List sessions with paxri shell{target} --list.");
    }
    result
}
