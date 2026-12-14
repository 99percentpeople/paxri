//! A single Termux AppShell task owns one PTY. No long-lived listener or IPC discovery.
use crate::{
    Frame, Size,
    pty::{CommandBuilder, ExitStatus, Output, Session},
};
use anyhow::{Context, Result, bail, ensure};
use std::{net::Ipv4Addr, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    time::timeout,
};

const START: Duration = Duration::from_secs(10);
const PROOF: usize = 64; // 32 random bytes encoded as ASCII for the Android intent.
pub type Launch = fn(u16, &str) -> Result<()>;

/// The gateway owns the listener until the intended task arrives. Each side proves
/// knowledge of a different half of the ticket before any terminal data is exchanged.
async fn accept(listener: TcpListener, ticket: &[u8], size: Size) -> Result<TcpStream> {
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
        size.write(&mut stream).await?;
        ensure!(
            stream.read_u8().await? == crate::READY,
            "Could not start the Termux login shell"
        );
        return Ok(stream);
    }
}

pub async fn start(launch: Launch, size: Size) -> Result<(Session, async_channel::Receiver<Output>)> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let mut random = [0; PROOF];
    getrandom::fill(&mut random).map_err(|_| anyhow::anyhow!("Creating a Termux session ticket failed"))?;
    let ticket = random.iter().map(|b| format!("{b:02x}")).collect::<String>();
    let port = listener.local_addr()?.port();
    let stream = timeout(START, async move {
        let ticket = tokio::task::spawn_blocking(move || {
            launch(port, &ticket)?;
            Ok::<_, anyhow::Error>(ticket)
        }).await??;
        accept(listener, ticket.as_bytes(), size).await
    }).await.context("Termux did not respond. Open Termux and set allow-external-apps=true in ~/.termux/termux.properties, then run termux-reload-settings.")??;
    Ok(proxy(stream))
}

fn proxy(stream: TcpStream) -> (Session, async_channel::Receiver<Output>) {
    let (session, input, sizes) = Session::channels();
    let (tx, events) = async_channel::bounded(32);
    tokio::spawn(async move {
        let result = tokio::select! {
            _ = tx.closed() => return,
            result = crate::client(stream, input, sizes, &tx) => result,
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
    ensure!(ticket.iter().all(u8::is_ascii_hexdigit), "Invalid Termux ticket");
    let bin = std::path::Path::new("/data/data/com.termux/files/usr/bin");
    let mut command = if bin.join("login").is_file() {
        CommandBuilder::new(bin.join("login"))
    } else {
        let mut cmd = CommandBuilder::new(bin.join("bash"));
        cmd.args(["-l", "-i"]);
        cmd
    };
    command.cwd(std::env::var_os("HOME").context("Missing Termux home")?);
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(serve(port, &ticket, command))
}

async fn serve(port: u16, ticket: &[u8], cmd: CommandBuilder) -> Result<()> {
    let (mut stream, size) = timeout(START, async {
        let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).await?;
        stream.set_nodelay(true)?;
        stream.write_all(&ticket[..PROOF]).await?;
        let mut answer = [0; PROOF];
        stream.read_exact(&mut answer).await?;
        ensure!(answer == ticket[PROOF..], "Termux session ticket mismatch");
        let size = Size::read(&mut stream).await?;
        Ok::<_, anyhow::Error>((stream, size))
    })
    .await??;
    let (pty, events) = match Session::spawn_managed(cmd, size.into()) {
        Ok(pair) => pair,
        Err(e) => {
            stream.write_u8(crate::UNAVAILABLE).await?;
            return Err(e);
        }
    };
    let (mut reader, mut writer) = stream.into_split();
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
        writer.write_u8(crate::READY).await?;
        while let Ok(event) = events.recv().await {
            match event {
                Output::Bytes(data) | Output::Replay(data) => Frame::Data(data).write(&mut writer).await?,
                Output::Exited(status) => {
                    Frame::Exit(status?.exit_code()).write(&mut writer).await?;
                    return Ok(());
                }
                Output::Error(error) => bail!("{error}"),
            }
        }
        bail!("Termux shell disconnected")
    };
    let result = tokio::select! { result = receive => result, result = send => result };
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
            let (pty, events) = start(spawn, Size { rows: 26, cols: 82 }).await?;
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
    async fn ending_a_session_stops_the_task() -> Result<()> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let port = listener.local_addr()?.port();
        let ticket = [b'1'; PROOF * 2];
        let mut cmd = CommandBuilder::new("/bin/sh");
        cmd.args(["-c", "echo ready; exec sleep 60"]);
        let task = tokio::spawn(async move { serve(port, &ticket, cmd).await });
        timeout(Duration::from_secs(5), async {
            let stream = accept(listener, &ticket, Size { rows: 24, cols: 80 }).await?;
            let (pty, events) = proxy(stream);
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
        let host = tokio::spawn(async move { accept(listener, &ticket, Size { rows: 24, cols: 80 }).await });
        let mut bad = TcpStream::connect(address).await?;
        bad.write_all(&[b'0'; PROOF]).await?;
        assert!(bad.read_u8().await.is_err());
        let mut good = TcpStream::connect(address).await?;
        good.write_all(&ticket[..PROOF]).await?;
        let mut reply = [0; PROOF];
        good.read_exact(&mut reply).await?;
        assert_eq!(reply, ticket[PROOF..]);
        assert_eq!(Size::read(&mut good).await?.cols, 80);
        good.write_u8(crate::READY).await?;
        let _stream = host.await??;
        assert!(TcpStream::connect(address).await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn task_rejects_wrong_gateway_before_spawning() -> Result<()> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let port = listener.local_addr()?.port();
        let task = tokio::spawn(serve(port, &[b'a'; PROOF * 2], CommandBuilder::new("/bin/false")));
        let (mut fake, _) = listener.accept().await?;
        let mut proof = [0; PROOF];
        fake.read_exact(&mut proof).await?;
        fake.write_all(&[b'b'; PROOF]).await?;
        assert!(task.await?.unwrap_err().to_string().contains("ticket mismatch"));
        Ok(())
    }
}
