//! Binary command I/O. A zero-length stdin chunk closes only the child's stdin.
use crate::MAX_DATA;
use anyhow::{Context, Result, bail, ensure};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const STDOUT: u8 = 1;
pub const STDERR: u8 = 2;
pub const EXIT: u8 = 3;

pub async fn write_chunk(out: &mut (impl AsyncWrite + Unpin), bytes: &[u8]) -> Result<()> {
    ensure!(
        bytes.len() <= MAX_DATA,
        "pipe chunk exceeds {MAX_DATA} bytes"
    );
    out.write_u16(bytes.len() as u16).await?;
    out.write_all(bytes).await?;
    out.flush().await?;
    Ok(())
}

pub async fn read_chunk(input: &mut (impl AsyncRead + Unpin), buf: &mut [u8]) -> Result<usize> {
    let size = usize::from(input.read_u16().await?);
    ensure!(
        size <= MAX_DATA && size <= buf.len(),
        "invalid pipe chunk length"
    );
    input.read_exact(&mut buf[..size]).await?;
    Ok(size)
}

pub async fn client(
    stream: impl AsyncRead + AsyncWrite + Unpin,
    mut stdin: impl AsyncRead + Unpin,
    mut stdout: impl AsyncWrite + Unpin,
    mut stderr: impl AsyncWrite + Unpin,
) -> Result<u32> {
    let (mut reader, mut writer) = tokio::io::split(stream);
    let (ready, started) = tokio::sync::oneshot::channel();
    let upload = async {
        // Bound speculative reads if admission fails or the host is slow. Short
        // inputs can include their EOF in the same round trip as the invocation.
        let mut budget = MAX_DATA;
        let mut started = Some(started);
        let mut frame = vec![0; 2 + MAX_DATA];
        loop {
            if budget == 0 {
                if let Some(started) = started.take() {
                    started.await?;
                }
                budget = MAX_DATA;
            }
            let n = stdin.read(&mut frame[2..2 + budget]).await?;
            if started.is_some() {
                budget -= n;
            }
            frame[..2].copy_from_slice(&(n as u16).to_be_bytes());
            let sent = async {
                writer.write_all(&frame[..2 + n]).await?;
                writer.flush().await
            }
            .await;
            if let Err(error) = sent {
                // A short-lived command can exit while the caller is still uploading.
                // Read its final output and status if the gateway closed its input.
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::BrokenPipe
                        | std::io::ErrorKind::ConnectionReset
                        | std::io::ErrorKind::ConnectionAborted
                        | std::io::ErrorKind::NotConnected
                ) {
                    return Ok(());
                }
                return Err(error.into());
            }
            if n == 0 {
                return Ok::<(), anyhow::Error>(());
            }
        }
    };
    let download = async {
        tokio::time::timeout(
            std::time::Duration::from_secs(20),
            crate::open::ready(&mut reader),
        )
        .await
        .context("opening piped command timed out")?
        .context("Opening piped command")?;
        let _ = ready.send(());
        let mut buf = vec![0; MAX_DATA];
        loop {
            let dest: &mut (dyn AsyncWrite + Unpin) = match reader.read_u8().await? {
                STDOUT => &mut stdout,
                STDERR => &mut stderr,
                EXIT => return Ok(reader.read_u32().await?),
                _ => bail!("invalid pipe output frame"),
            };
            let size = read_chunk(&mut reader, &mut buf).await?;
            ensure!(size > 0, "empty pipe output frame");
            dest.write_all(&buf[..size]).await?;
            dest.flush().await?;
        }
    };
    tokio::pin!(download);
    tokio::select! {
        biased;
        result = &mut download => result,
        result = upload => { result?; download.await }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{duplex, empty, sink};

    #[tokio::test]
    async fn short_input_and_eof_arrive_before_launch_reply() -> Result<()> {
        for input in [&b""[..], &b"hello"[..]] {
            let (client_stream, mut host) = duplex(32);
            let reply = async {
                let mut buf = [0; 8];
                if !input.is_empty() {
                    let n = read_chunk(&mut host, &mut buf).await?;
                    assert_eq!(&buf[..n], input);
                }
                assert_eq!(read_chunk(&mut host, &mut buf).await?, 0);
                host.write_all(&[crate::READY, EXIT, 0, 0, 0, 7]).await?;
                anyhow::Ok(())
            };
            let run = client(client_stream, input, sink(), sink());
            let (code, ()) = tokio::try_join!(run, reply)?;
            assert_eq!(code, 7);
        }
        Ok(())
    }

    #[tokio::test]
    async fn launch_failure_bounds_read_ahead_and_preserves_the_error() -> Result<()> {
        let (stream, mut host) = duplex(MAX_DATA * 2);
        let data = vec![1; MAX_DATA * 2];
        let mut input = &data[..];
        let deny = async {
            let mut buf = vec![0; MAX_DATA];
            assert_eq!(read_chunk(&mut host, &mut buf).await?, MAX_DATA);
            host.write_u8(crate::DENIED).await.unwrap();
            anyhow::Ok(())
        };
        let (result, denied) = tokio::join!(client(stream, &mut input, sink(), sink()), deny);
        denied?;
        assert!(format!("{:#}", result.unwrap_err()).contains("denied"));
        assert_eq!(input.len(), MAX_DATA);
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn launch_timeout_still_applies_after_eof() {
        let (stream, _host) = duplex(8);
        let error = client(stream, empty(), sink(), sink()).await.unwrap_err();
        assert!(error.to_string().contains("timed out"));
    }
}
