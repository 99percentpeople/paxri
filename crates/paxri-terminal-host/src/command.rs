//! Admission and lifetime of a one-shot command, shared by both gateways.
use crate::{Permission, STREAM_TIMEOUT};
use anyhow::Result;
use paxri_config::Config;
use paxri_core::StreamKind;
use paxri_terminal::{self as wire, Size, exec::Invocation, host::Command, pty::CommandBuilder};
use std::sync::Arc;
use tokio::{
    io::{AsyncRead, AsyncWrite, AsyncWriteExt},
    sync::{Semaphore, watch},
    time::timeout,
};

pub struct Host<'a> {
    pub config: watch::Receiver<Arc<Config>>,
    pub slots: &'a Semaphore,
    pub permission: Permission,
    pub can_launch: fn() -> bool,
}

pub enum Target {
    Local {
        builder: CommandBuilder,
        clear_env: bool,
    },
    #[cfg(target_os = "android")]
    Termux {
        pool: Arc<paxri_ipc::termux::CommandPool>,
        shutdown: watch::Receiver<bool>,
        launch: paxri_ipc::termux::Launch,
        cli: Option<paxri_ipc::termux::Handler>,
        invocation: Invocation,
    },
}

async fn reject(mut stream: impl AsyncWrite + Unpin, code: u8) -> Result<()> {
    stream.write_u8(code).await?;
    stream.shutdown().await?;
    Ok(())
}

impl Host<'_> {
    pub async fn serve<F: Future<Output = Result<Target>>>(
        mut self,
        peer: &str,
        kind: StreamKind,
        mut stream: impl AsyncRead + AsyncWrite + Unpin,
        prepare: impl FnOnce(Invocation) -> F,
    ) -> Result<()> {
        let size = match kind {
            StreamKind::Command => Some(timeout(STREAM_TIMEOUT, Size::read(&mut stream)).await??),
            StreamKind::Pipe => None,
            _ => anyhow::bail!("Unexpected command stream"),
        };
        let allowed = self.permission;
        if !allowed(&self.config.borrow_and_update(), peer) {
            return reject(stream, wire::DENIED).await;
        }
        if !(self.can_launch)() {
            return reject(stream, wire::PRIVILEGED).await;
        }
        let Ok(_slot) = self.slots.try_acquire() else {
            return reject(stream, wire::BUSY).await;
        };
        let latest = self.config.clone();
        let run = async {
            let request = timeout(STREAM_TIMEOUT, Invocation::read(&mut stream)).await??;
            let target = match prepare(request).await {
                Ok(target) => target,
                Err(e) => {
                    log::warn!("prepare command: {e:#}");
                    return reject(stream, wire::UNAVAILABLE).await;
                }
            };
            match target {
                Target::Local { builder, clear_env } => {
                    let id = peer.to_owned();
                    let started = tokio::task::spawn_blocking(move || {
                        let config = latest.borrow();
                        if !allowed(&config, &id) {
                            return Err(wire::DENIED);
                        }
                        Command::spawn(builder, size, clear_env).map_err(|e| {
                            log::warn!("start command: {e:#}");
                            wire::UNAVAILABLE
                        })
                    })
                    .await?;
                    match started {
                        Ok(child) => {
                            let (recv, send) = tokio::io::split(stream);
                            child.serve(recv, send).await
                        }
                        Err(code) => reject(stream, code).await,
                    }
                }
                #[cfg(target_os = "android")]
                Target::Termux {
                    pool,
                    mut shutdown,
                    launch,
                    cli,
                    invocation,
                } => {
                    let id = peer.to_owned();
                    let mut settings = latest;
                    let revoked = async move {
                        tokio::select! {
                            _ = settings.wait_for(|cfg| !allowed(cfg, &id)) => {}
                            _ = shutdown.wait_for(|stopped| *stopped) => {}
                        }
                    };
                    let host = pool.start(peer, launch, revoked, size, invocation, cli.is_some()).await;
                    match host {
                        Ok(host) => host.relay(stream, cli).await,
                        Err(e) => {
                            log::warn!("start Termux command: {e:#}");
                            reject(stream, wire::UNAVAILABLE).await
                        }
                    }
                }
            }
        };
        tokio::select! {
            biased;
            _ = self.config.wait_for(|cfg| !allowed(cfg, peer)) => Ok(()),
            result = run => result,
        }
    }
}

#[cfg(target_os = "android")]
impl crate::Registry {
    pub async fn command(
        &self,
        peer: &str,
        kind: StreamKind,
        stream: impl AsyncRead + AsyncWrite + Unpin,
    ) -> Result<()> {
        use paxri_config::shell::Shell;
        let mut shutdown = self.shutdown.subscribe();
        let host = Host {
            config: self.transport.subscribe_config(),
            slots: &self.slots,
            permission: self.permission,
            can_launch: || true,
        };
        let run = host.serve(peer, kind, stream, |invocation| async move {
            let shell = self.shells.borrow().0.clone();
            if shell == Shell::Termux {
                let launch = self
                    .termux
                    .ok_or_else(|| anyhow::anyhow!("Termux unavailable"))?;
                let cli = self.termux_cli.lock().expect("Termux handler").clone();
                return Ok(Target::Termux {
                    pool: self.termux_commands.clone(),
                    shutdown: self.shutdown.subscribe(),
                    launch,
                    cli,
                    invocation,
                });
            }
            let mut builder = (self.shell)(peer.to_owned(), false, shell).await?;
            // The sandbox builder supplies HOME, the CLI and any BusyBox applet.
            invocation.apply(&mut builder);
            Ok(Target::Local {
                builder,
                clear_env: false,
            })
        });
        tokio::select! {
            biased;
            _ = shutdown.wait_for(|stopped| *stopped) => Ok(()),
            result = run => result,
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, duplex};

    #[tokio::test]
    async fn android_commands_require_the_shell_grant_share_slots_and_stop_on_revocation()
    -> Result<()> {
        let peer = "a".repeat(64);
        let config = |grant| -> Result<Arc<Config>> {
            Ok(Arc::new(paxri_config::parse(&format!(
                "version=1\n[peers.laptop]\nendpoint_id='{peer}'\n[peers.laptop.permissions]\ncommands=true\nandroid_shell={grant}"
            )).map_err(anyhow::Error::msg)?))
        };
        let (settings, config_rx) = watch::channel(config(false)?);
        let slots = Semaphore::new(1);
        let host = || Host {
            config: config_rx.clone(),
            slots: &slots,
            permission: Config::allows_android_shell,
            can_launch: || true,
        };
        for kind in [StreamKind::Pipe, StreamKind::Command] {
            for code in [wire::DENIED, wire::BUSY, wire::READY] {
                settings.send_replace(config(code != wire::DENIED)?);
                let _busy = (code == wire::BUSY).then(|| slots.try_acquire().unwrap());
                let (mut peer_stream, stream) = duplex(1024);
                if kind == StreamKind::Command {
                    Size { rows: 24, cols: 80 }.write(&mut peer_stream).await?;
                }
                Invocation::Shell {
                    script: "exec sleep 60".into(),
                }
                .write(&mut peer_stream)
                .await?;
                let run = host().serve(&peer, kind, stream, |request| async move {
                    assert_eq!(code, wire::READY);
                    let mut builder = CommandBuilder::new("/bin/sh");
                    request.apply(&mut builder);
                    Ok(Target::Local {
                        builder,
                        clear_env: false,
                    })
                });
                let check = async {
                    assert_eq!(peer_stream.read_u8().await?, code);
                    if code == wire::READY {
                        assert_eq!(slots.available_permits(), 0);
                        settings.send_replace(config(false)?);
                    }
                    assert!(peer_stream.read_u8().await.is_err());
                    anyhow::Ok(())
                };
                timeout(Duration::from_secs(5), async {
                    tokio::try_join!(run, check)
                })
                .await??;
            }
            assert_eq!(slots.available_permits(), 1);
        }
        Ok(())
    }
}
