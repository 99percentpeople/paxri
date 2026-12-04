//! The peer can reach only a route explicitly registered by the active local attachment.
use crate::{
    STREAM_TIMEOUT,
    reverse::{Registration, Routes},
};
use anyhow::{Context, Result, ensure};
use paxri_control::shell_forwarding::{Display, DisplayAddress, LocalForwards, X11_AUTH};
use paxri_ipc::ssh_agent;
use paxri_terminal::managed::{Cookie, Forwards, X11Forward};
use std::{
    path::PathBuf,
    time::{Duration, Instant},
};
use subtle::ConstantTimeEq;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::TcpStream,
    sync::watch,
    time::timeout,
};

#[cfg(unix)]
use tokio::net::UnixStream;

#[derive(Clone)]
pub(crate) enum Endpoint {
    Agent(PathBuf),
    X11 {
        display: Display,
        substitute: Cookie,
        expires: Instant,
    },
}

pub(crate) struct Lease {
    registrations: Vec<Registration>,
    _lifetime: watch::Sender<()>,
}

impl Routes {
    pub(crate) fn shell(&self, peer: &str, local: LocalForwards) -> Result<(Forwards, Lease)> {
        ensure!(
            crate::account::is_standard_user()?,
            "Forwarding local desktop sockets requires a non-elevated gateway"
        );
        let (lifetime, ended) = watch::channel(());
        let mut lease = Lease {
            registrations: Vec::new(),
            _lifetime: lifetime,
        };
        let mut register = |endpoint| {
            let registration = self.register_terminal(peer, endpoint, ended.clone())?;
            let id = registration.id;
            lease.registrations.push(registration);
            anyhow::Ok(id)
        };
        let mut forwards = Forwards::default();
        if let Some(path) = local.agent {
            ssh_agent::validate_path(&path)?;
            forwards.agent = Some(register(Endpoint::Agent(path))?);
        }
        if let Some(display) = local.x11 {
            #[cfg(windows)]
            ensure!(matches!(&display.address, DisplayAddress::Tcp { host, port }
                if *port >= 6000 && host.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback())),
                "The Windows X server must use a loopback TCP display");
            let mut cookie = Cookie([0; 16]);
            getrandom::fill(&mut cookie.0).context("generate X11 session cookie")?;
            let screen = display.screen;
            let route = register(Endpoint::X11 {
                display,
                substitute: cookie,
                expires: Instant::now()
                    + Duration::from_secs(
                        paxri_control::shell_forwarding::X11_AUTHORIZATION_SECONDS,
                    ),
            })?;
            forwards.x11 = Some(X11Forward {
                route,
                cookie,
                screen,
            });
        }
        ensure!(forwards.enabled(), "No terminal forwarding requested");
        Ok((forwards, lease))
    }
}

impl Endpoint {
    pub(crate) async fn serve(self, mut stream: impl AsyncRead + AsyncWrite + Unpin) -> Result<()> {
        match self {
            Self::Agent(path) => {
                let local = timeout(STREAM_TIMEOUT, ssh_agent::connect(&path)).await??;
                forward_agent(stream, local).await
            }
            Self::X11 {
                display,
                substitute,
                expires,
            } => {
                ensure!(
                    Instant::now() < expires,
                    "X11 forwarding authorization expired"
                );
                let setup = timeout(
                    STREAM_TIMEOUT,
                    x11_setup(&mut stream, substitute, display.cookie),
                )
                .await??;
                match display.address {
                    #[cfg(windows)]
                    DisplayAddress::Unix(_) => anyhow::bail!("Unix display sockets are unavailable on Windows"),
                    #[cfg(unix)]
                    DisplayAddress::Unix(path) => {
                        x11_copy(
                            stream,
                            timeout(STREAM_TIMEOUT, connect_x11_socket(&path)).await??,
                            &setup,
                        )
                        .await
                    }
                    DisplayAddress::Tcp { host, port } => {
                        x11_copy(
                            stream,
                            timeout(STREAM_TIMEOUT, TcpStream::connect((host.as_str(), port)))
                                .await??,
                            &setup,
                        )
                        .await
                    }
                }
            }
        }
    }
}

#[cfg(unix)]
async fn connect_x11_socket(path: &std::path::Path) -> std::io::Result<UnixStream> {
    // Linux Xlib tries the abstract X11 address before the filesystem socket.
    #[cfg(target_os = "linux")]
    if path.parent() == Some(std::path::Path::new("/tmp/.X11-unix")) {
        use std::os::{
            linux::net::SocketAddrExt,
            unix::{ffi::OsStrExt, net::SocketAddr},
        };
        let abstract_addr = SocketAddr::from_abstract_name(path.as_os_str().as_bytes())?;
        if let Ok(socket) = UnixStream::connect_addr(&abstract_addr.into()).await {
            return Ok(socket);
        }
    }
    UnixStream::connect(path).await
}

async fn x11_setup(
    stream: &mut (impl AsyncRead + Unpin),
    substitute: Cookie,
    real: Cookie,
) -> Result<[u8; 48]> {
    // 12-byte header, 18-byte auth name padded to 20, 16-byte cookie.
    let mut bytes = [0; 48];
    stream.read_exact(&mut bytes[..12]).await?;
    let u16_at = match bytes[0] {
        b'l' => u16::from_le_bytes,
        b'B' => u16::from_be_bytes,
        _ => anyhow::bail!("Invalid X11 byte order"),
    };
    ensure!(
        u16_at([bytes[2], bytes[3]]) == 11
            && u16_at([bytes[4], bytes[5]]) == 0
            && u16_at([bytes[6], bytes[7]]) == X11_AUTH.len() as u16
            && u16_at([bytes[8], bytes[9]]) == 16,
        "Unsupported X11 authentication"
    );
    stream.read_exact(&mut bytes[12..]).await?;
    ensure!(
        &bytes[12..30] == X11_AUTH && bool::from(bytes[32..].ct_eq(&substitute.0)),
        "X11 authentication failed"
    );
    bytes[32..].copy_from_slice(&real.0);
    Ok(bytes)
}

async fn x11_copy(
    mut peer: impl AsyncRead + AsyncWrite + Unpin,
    mut display: impl AsyncRead + AsyncWrite + Unpin,
    setup: &[u8],
) -> Result<()> {
    display.write_all(setup).await?;
    tokio::io::copy_bidirectional(&mut peer, &mut display).await?;
    Ok(())
}

// RFC 9987. Allow identities, signing, and OpenSSH session binding. Keep agent
// management operations local and leave signature approval to the real agent.
async fn forward_agent(
    mut remote: impl AsyncRead + AsyncWrite + Unpin,
    mut local: impl AsyncRead + AsyncWrite + Unpin,
) -> Result<()> {
    async fn message(input: &mut (impl AsyncRead + Unpin)) -> Result<Option<Vec<u8>>> {
        let mut header = [0; 4];
        if input.read(&mut header[..1]).await? == 0 {
            return Ok(None);
        }
        input.read_exact(&mut header[1..]).await?;
        let len = u32::from_be_bytes(header) as usize;
        ensure!(
            (1..=256 * 1024).contains(&len),
            "Invalid SSH agent message length"
        );
        let mut bytes = vec![0; len];
        input.read_exact(&mut bytes).await?;
        Ok(Some(bytes))
    }
    async fn write(output: &mut (impl AsyncWrite + Unpin), bytes: &[u8]) -> Result<()> {
        output.write_u32(bytes.len() as u32).await?;
        output.write_all(bytes).await?;
        output.flush().await?;
        Ok(())
    }
    loop {
        let Some(request) = message(&mut remote).await? else {
            return Ok(());
        };
        let binding = b"session-bind@openssh.com";
        let session_bind = request[0] == 27
            && request.get(1..5) == Some(&(binding.len() as u32).to_be_bytes())
            && request.get(5..5 + binding.len()) == Some(binding);
        if matches!(request[0], 11 | 13) || session_bind {
            write(&mut local, &request).await?;
            let reply = message(&mut local)
                .await?
                .context("SSH agent closed before replying")?;
            write(&mut remote, &reply).await?;
        } else {
            write(&mut remote, &[5]).await?;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn checks_and_substitutes_the_x11_cookie_in_either_byte_order() {
        let fake = Cookie([1; 16]);
        let local = Cookie([2; 16]);
        for (order, little) in [(b'B', false), (b'l', true)] {
            let encode = |n: u16| {
                if little {
                    n.to_le_bytes()
                } else {
                    n.to_be_bytes()
                }
            };
            let mut setup = [0; 48];
            setup[0] = order;
            setup[2..4].copy_from_slice(&encode(11));
            setup[6..8].copy_from_slice(&encode(18));
            setup[8..10].copy_from_slice(&encode(16));
            setup[12..30].copy_from_slice(X11_AUTH);
            setup[32..].copy_from_slice(&fake.0);
            let accepted = x11_setup(&mut &setup[..], fake, local).await.unwrap();
            assert_eq!(&accepted[..32], &setup[..32]);
            assert_eq!(&accepted[32..], &local.0);
            setup[47] ^= 1;
            assert!(x11_setup(&mut &setup[..], fake, local).await.is_err());
        }
    }
}
