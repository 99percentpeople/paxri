//! Only session files and the Unix agent socket live in Termux. The gateway
//! keeps the TCP listener, route IDs and the decision to admit each connection.
use super::*;
use crate::shell::SessionFiles;
use paxri_control::terminal::managed::{self, Cookie};
use tokio::net::UnixListener;

pub struct Forwarding {
    pub display: Option<ProxyDisplay>,
    pub agent: Option<Arc<dyn Fn(u64, ControlStream) + Send + Sync>>,
}

const CLI: u8 = 0;
const AGENT: u8 = 1;

impl Forwarding {
    pub(super) fn handler(self, cli: Option<Handler>) -> Handler {
        Arc::new(move |mut stream| {
            let cli = cli.clone();
            let agent = self.agent.clone();
            Box::pin(async move {
                match timeout(START, stream.read_u8()).await?? {
                    CLI => cli.context("Termux CLI unavailable")?(stream).await,
                    AGENT => {
                        let generation = timeout(START, stream.read_u64()).await??;
                        agent.context("Agent forwarding unavailable")?(generation, stream);
                        Ok(())
                    }
                    _ => bail!("Unknown Termux stream"),
                }
            })
        })
    }
}

// A separate stream keeps cookie rotation independent of PTY backpressure.
pub struct Controller(Option<ControlStream>);

impl Controller {
    pub(super) async fn open(host: &mut Host) -> Result<Self> {
        let mut control = host
            .requests
            .accept_stream()
            .await?
            .context("Missing Termux forwarding stream")?;
        ensure!(
            control.read_u8().await? == terminal::READY,
            "Termux forwarding unavailable"
        );
        Ok(Self(Some(control)))
    }

    pub async fn update(&mut self, agent: Option<u64>, cookie: Option<Cookie>) -> Result<()> {
        // A cancelled exchange must never leave an ack for a later attachment.
        let mut stream = self.0.take().context("Termux forwarding disconnected")?;
        timeout(START, async {
            managed::write(&mut stream, &(agent, cookie)).await?;
            ensure!(
                stream.read_u8().await? == terminal::READY,
                "Termux authorization failed"
            );
            anyhow::Ok(())
        })
        .await
        .context("Termux forwarding timed out")??;
        self.0 = Some(stream);
        Ok(())
    }
}

pub(super) async fn serve(
    cli: Endpoint,
    mut control: ControlStream,
    files: SessionFiles,
    listener: Option<UnixListener>,
) -> Result<()> {
    // Queue early agent connections until the gateway installs the first viewer.
    let mut update: (Option<u64>, Option<Cookie>) = managed::read(&mut control).await?;
    loop {
        let (generation, cookie) = update;
        if let Some(cookie) = cookie {
            files.authorize(cookie)?;
        }
        control.write_u8(terminal::READY).await?;
        // Replacing the viewer drops all previous agent connections.
        update = tokio::select! {
            update = managed::read(&mut control) => update?,
            result = agents(&cli, listener.as_ref(), generation) => return result,
        };
    }
}

async fn agents(
    cli: &Endpoint,
    listener: Option<&UnixListener>,
    generation: Option<u64>,
) -> Result<()> {
    let Some(listener) = listener else {
        return std::future::pending().await;
    };
    let mut flows = JoinSet::new();
    loop {
        tokio::select! {
            _ = flows.join_next(), if !flows.is_empty() => {}
            socket = listener.accept() => {
                let (mut socket, _) = socket?;
                let Some(id) = generation else { continue };
                if flows.len() >= paxri_config::limits::DEFAULT_MAX_MANAGEMENT_CONNECTIONS {
                    continue;
                }
                let cli = cli.clone();
                flows.spawn(async move {
                    let mut stream = cli.open_stream().await?;
                    stream.write_u8(AGENT).await?;
                    stream.write_u64(id).await?;
                    tokio::io::copy_bidirectional(&mut socket, &mut stream).await?;
                    anyhow::Ok(())
                });
            }
        }
    }
}

pub(super) async fn open_cli(cli: &Endpoint, tagged: bool) -> Result<ControlStream> {
    let mut stream = cli.open_stream().await?;
    if tagged {
        stream.write_u8(CLI).await?;
    }
    Ok(stream)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::PermissionsExt, path::Path};
    use tokio::{net::UnixStream, sync::mpsc};

    fn launch(port: u16, ticket: &str) -> Result<()> {
        let ticket = ticket.as_bytes().to_vec();
        tokio::spawn(async move {
            let mut cmd = CommandBuilder::new("/bin/sh");
            cmd.args(["-c", r#"printf '%s\n' "$DISPLAY" "$XAUTHORITY" "$SSH_AUTH_SOCK" "$PAXRI_IPC"; read line; exit 17"#]);
            super::super::serve(port, &ticket, cmd).await.unwrap();
        });
        Ok(())
    }

    #[tokio::test]
    async fn termux_login_rotates_authority_and_scopes_agent_streams() -> Result<()> {
        timeout(START, async {
            let (tx, mut incoming) = mpsc::channel(4);
            let forwarding = Forwarding {
                display: Some(ProxyDisplay {
                    number: 49,
                    screen: 2,
                    cookie: Cookie([1; 16]),
                }),
                agent: Some(Arc::new(move |generation, socket| {
                    tx.try_send((generation, socket)).unwrap();
                })),
            };
            let handler: Handler = Arc::new(|mut stream| {
                Box::pin(async move {
                    let n = stream.read_u8().await?;
                    stream.write_u8(n + 1).await?;
                    Ok(())
                })
            });
            let ((pty, output), controller) = start(
                launch,
                Size { rows: 24, cols: 80 },
                Some(handler),
                Some(forwarding),
            )
            .await?;
            let mut controller = controller.unwrap();
            controller.update(Some(1), Some(Cookie([1; 16]))).await?;
            let mut bytes = Vec::new();
            while bytes.iter().filter(|&&b| b == b'\n').count() < 4 {
                let Output::Bytes(chunk) = output.recv().await? else {
                    bail!("Missing session paths")
                };
                bytes.extend(chunk);
            }
            let output_text = String::from_utf8(bytes)?;
            let mut lines = output_text.lines();
            assert_eq!(lines.next(), Some("127.0.0.1:49.2"));
            let auth = Path::new(lines.next().unwrap());
            let agent = Path::new(lines.next().unwrap());
            let ipc = Path::new(lines.next().unwrap());
            assert_eq!(auth.parent(), agent.parent());
            assert_eq!(
                fs::metadata(auth.parent().unwrap())?.permissions().mode() & 0o777,
                0o700
            );
            assert_eq!(fs::metadata(auth)?.permissions().mode() & 0o077, 0);
            assert!(fs::read(auth)?.ends_with(&[1; 16]));
            let mut socket = UnixStream::connect(agent).await?;
            socket.write_u8(7).await?;
            let (id, mut stream) = incoming.recv().await.unwrap();
            assert_eq!(id, 1);
            assert_eq!(stream.read_u8().await?, 7);
            stream.write_u8(9).await?;
            assert_eq!(socket.read_u8().await?, 9);

            controller.update(None, None).await?;
            assert!(socket.read_u8().await.is_err());
            assert!(UnixStream::connect(agent).await?.read_u8().await.is_err());
            let mut cli = crate::connect_shared(ipc).await?;
            cli.write_u8(21).await?;
            assert_eq!(cli.read_u8().await?, 22);

            controller.update(Some(3), Some(Cookie([3; 16]))).await?;
            assert!(fs::read(auth)?.ends_with(&[3; 16]));
            let _socket = UnixStream::connect(agent).await?;
            assert_eq!(incoming.recv().await.unwrap().0, 3);
            pty.input.send(b"exit\n".to_vec()).await?;
            loop {
                if let Output::Exited(status) = output.recv().await? {
                    assert_eq!(status?.exit_code(), 17);
                    break;
                }
            }
            while auth.parent().unwrap().exists() || ipc.exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            Ok(())
        })
        .await?
    }

    #[tokio::test]
    #[ignore = "requires xdpyinfo"]
    async fn x11_only_login_presents_current_cookie_to_the_gateway_listener() -> Result<()> {
        fn launch(port: u16, ticket: &str) -> Result<()> {
            let ticket = ticket.as_bytes().to_vec();
            tokio::spawn(async move {
                let mut cmd = CommandBuilder::new("/bin/sh");
                cmd.args([
                    "-c",
                    "for probe in 1 2; do read line && xdpyinfo; done; exit 0",
                ]);
                super::super::serve(port, &ticket, cmd).await.unwrap();
            });
            Ok(())
        }

        timeout(START, async {
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
            let display = ProxyDisplay {
                number: listener.local_addr()?.port() - 6000,
                screen: 0,
                cookie: Cookie([1; 16]),
            };
            let forwarding = Forwarding {
                display: Some(display),
                agent: None,
            };
            let ((pty, output), controller) =
                start(launch, Size { rows: 24, cols: 80 }, None, Some(forwarding)).await?;
            let mut controller = controller.unwrap();
            for cookie in [display.cookie, Cookie([2; 16])] {
                controller.update(None, Some(cookie)).await?;
                pty.input.send(b"probe\n".to_vec()).await?;
                let (mut client, _) = listener.accept().await?;
                let mut setup = [0; 48];
                client.read_exact(&mut setup).await?;
                assert_eq!(&setup[12..30], paxri_control::shell_forwarding::X11_AUTH);
                assert_eq!(&setup[32..], &cookie.0);
            }
            loop {
                if let Output::Exited(status) = output.recv().await? {
                    assert_eq!(status?.exit_code(), 0);
                    break;
                }
            }
            Ok(())
        })
        .await?
    }
}
