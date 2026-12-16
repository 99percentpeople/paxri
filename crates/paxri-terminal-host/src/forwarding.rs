//! Stable endpoints in the shell's environment, routed only to its current, opted-in viewer.
use anyhow::{Context, Result, ensure};
use paxri_control::{ControlStream, shell_forwarding::ProxyDisplay};
use paxri_core::{PeerSession, StreamKind, reverse::ListenerId};
use paxri_ipc::shell::SessionFiles;
use paxri_terminal::{managed::Forwards, pty::CommandBuilder, x11};
use std::sync::Arc;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, UnixListener},
    sync::{Semaphore, mpsc, watch},
    task::JoinSet,
};

struct Incoming {
    id: ListenerId,
    socket: ControlStream,
    is_x11: bool,
}

#[derive(Clone)]
struct Viewer {
    #[cfg(target_os = "android")]
    generation: u64,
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
                    .map(|(s, _)| Box::new(s) as ControlStream),
                Self::X11(listener) => listener
                    .accept()
                    .await
                    .and_then(|(s, _)| {
                        s.set_nodelay(true)?;
                        Ok(Box::new(s) as ControlStream)
                    }),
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
                    Self::X11(_) => active.forwards.x11.map(|x| x.listener),
                };
                if let Some(id) = route {
                    let _ = active.accepted.try_send(Incoming {
                        id,
                        socket,
                        is_x11: matches!(self, Self::X11(_)),
                    });
                }
            }
        }
    }
}

pub(crate) struct Setup {
    display: Option<ProxyDisplay>,
    agent: bool,
    viewer: watch::Sender<Option<Viewer>>,
    listeners: JoinSet<Result<()>>,
}

impl Setup {
    pub(crate) async fn prepare(forwards: Forwards) -> Result<Self> {
        let (viewer, _) = watch::channel(None);
        let mut listeners = JoinSet::new();
        let display = if let Some(x11) = forwards.x11 {
            let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await?;
            let number = listener
                .local_addr()?
                .port()
                .checked_sub(6000)
                .context("invalid X11 display port")?;
            listeners.spawn(Listener::X11(listener).listen(viewer.subscribe()));
            Some(ProxyDisplay {
                number,
                screen: x11.screen,
                cookie: x11.cookie,
            })
        } else {
            None
        };
        Ok(Self {
            display,
            agent: forwards.agent.is_some(),
            viewer,
            listeners,
        })
    }

    pub(crate) fn local(mut self, cmd: &mut CommandBuilder) -> Result<Host> {
        #[cfg(target_os = "android")]
        let parent = std::path::PathBuf::from(
            cmd.get_env("TMPDIR")
                .context("Missing Android shell home")?,
        );
        #[cfg(not(target_os = "android"))]
        let parent = std::env::temp_dir();
        let (files, listener) = SessionFiles::prepare(cmd, &parent, self.agent, self.display)?;
        if let Some(listener) = listener {
            self.listeners
                .spawn(Listener::Agent(listener).listen(self.viewer.subscribe()));
        }
        Ok(Host {
            setup: self,
            files: Files::Local(files),
        })
    }

    #[cfg(target_os = "android")]
    pub(crate) fn termux(&self) -> paxri_ipc::termux::Forwarding {
        let viewer = self.viewer.subscribe();
        let mut forwarding = paxri_ipc::termux::Forwarding {
            display: self.display,
            agent: None,
        };
        if self.agent {
            forwarding.agent = Some(Arc::new(move |generation, socket| {
                // A delayed stream must never be assigned to a replacement viewer.
                if let Some(active) = &*viewer.borrow()
                    && active.generation == generation
                    && let Some(id) = active.forwards.agent
                {
                    let _ = active.accepted.try_send(Incoming { id, socket, is_x11: false });
                }
            }));
        }
        forwarding
    }

    #[cfg(target_os = "android")]
    pub(crate) fn started(self, controller: paxri_ipc::termux::Controller) -> Host {
        Host {
            setup: self,
            files: Files::Termux(controller),
        }
    }
}

enum Files {
    Local(SessionFiles),
    #[cfg(target_os = "android")]
    Termux(paxri_ipc::termux::Controller),
}

pub(crate) struct Host {
    setup: Setup,
    files: Files,
}

impl Host {
    pub(crate) fn features(&self) -> paxri_terminal::managed::ForwardingFeatures {
        paxri_terminal::managed::ForwardingFeatures {
            agent: self.setup.agent,
            x11: self.setup.display.is_some(),
        }
    }

    pub(crate) async fn attach(&mut self, forwards: Forwards) -> Result<Connections> {
        ensure!(
            forwards.agent.is_none() || self.setup.agent,
            "This shell was created without SSH agent forwarding. Start a new shell with -A."
        );
        if let Some(x11) = forwards.x11 {
            let original_screen = self
                .setup
                .display
                .context(
                    "This shell was created without X11 forwarding. Start a new shell with -X.",
                )?
                .screen;
            ensure!(
                x11.screen == original_screen,
                "This shell uses X11 screen {original_screen}"
            );
        }
        let cookie = forwards.x11.map(|x11| x11.cookie);
        #[cfg(target_os = "android")]
        let generation = self
            .setup
            .viewer
            .borrow()
            .as_ref()
            .map_or(1, |v| v.generation + 1);
        if let (Files::Local(files), Some(cookie)) = (&self.files, cookie) {
            files.authorize(cookie)?;
        }
        let (accepted, receiver) = mpsc::channel(16);
        self.setup.viewer.send_replace(Some(Viewer {
            #[cfg(target_os = "android")]
            generation,
            forwards,
            accepted,
        }));
        // Publish the new queue before Termux can release an early agent socket.
        // No connection is served until the helper acknowledges the update.
        #[cfg(target_os = "android")]
        if let Files::Termux(control) = &mut self.files {
            control
                .update(forwards.agent.map(|_| generation), cookie)
                .await?;
        }
        Ok(Connections(receiver))
    }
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
                    let Some(Incoming { id, mut socket, is_x11 }) = next else { return };
                    let Ok(permit) = slots.clone().try_acquire_owned() else { continue };
                    let session = session.clone();
                    flows.spawn(async move {
                        let _permit = permit;
                        let mut stream = tokio::time::timeout(crate::STREAM_TIMEOUT, async {
                            let mut stream = session.open(StreamKind::ForwardedTcp).await?;
                            stream.write_all(&id).await?;
                            // Leave the fixed setup outside the codec. The desktop validates
                            // the substitute cookie before it connects to the display.
                            if is_x11 {
                                let mut setup = [0; x11::SETUP_LEN];
                                socket.read_exact(&mut setup).await?;
                                stream.write_all(&setup).await?;
                            }
                            stream.flush().await?;
                            anyhow::Ok(stream)
                        }).await??;
                        if is_x11 {
                            x11::relay(stream, socket).await?;
                        } else {
                            tokio::io::copy_bidirectional(&mut stream, &mut socket).await?;
                        }
                        anyhow::Ok(())
                    });
                }
            }
        }
    }
}
