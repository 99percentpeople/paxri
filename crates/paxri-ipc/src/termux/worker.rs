//! One authenticated AppShell task per peer. Only the control connection is
//! shared. Each command has its own ticket, data connection and CLI lifetime.
use super::*;
use futures_util::{StreamExt, stream::FuturesUnordered};
use std::{collections::HashMap, sync::Mutex};
use tokio::sync::{mpsc, oneshot};

pub struct CommandPool {
    workers: Mutex<HashMap<String, mpsc::Sender<Job>>>,
    idle: Duration,
}

impl Default for CommandPool {
    fn default() -> Self {
        Self {
            workers: Mutex::default(),
            idle: Duration::from_secs(60),
        }
    }
}

struct Job {
    port: u16,
    ticket: String,
    sent: oneshot::Sender<()>,
    finished: oneshot::Receiver<()>,
}

impl CommandPool {
    pub async fn start(
        &self,
        peer: &str,
        launch: Launch,
        revoked: impl Future<Output = ()> + Send + 'static,
        size: Option<Size>,
        invocation: Invocation,
        cli: bool,
    ) -> Result<Host> {
        timeout(START, async {
            let (listener, port, ticket) = listen().await?;
            let (sent, dispatched) = oneshot::channel();
            let (lease, finished) = oneshot::channel();
            let job = Job {
                port,
                ticket: ticket.clone(),
                sent,
                finished,
            };
            {
                let mut workers = self.workers.lock().expect("Termux workers");
                workers.retain(|_, worker| !worker.is_closed());
                let worker = workers.entry(peer.to_owned()).or_insert_with(|| {
                    let idle = self.idle;
                    let (tx, jobs) =
                        mpsc::channel(paxri_config::limits::MAX_TERMINAL_SESSIONS_CEILING);
                    tokio::spawn(async move {
                        tokio::select! {
                            biased;
                            _ = revoked => {}
                            result = dispatch(launch, jobs, idle) => {
                                if let Err(error) = result {
                                    eprintln!("Termux worker: {error:#}");
                                }
                            }
                        }
                    });
                    tx
                });
                worker
                    .try_send(job)
                    .map_err(|_| anyhow::anyhow!("Termux worker unavailable"))?;
            }
            dispatched.await.context("Termux worker disconnected")?;
            let mut host = accept(
                listener,
                ticket.as_bytes(),
                Task::Command(size, invocation),
                cli,
            )
            .await?;
            host._lease = Some(lease);
            anyhow::Ok(host)
        })
        .await
        .context("Termux command startup timed out")?
    }
}

async fn dispatch(launch: Launch, mut jobs: mpsc::Receiver<Job>, idle: Duration) -> Result<()> {
    let mut control = timeout(START, launch_task(launch)).await??;
    control.write_u8(WORKER).await?;
    let mut active = FuturesUnordered::new();
    loop {
        tokio::select! {
            biased;
            _ = control.read_u8() => return Ok(()),
            _ = active.next(), if !active.is_empty() => {}
            job = jobs.recv() => {
                let Some(job) = job else { return Ok(()) };
                if job.sent.is_closed() {
                    continue;
                }
                control.write_u16(job.port).await?;
                control.write_all(job.ticket.as_bytes()).await?;
                active.push(job.finished);
                let _ = job.sent.send(());
            }
            _ = tokio::time::sleep(idle), if active.is_empty() => return Ok(()),
        }
    }
}

pub(super) async fn serve(mut control: TcpStream, cmd: CommandBuilder) -> Result<()> {
    let mut tasks = JoinSet::new();
    loop {
        // read_u8 is cancellation safe. Finish the rest of each offer uninterrupted.
        let first = tokio::select! {
            result = control.read_u8() => match result {
                Ok(byte) => byte,
                Err(_) => break,
            },
            _ = tasks.join_next(), if !tasks.is_empty() => continue,
        };
        let port = u16::from_be_bytes([first, control.read_u8().await?]);
        let mut ticket = [0; PROOF * 2];
        control.read_exact(&mut ticket).await?;
        let cmd = cmd.clone();
        tasks.spawn(async move {
            let (stream, mode) = timeout(START, connect(port, &ticket)).await??;
            ensure!(matches!(mode, EXEC | PIPE), "Expected Termux command");
            serve_task(stream, mode, cmd).await
        });
    }
    // The gateway also closes the individual connections on revocation. Give
    // managed PTYs time to reap their foreground jobs before AppShell exits.
    let _ = timeout(Duration::from_secs(3), async {
        while tasks.join_next().await.is_some() {}
    })
    .await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::termux::tests::spawn_command;
    use std::{
        future::pending,
        sync::atomic::{AtomicUsize, Ordering},
    };

    fn cat() -> Invocation {
        Invocation::Shell {
            script: "cat".into(),
        }
    }

    async fn echo(host: Host, input: &[u8]) -> Result<()> {
        let (client, gateway) = tokio::io::duplex(128);
        let mut out = Vec::new();
        let ((), code) = tokio::try_join!(
            host.relay(gateway, None),
            terminal::pipe::client(client, input, &mut out, tokio::io::sink())
        )?;
        assert_eq!(code, 0);
        assert_eq!(out, input);
        Ok(())
    }

    #[tokio::test]
    async fn command_worker_shares_launch_but_isolates_jobs_and_peers() -> Result<()> {
        static LAUNCHES: AtomicUsize = AtomicUsize::new(0);
        fn launch(port: u16, ticket: &str) -> Result<()> {
            LAUNCHES.fetch_add(1, Ordering::Relaxed);
            spawn_command(port, ticket)
        }
        let pool = CommandPool::default();
        let (revoke, revoked) = oneshot::channel();
        let worker = |peer: &str| pool.workers.lock().unwrap()[peer].clone();
        timeout(Duration::from_secs(10), async {
            let (a, b) = tokio::try_join!(
                pool.start(
                    "a",
                    launch,
                    async {
                        let _ = revoked.await;
                    },
                    None,
                    cat(),
                    false
                ),
                pool.start("b", launch, pending(), None, cat(), false),
            )?;
            let first = worker("a");
            let second = worker("b");
            let another = pool
                .start("a", launch, pending(), None, cat(), false)
                .await?;
            tokio::try_join!(echo(another, b"second"), echo(a, b"first"))?;
            let next = pool
                .start("a", launch, pending(), None, cat(), false)
                .await?;
            echo(next, b"third").await?;
            assert_eq!(LAUNCHES.load(Ordering::Relaxed), 2);
            revoke.send(()).unwrap();
            first.closed().await;
            assert!(!second.is_closed());
            echo(b, b"other peer").await?;
            let next = pool
                .start("a", launch, pending(), None, cat(), false)
                .await?;
            echo(next, b"new grant").await?;
            assert_eq!(LAUNCHES.load(Ordering::Relaxed), 3);
            anyhow::Ok(())
        })
        .await?
    }

    #[tokio::test]
    async fn command_worker_idle_timeout_starts_after_last_job() -> Result<()> {
        let pool = CommandPool {
            idle: Duration::from_millis(50),
            ..Default::default()
        };
        let start = || pool.start("peer", spawn_command, pending(), None, cat(), false);
        let first = start().await?;
        let worker = pool.workers.lock().unwrap()["peer"].clone();
        drop(start().await?);
        tokio::time::sleep(pool.idle * 2).await;
        assert!(!worker.is_closed());
        echo(first, b"still here").await?;
        timeout(Duration::from_secs(5), worker.closed()).await?;
        echo(start().await?, b"restarted").await
    }
}
