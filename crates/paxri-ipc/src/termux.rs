//! Termux AppShell hosts for interactive sessions and one-shot commands.
mod forwarding;
mod worker;
use anyhow::{Context, Result, bail, ensure};
use paxri_control::terminal::{
    self, Frame, Size,
    exec::Invocation,
    host::Command,
    pty::{CommandBuilder, ExitStatus, Output, Session},
};
use paxri_control::{ControlStream, Endpoint, StreamAcceptor, shell_forwarding::ProxyDisplay};
use std::{net::Ipv4Addr, pin::Pin, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    task::JoinSet,
    time::timeout,
};
pub use forwarding::{Controller, Forwarding};
pub use worker::CommandPool;

const START: Duration = Duration::from_secs(10);
const PROOF: usize = 64; // 32 random bytes encoded as ASCII for the Android intent.
pub type Launch = fn(u16, &str) -> Result<()>;

type Request = Pin<Box<dyn Future<Output = Result<()>> + Send>>;
pub type Handler = Arc<dyn Fn(ControlStream) -> Request + Send + Sync>;

const LOGIN: u8 = 0;
const EXEC: u8 = 1;
const PIPE: u8 = 2;
const WORKER: u8 = 3;
const FORWARDED_LOGIN: u8 = 4;

enum Task {
    Login(Size),
    ForwardedLogin(Size, bool, Option<ProxyDisplay>),
    Command(Option<Size>, Invocation),
}

impl Task {
    async fn write(&self, stream: &mut TcpStream) -> Result<()> {
        let (mode, size) = match self {
            Self::Login(size) => (LOGIN, Some(*size)),
            Self::ForwardedLogin(size, ..) => (FORWARDED_LOGIN, Some(*size)),
            Self::Command(size, _) => (if size.is_some() { EXEC } else { PIPE }, *size),
        };
        stream.write_u8(mode).await?;
        if let Some(size) = size {
            size.write(stream).await?;
        }
        if let Self::ForwardedLogin(_, agent, display) = self {
            terminal::managed::write(stream, &(agent, display)).await?;
        }
        if let Self::Command(_, invocation) = self {
            invocation.write(stream).await?;
        }
        Ok(())
    }

    async fn read(stream: &mut TcpStream, mode: u8) -> Result<Self> {
        match mode {
            LOGIN => Ok(Self::Login(Size::read(stream).await?)),
            FORWARDED_LOGIN => {
                let size = Size::read(stream).await?;
                let (agent, display) = terminal::managed::read(stream).await?;
                Ok(Self::ForwardedLogin(size, agent, display))
            }
            EXEC => Ok(Self::Command(
                Some(Size::read(stream).await?),
                Invocation::read(stream).await?,
            )),
            PIPE => Ok(Self::Command(None, Invocation::read(stream).await?)),
            _ => bail!("Unknown Termux task"),
        }
    }
}

pub struct Host {
    terminal: ControlStream,
    requests: Box<dyn StreamAcceptor>,
    _lease: Option<tokio::sync::oneshot::Sender<()>>,
}

// Both ends scope their request tasks to the PTY. Dropping this future also
// cancels active transfers and requests that are still waiting for a peer.
async fn requests(listener: &mut dyn StreamAcceptor, handle: Handler) -> Result<()> {
    let mut tasks = JoinSet::new();
    loop {
        tokio::select! {
            _ = tasks.join_next(), if !tasks.is_empty() => {}
            next = listener.accept_stream(), if tasks.len() < paxri_config::limits::DEFAULT_MAX_MANAGEMENT_CONNECTIONS => {
                let Some(stream) = next? else { return Ok(()) };
                tasks.spawn(handle(stream));
            }
        }
    }
}

/// The gateway owns the listener until the intended task arrives. Each side proves
/// knowledge of a different half of the ticket before any terminal data is exchanged.
async fn authenticate(listener: TcpListener, ticket: &[u8]) -> Result<TcpStream> {
    loop {
        let (mut stream, _) = listener.accept().await?;
        let mut proof = [0; PROOF];
        if !matches!(
            timeout(Duration::from_millis(500), stream.read_exact(&mut proof)).await,
            Ok(Ok(_))
        ) || proof != ticket[..PROOF]
        {
            continue;
        }
        drop(listener);
        stream.set_nodelay(true)?;
        stream.write_all(&ticket[PROOF..]).await?;
        return Ok(stream);
    }
}

async fn accept(listener: TcpListener, ticket: &[u8], task: Task, cli: bool) -> Result<Host> {
    let stream = authenticate(listener, ticket).await?;
    open_task(stream, task, cli).await
}

async fn open_task(mut stream: TcpStream, task: Task, cli: bool) -> Result<Host> {
    task.write(&mut stream).await?;
    stream.write_u8(u8::from(cli)).await?;
    // The first stream is reserved for the child. Forwarded logins reserve
    // the second stream for attachment updates before accepting requests.
    let mut requests = crate::pipe_server(stream);
    let mut terminal = requests
        .accept_stream()
        .await?
        .context("Missing Termux stream")?;
    ensure!(
        terminal.read_u8().await? == terminal::READY,
        "Could not start the Termux process"
    );
    Ok(Host {
        terminal,
        requests: Box::new(requests),
        _lease: None,
    })
}

pub async fn start(
    launch: Launch,
    size: Size,
    handler: Option<Handler>,
    forwarding: Option<Forwarding>,
) -> Result<((Session, async_channel::Receiver<Output>), Option<Controller>)> {
    let (host, controller) = timeout(START, async {
        let task = match &forwarding {
            Some(f) => Task::ForwardedLogin(size, f.agent.is_some(), f.display),
            None => Task::Login(size),
        };
        let mut host = open_task(launch_task(launch).await?, task, handler.is_some()).await?;
        let controller = if forwarding.is_some() {
            Some(Controller::open(&mut host).await?)
        } else {
            None
        };
        anyhow::Ok((host, controller))
    }).await.context("Termux did not respond. Open Termux and set allow-external-apps=true in ~/.termux/termux.properties, then run termux-reload-settings.")??;
    let handler = match forwarding {
        Some(f) => Some(f.handler(handler)),
        None => handler,
    };
    Ok((proxy(host, handler), controller))
}

async fn listen() -> Result<(TcpListener, u16, String)> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let mut random = [0; PROOF];
    getrandom::fill(&mut random)
        .map_err(|_| anyhow::anyhow!("Creating a Termux session ticket failed"))?;
    let ticket = random
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>();
    let port = listener.local_addr()?.port();
    Ok((listener, port, ticket))
}

async fn launch_task(launch: Launch) -> Result<TcpStream> {
    let (listener, port, ticket) = listen().await?;
    let ticket = tokio::task::spawn_blocking(move || {
        launch(port, &ticket)?;
        anyhow::Ok(ticket)
    })
    .await??;
    authenticate(listener, ticket.as_bytes()).await
}

impl Host {
    /// A peer disconnect closes the child's input stream and allows bounded cleanup.
    /// Revocation drops the whole multiplex connection, cancelling the child immediately.
    pub async fn relay(
        mut self,
        mut peer: impl AsyncRead + AsyncWrite + Unpin,
        handler: Option<Handler>,
    ) -> Result<()> {
        peer.write_u8(terminal::READY).await?;
        let (mut input, mut output) = tokio::io::split(peer);
        let (mut reader, mut writer) = tokio::io::split(self.terminal);
        let cli = async {
            if let Some(handler) = handler {
                requests(self.requests.as_mut(), handler).await?;
            }
            Ok::<_, anyhow::Error>(())
        };
        let response = async {
            tokio::io::copy(&mut reader, &mut output).await?;
            output.shutdown().await
        };
        tokio::pin!(response);
        tokio::select! {
            result = &mut response => result?,
            _ = tokio::io::copy(&mut input, &mut writer) => {
                // The child may have exited while the peer was still uploading.
                // Preserve a buffered exit frame and allow for the 10s pipe cleanup.
                let _ = writer.shutdown().await;
                timeout(Duration::from_secs(11), response).await??
            }
            Err(error) = cli => return Err(error),
        };
        Ok(())
    }
}

fn proxy(mut host: Host, handler: Option<Handler>) -> (Session, async_channel::Receiver<Output>) {
    let (session, input, sizes) = Session::channels();
    let (tx, events) = async_channel::bounded(32);
    tokio::spawn(async move {
        let cli = async {
            if let Some(handler) = handler {
                requests(host.requests.as_mut(), handler).await?;
            }
            Ok(())
        };
        let result = tokio::select! {
            _ = tx.closed() => return,
            result = terminal::client(host.terminal, input, sizes, &tx) => result,
            // On normal disconnect the PTY can still have a buffered exit frame.
            Err(error) = cli => Err(error),
        };
        let status = result
            .map(ExitStatus::with_exit_code)
            .map_err(std::io::Error::other);
        let _ = tx.send(Output::Exited(status)).await;
    });
    (session, events)
}

#[cfg(target_os = "android")]
pub fn run(port: u16) -> Result<()> {
    use std::io::Read;
    // Never accept executable names, command text or remote addresses from the caller.
    let mut ticket = [0; PROOF * 2];
    std::io::stdin().read_exact(&mut ticket)?;
    ensure!(
        ticket.iter().all(u8::is_ascii_hexdigit),
        "Invalid Termux ticket"
    );
    let bin = std::path::Path::new("/data/data/com.termux/files/usr/bin");
    let mut command = if bin.join("login").is_file() {
        CommandBuilder::new(bin.join("login"))
    } else {
        let mut cmd = CommandBuilder::new(bin.join("bash"));
        cmd.args(["-l", "-i"]);
        cmd
    };
    let shell = std::env::var_os("SHELL")
        .filter(|path| std::path::Path::new(path).starts_with(bin))
        .unwrap_or_else(|| bin.join("sh").into_os_string());
    command.env("SHELL", shell);
    command.cwd(std::env::var_os("HOME").context("Missing Termux home")?);
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(serve(port, &ticket, command))
}

fn temp_dir() -> std::path::PathBuf {
    #[cfg(target_os = "android")]
    return "/data/data/com.termux/files/usr/tmp".into();
    #[cfg(not(target_os = "android"))]
    std::env::temp_dir()
}

// Only this login shell and its children inherit the temporary PATH and socket.
// The executable is the same read-only APK library already running this task.
async fn install_cli(
    cmd: &mut CommandBuilder,
) -> Result<(tempfile::TempDir, Box<dyn StreamAcceptor>)> {
    use std::{
        fs,
        os::unix::fs::{PermissionsExt, symlink},
    };
    let dir = tempfile::Builder::new()
        .prefix("paxri-")
        .tempdir_in(temp_dir())?;
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700))?;
    symlink(std::env::current_exe()?, dir.path().join("paxri"))?;
    let socket = dir.path().join("gateway.sock");
    let listener = crate::bind_shared(&socket, paxri_config::startup::IpcTransport::Socket).await?;
    let mut path = dir.path().as_os_str().to_owned();
    if let Some(inherited) = cmd.get_env("PATH").filter(|s| !s.is_empty()) {
        path.push(":");
        path.push(inherited);
    }
    cmd.env("PATH", path);
    cmd.env("PAXRI_IPC", socket);
    Ok((dir, listener))
}

async fn connect(port: u16, ticket: &[u8]) -> Result<(TcpStream, u8)> {
    let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).await?;
    stream.set_nodelay(true)?;
    stream.write_all(&ticket[..PROOF]).await?;
    let mut answer = [0; PROOF];
    stream.read_exact(&mut answer).await?;
    ensure!(answer == ticket[PROOF..], "Termux session ticket mismatch");
    let mode = stream.read_u8().await?;
    Ok((stream, mode))
}

async fn serve(port: u16, ticket: &[u8], cmd: CommandBuilder) -> Result<()> {
    let (stream, mode) = timeout(START, connect(port, ticket)).await??;
    match mode {
        WORKER => worker::serve(stream, cmd).await,
        LOGIN | FORWARDED_LOGIN => serve_task(stream, mode, cmd).await,
        _ => bail!("Unknown Termux host mode"),
    }
}

async fn serve_task(mut stream: TcpStream, mode: u8, mut cmd: CommandBuilder) -> Result<()> {
    let (task, enable_cli) = timeout(START, async {
        let task = Task::read(&mut stream, mode).await?;
        let cli = stream.read_u8().await? != 0;
        anyhow::Ok((task, cli))
    })
    .await??;
    let (client, mut owner) = crate::pipe_client(stream);
    let cli = Endpoint::new(client);
    let mut stream = cli.open_stream().await?;
    // A missing or read-only Termux temp directory must not prevent login.
    let local = if enable_cli {
        match install_cli(&mut cmd).await {
            Ok(local) => Some(local),
            Err(error) => {
                eprintln!("Termux CLI unavailable: {error:#}");
                None
            }
        }
    } else {
        None
    };
    let endpoints = if let Task::ForwardedLogin(_, agent, display) = task {
        Some(crate::shell::SessionFiles::prepare(&mut cmd, &temp_dir(), agent, display)?)
    } else {
        None
    };
    let forward = async move {
        let tagged = endpoints.is_some();
        let cli_requests = async {
            let Some((_dir, mut listener)) = local else {
                return std::future::pending::<Result<()>>().await;
            };
            let cli = cli.clone();
            requests(
                listener.as_mut(),
                Arc::new(move |mut local| {
                    let cli = cli.clone();
                    Box::pin(async move {
                        let mut remote = forwarding::open_cli(&cli, tagged).await?;
                        tokio::io::copy_bidirectional(&mut local, &mut remote).await?;
                        Ok(())
                    })
                }),
            ).await
        };
        let Some((files, listener)) = endpoints else { return cli_requests.await };
        let mut control = cli.open_stream().await?;
        control.write_u8(terminal::READY).await?;
        tokio::select! {
            result = forwarding::serve(cli.clone(), control, files, listener) => result,
            result = cli_requests => result,
        }
    };
    tokio::pin!(forward);
    let size = match task {
        Task::Login(size) | Task::ForwardedLogin(size, ..) => Some(size),
        Task::Command(size, invocation) => {
            // A command inherits the task environment without running login scripts.
            let shell = cmd
                .get_env("SHELL")
                .context("Missing Termux shell")?
                .to_owned();
            *cmd.get_argv_mut() = vec![shell];
            invocation.apply(&mut cmd);
            size
        }
    };
    let Some(size) = size else {
        let child = match Command::spawn(cmd, None, false) {
            Ok(child) => child,
            Err(e) => {
                stream.write_u8(terminal::UNAVAILABLE).await?;
                stream.shutdown().await?;
                let _ = timeout(START, owner.closed()).await;
                return Err(e);
            }
        };
        let (input, output) = tokio::io::split(stream);
        let result = tokio::select! {
            biased;
            _ = owner.closed() => return Ok(()),
            result = child.serve(input, output) => result,
            result = forward => result,
        };
        // Keep the driver alive until the gateway receives the final frame.
        let _ = timeout(START, owner.closed()).await;
        return result;
    };
    // Both PTY modes must wait for the foreground job before this task exits.
    let (pty, events) = match Session::spawn_managed(cmd, size.into()) {
        Ok(pair) => pair,
        Err(e) => {
            stream.write_u8(terminal::UNAVAILABLE).await?;
            return Err(e);
        }
    };
    stream.write_u8(terminal::READY).await?;
    let (mut reader, mut writer) = tokio::io::split(stream);
    let receive = async {
        loop {
            match Frame::read(&mut reader).await? {
                Frame::Data(bytes) => {
                    if pty.input.send(bytes).await.is_err() {
                        return std::future::pending::<Result<()>>().await;
                    }
                }
                Frame::Resize(size) => pty.resize(size.into()),
                Frame::Exit(_) => return Ok(()),
            }
        }
    };
    let send = async {
        while let Ok(event) = events.recv().await {
            match event {
                Output::Bytes(data) | Output::Replay(data) => {
                    Frame::Data(data).write(&mut writer).await?
                }
                Output::Exited(status) => {
                    Frame::Exit(status?.exit_code()).write(&mut writer).await?;
                    // Keep the multiplex driver alive until the gateway reads
                    // the exit frame and closes the connection.
                    writer.shutdown().await?;
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    return Ok(());
                }
                Output::Error(error) => bail!("{error}"),
            }
        }
        bail!("Termux shell disconnected")
    };
    let result = tokio::select! {
        _ = owner.closed() => Ok(()),
        result = receive => result,
        result = send => result,
        result = forward => result,
    };
    // Dropping the PTY wakes the kill thread. Give it time to reap the foreground job
    // before the short-lived CLI process exits, including when the gateway disappears.
    drop(pty);
    let _ = timeout(Duration::from_secs(3), async {
        while let Ok(event) = events.recv().await {
            if matches!(event, Output::Exited(_)) {
                break;
            }
        }
    })
    .await;
    // The gateway ends a session by closing the local connection.
    match result {
        Err(e)
            if e.downcast_ref::<std::io::Error>().is_some_and(|err| {
                matches!(
                    err.kind(),
                    std::io::ErrorKind::UnexpectedEof
                        | std::io::ErrorKind::ConnectionReset
                        | std::io::ErrorKind::BrokenPipe
                )
            }) =>
        {
            Ok(())
        }
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn command(
        size: Option<Size>,
        invocation: Invocation,
    ) -> Result<tokio::io::DuplexStream> {
        let pool = CommandPool::default();
        let host = pool
            .start(
                "peer",
                spawn_command,
                std::future::pending(),
                size,
                invocation,
                false,
            )
            .await?;
        let (mut client, gateway) = tokio::io::duplex(4096);
        tokio::spawn(async move {
            let _pool = pool;
            host.relay(gateway, None).await
        });
        if size.is_some() {
            assert_eq!(client.read_u8().await?, terminal::READY);
        }
        Ok(client)
    }

    #[tokio::test]
    async fn command_pty_preserves_argv_size_and_status() -> Result<()> {
        timeout(Duration::from_secs(5), async {
            let mut client = command(
                Some(Size { rows: 31, cols: 96 }),
                Invocation::Program {
                    program: "sh".into(),
                    args: [
                        "-c",
                        r#"stty size; printf '<%s>' "$@"; exit 23"#,
                        "sh",
                        "",
                        "a b",
                        "$HOME",
                        "'",
                    ]
                    .map(String::from)
                    .into(),
                },
            )
            .await?;
            let mut output = Vec::new();
            loop {
                match Frame::read(&mut client).await? {
                    Frame::Data(bytes) => output.extend(bytes),
                    Frame::Exit(code) => {
                        assert_eq!(code, 23);
                        assert_eq!(output, b"31 96\r\n<><a b><$HOME><'>");
                        return Ok(());
                    }
                    _ => bail!("Unexpected command frame"),
                }
            }
        })
        .await?
    }

    #[tokio::test]
    async fn command_pipe_round_trips_binary_eof_stderr_and_status() -> Result<()> {
        timeout(Duration::from_secs(10), async {
            let client = command(
                None,
                Invocation::Shell {
                    script: "cat; printf done >&2; exit 17".into(),
                },
            )
            .await?;
            let data: Vec<_> = (0..=255u8).cycle().take(1024 * 1024 + 1).collect();
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let code = terminal::pipe::client(client, &data[..], &mut out, &mut err).await?;
            assert_eq!(code, 17);
            assert_eq!(err, b"done");
            assert_eq!(out.len(), data.len());
            assert!(out == data);
            Ok(())
        })
        .await?
    }

    #[tokio::test]
    async fn command_early_exit_keeps_the_final_frame_during_upload() -> Result<()> {
        timeout(Duration::from_secs(5), async {
            let client = command(
                None,
                Invocation::Shell {
                    script: "printf finished; exit 9".into(),
                },
            )
            .await?;
            let mut out = Vec::new();
            let code =
                terminal::pipe::client(client, tokio::io::repeat(42), &mut out, tokio::io::sink())
                    .await?;
            assert_eq!(code, 9);
            assert_eq!(out, b"finished");
            Ok(())
        })
        .await?
    }

    #[tokio::test]
    async fn command_pipe_disconnect_allows_cleanup_but_revocation_kills_the_group() -> Result<()> {
        use terminal::pipe;
        for revoke in [false, true] {
            let dir = tempfile::tempdir()?;
            let marker = dir.path().join("term");
            let request = Invocation::Program {
                program: "sh".into(),
                args: vec![
                    "-c".into(),
                    r#"trap 'echo term > "$1"; exit' TERM; printf "%s" "$$"; while :; do :; done"#
                        .into(),
                    "sh".into(),
                    marker.to_str().unwrap().into(),
                ],
            };
            let pool = CommandPool::default();
            let host = pool
                .start(
                    "peer",
                    spawn_command,
                    std::future::pending(),
                    None,
                    request,
                    false,
                )
                .await?;
            let (mut client, gateway) = tokio::io::duplex(4096);
            let task = tokio::spawn(host.relay(gateway, None));
            timeout(Duration::from_secs(5), async {
                assert_eq!(client.read_u8().await?, terminal::READY);
                assert_eq!(client.read_u8().await?, pipe::STDOUT);
                let mut buf = [0; 20];
                let n = pipe::read_chunk(&mut client, &mut buf).await?;
                let pid = std::str::from_utf8(&buf[..n])?.parse::<i32>()?;
                if revoke {
                    task.abort();
                }
                drop(client);
                let _ = task.await;
                let pid = rustix::process::Pid::from_raw(pid).unwrap();
                while rustix::process::test_kill_process(pid).is_ok() {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                assert_eq!(marker.is_file(), !revoke);
                anyhow::Ok(())
            })
            .await??;
        }
        Ok(())
    }

    #[tokio::test]
    async fn command_unavailable_is_reported_before_ready() {
        let invocation = Invocation::Program {
            program: "/does/not/exist".into(),
            args: vec![],
        };
        assert!(
            CommandPool::default()
                .start(
                    "peer",
                    spawn_command,
                    std::future::pending(),
                    None,
                    invocation,
                    false
                )
                .await
                .is_err()
        );
    }

    pub(super) fn spawn_command(port: u16, ticket: &str) -> Result<()> {
        let ticket = ticket.as_bytes().to_vec();
        tokio::spawn(async move {
            let mut cmd = CommandBuilder::new("/unused/login");
            cmd.env("SHELL", "/bin/sh");
            let _ = serve(port, &ticket, cmd).await;
        });
        Ok(())
    }

    fn spawn(port: u16, ticket: &str) -> Result<()> {
        let ticket = ticket.as_bytes().to_vec();
        tokio::spawn(async move {
            let mut cmd = CommandBuilder::new("/bin/sh");
            cmd.args([
                "-c",
                "stty -echo; stty size; read line; stty size; echo \"got:$line\"; exit 23",
            ]);
            serve(port, &ticket, cmd).await.unwrap();
        });
        Ok(())
    }

    #[tokio::test]
    async fn task_uses_requested_size_forwards_input_and_reports_exit() -> Result<()> {
        timeout(Duration::from_secs(5), async {
            let ((pty, events), _) = start(spawn, Size { rows: 26, cols: 82 }, None, None).await?;
            let mut bytes = Vec::new();
            let mut sent = false;
            loop {
                match events.recv().await? {
                    Output::Bytes(chunk) => {
                        bytes.extend(chunk);
                        if !sent && bytes.contains(&b'\n') {
                            assert!(bytes.starts_with(b"26 82"));
                            pty.resize(Size { rows: 39, cols: 94 }.into());
                            tokio::time::sleep(Duration::from_millis(100)).await;
                            pty.input.send(b"hello\n".to_vec()).await?;
                            sent = true;
                        }
                    }
                    Output::Exited(status) => {
                        assert_eq!(status?.exit_code(), 23);
                        break;
                    }
                    _ => panic!("unexpected event"),
                }
            }
            assert!(String::from_utf8(bytes)?.contains("39 94\r\ngot:hello"));
            Ok(())
        })
        .await?
    }

    #[tokio::test]
    async fn cli_streams_share_the_pty_lifetime() -> Result<()> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let port = listener.local_addr()?.port();
        let ticket = [b'1'; PROOF * 2];
        let mut cmd = CommandBuilder::new("/bin/sh");
        cmd.args([
            "-c",
            r#"command -v paxri; echo "$PAXRI_IPC"; read line; exit 17"#,
        ]);
        let task = tokio::spawn(async move { serve(port, &ticket, cmd).await });
        timeout(Duration::from_secs(5), async {
            let host = accept(
                listener,
                &ticket,
                Task::Login(Size { rows: 24, cols: 80 }),
                true,
            )
            .await?;
            let handler: Handler = Arc::new(|mut stream| {
                Box::pin(async move {
                    let byte = stream.read_u8().await?;
                    stream.write_u8(byte + 1).await?;
                    stream.read_u8().await?;
                    Ok(())
                })
            });
            let (pty, events) = proxy(host, Some(handler));
            let mut output = Vec::new();
            while output.iter().filter(|&&b| b == b'\n').count() < 2 {
                let Output::Bytes(data) = events.recv().await? else {
                    bail!("Missing CLI environment")
                };
                output.extend(data);
            }
            let output = String::from_utf8(output)?;
            let mut lines = output.lines();
            let link = std::path::Path::new(lines.next().unwrap());
            let socket = std::path::Path::new(lines.next().unwrap());
            assert_eq!(std::fs::read_link(link)?, std::env::current_exe()?);
            assert_eq!(link.parent(), socket.parent());
            let mut first = crate::connect_shared(socket).await?;
            first.write_u8(10).await?;
            assert_eq!(first.read_u8().await?, 11);
            let mut second = crate::connect_shared(socket).await?;
            second.write_u8(20).await?;
            assert_eq!(second.read_u8().await?, 21);
            pty.input.send(b"exit\n".to_vec()).await?;
            loop {
                if let Output::Exited(status) = events.recv().await? {
                    assert_eq!(status?.exit_code(), 17);
                    break;
                }
            }
            task.await??;
            assert!(first.read_u8().await.is_err());
            assert!(second.read_u8().await.is_err());
            assert!(!socket.parent().unwrap().exists());
            Ok(())
        })
        .await?
    }

    #[tokio::test]
    async fn ending_a_session_stops_the_task() -> Result<()> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let port = listener.local_addr()?.port();
        let ticket = [b'1'; PROOF * 2];
        let mut cmd = CommandBuilder::new("/bin/sh");
        cmd.args(["-c", "echo ready; exec sleep 60"]);
        let task = tokio::spawn(async move { serve(port, &ticket, cmd).await });
        timeout(Duration::from_secs(5), async {
            let stream = accept(
                listener,
                &ticket,
                Task::Login(Size { rows: 24, cols: 80 }),
                false,
            )
            .await?;
            let (pty, events) = proxy(stream, None);
            assert!(matches!(events.recv().await?, Output::Bytes(_)));
            drop(pty);
            task.await??;
            Ok(())
        })
        .await?
    }

    #[tokio::test]
    async fn unauthenticated_clients_do_not_claim_the_session() -> Result<()> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let address = listener.local_addr()?;
        let ticket = [b'a'; PROOF * 2];
        let host = tokio::spawn(async move {
            accept(
                listener,
                &ticket,
                Task::Login(Size { rows: 24, cols: 80 }),
                false,
            )
            .await
        });
        let mut bad = TcpStream::connect(address).await?;
        bad.write_all(&[b'0'; PROOF]).await?;
        assert!(bad.read_u8().await.is_err());
        let mut good = TcpStream::connect(address).await?;
        good.write_all(&ticket[..PROOF]).await?;
        let mut reply = [0; PROOF];
        good.read_exact(&mut reply).await?;
        assert_eq!(reply, ticket[PROOF..]);
        assert_eq!(good.read_u8().await?, LOGIN);
        assert_eq!(Size::read(&mut good).await?.cols, 80);
        assert_eq!(good.read_u8().await?, 0);
        let (cli, _owner) = crate::pipe_client(good);
        let cli = Endpoint::new(cli);
        let mut pty = cli.open_stream().await?;
        pty.write_u8(terminal::READY).await?;
        let _stream = host.await??;
        assert!(TcpStream::connect(address).await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn task_rejects_wrong_gateway_before_spawning() -> Result<()> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let port = listener.local_addr()?.port();
        let task = tokio::spawn(serve(
            port,
            &[b'a'; PROOF * 2],
            CommandBuilder::new("/bin/false"),
        ));
        let (mut fake, _) = listener.accept().await?;
        let mut proof = [0; PROOF];
        fake.read_exact(&mut proof).await?;
        fake.write_all(&[b'b'; PROOF]).await?;
        assert!(
            task.await?
                .unwrap_err()
                .to_string()
                .contains("ticket mismatch")
        );
        Ok(())
    }
}
