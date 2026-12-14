//! Stable endpoints in the shell's environment, routed only to its current, opted-in viewer.
use anyhow::{Context, Result, ensure};
use paxri_core::{PeerSession, StreamKind, reverse::ListenerId};
use paxri_terminal::{
    managed::{Cookie, Forwards, X11Forward},
    pty::CommandBuilder,
};
use std::{os::unix::fs::PermissionsExt, sync::Arc};
use tempfile::{NamedTempFile, TempDir};
use tokio::{
    io::{AsyncRead, AsyncWrite, AsyncWriteExt},
    net::{TcpListener, UnixListener},
    sync::{Semaphore, mpsc, watch},
    task::JoinSet,
};

trait Socket: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Socket for T {}
type Incoming = (ListenerId, Box<dyn Socket>);

#[derive(Clone)]
struct Viewer {
    forwards: Forwards,
    accepted: mpsc::Sender<Incoming>,
}

enum Listener {
    Agent(UnixListener),
    X11(TcpListener),
}

impl Listener {
    async fn listen(self, mut viewer: watch::Receiver<Option<Viewer>>) -> Result<()> {
        // Queue early connects in the kernel until the first viewer is installed.
        viewer.wait_for(|value| value.is_some()).await?;
        loop {
            let incoming = match &self {
                Self::Agent(listener) => listener
                    .accept()
                    .await
                    .map(|(s, _)| Box::new(s) as Box<dyn Socket>),
                Self::X11(listener) => listener
                    .accept()
                    .await
                    .map(|(s, _)| Box::new(s) as Box<dyn Socket>),
            };
            let socket = match incoming {
                Ok(socket) => socket,
                Err(error) => {
                    log::warn!("accept terminal forwarding socket: {error}");
                    tokio::time::sleep(paxri_core::tuning::LISTENER_RETRY_DELAY).await;
                    continue;
                }
            };
            if let Some(active) = &*viewer.borrow() {
                let route = match self {
                    Self::Agent(_) => active.forwards.agent,
                    Self::X11(_) => active.forwards.x11.map(|x| x.route),
                };
                if let Some(id) = route {
                    let _ = active.accepted.try_send((id, socket));
                }
            }
        }
    }
}

pub(crate) struct Host {
    directory: TempDir,
    display: Option<(u16, u16)>,
    agent: bool,
    viewer: watch::Sender<Option<Viewer>>,
    _listeners: JoinSet<Result<()>>,
}

impl Host {
    pub(crate) async fn prepare(forwards: Forwards, cmd: &mut CommandBuilder) -> Result<Self> {
        let directory = tempfile::Builder::new()
            .prefix("paxri-shell-")
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir()?;
        let (viewer, _) = watch::channel(None);
        let mut listeners = JoinSet::new();
        if forwards.agent.is_some() {
            let path = directory.path().join("agent.sock");
            let listener = UnixListener::bind(&path).context("bind session SSH agent socket")?;
            cmd.env("SSH_AUTH_SOCK", path);
            listeners.spawn(Listener::Agent(listener).listen(viewer.subscribe()));
        }
        let mut display = None;
        if let Some(x11) = forwards.x11 {
            let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await?;
            let number = listener
                .local_addr()?
                .port()
                .checked_sub(6000)
                .context("invalid X11 display port")?;
            cmd.env("DISPLAY", format!("127.0.0.1:{number}.{}", x11.screen));
            cmd.env("XAUTHORITY", directory.path().join("Xauthority"));
            write_authority(&directory, number, x11.cookie)?;
            listeners.spawn(Listener::X11(listener).listen(viewer.subscribe()));
            display = Some((number, x11.screen));
        }
        Ok(Self {
            directory,
            display,
            agent: forwards.agent.is_some(),
            viewer,
            _listeners: listeners,
        })
    }

    pub(crate) fn features(&self) -> paxri_terminal::managed::ForwardingFeatures {
        paxri_terminal::managed::ForwardingFeatures { agent: self.agent, x11: self.display.is_some() }
    }

    pub(crate) fn attach(&self, forwards: Forwards) -> Result<Connections> {
        ensure!(
            forwards.agent.is_none() || self.agent,
            "This shell was created without SSH agent forwarding. Start a new shell with -A."
        );
        if let Some(X11Forward { cookie, screen, .. }) = forwards.x11 {
            let (number, original_screen) = self.display.context(
                "This shell was created without X11 forwarding. Start a new shell with -X.",
            )?;
            ensure!(
                screen == original_screen,
                "This shell uses X11 screen {original_screen}"
            );
            write_authority(&self.directory, number, cookie)?;
        }
        let (accepted, receiver) = mpsc::channel(16);
        self.viewer
            .send_replace(Some(Viewer { forwards, accepted }));
        Ok(Connections(receiver))
    }
}

// A private, single-display Xauthority file. FamilyWild also matches Xlib's
// hostname/unix normalization of loopback addresses. Replace atomically on attach.
fn write_authority(dir: &TempDir, number: u16, cookie: Cookie) -> Result<()> {
    let mut file = NamedTempFile::new_in(dir.path())?;
    paxri_control::shell_forwarding::write_xauthority(&mut file, number, cookie)?;
    file.persist(dir.path().join("Xauthority"))?;
    Ok(())
}

pub(crate) struct Connections(mpsc::Receiver<Incoming>);

impl Connections {
    pub(crate) async fn serve(mut self, session: impl PeerSession, slots: Arc<Semaphore>) {
        // Dropping this attachment aborts all active forwarded sockets, including agent requests.
        let mut flows = JoinSet::new();
        loop {
            tokio::select! {
                Some(_) = flows.join_next(), if !flows.is_empty() => {}
                next = self.0.recv() => {
                    let Some((id, mut socket)) = next else { return };
                    let Ok(permit) = slots.clone().try_acquire_owned() else { continue };
                    let session = session.clone();
                    flows.spawn(async move {
                        let _permit = permit;
                        let mut stream = tokio::time::timeout(crate::STREAM_TIMEOUT, async {
                            let mut stream = session.open(StreamKind::ForwardedTcp).await?;
                            stream.write_all(&id).await?;
                            stream.flush().await?;
                            anyhow::Ok(stream)
                        }).await??;
                        tokio::io::copy_bidirectional(&mut stream, &mut socket).await?;
                        anyhow::Ok(())
                    });
                }
            }
        }
    }
}
