//! X11 data after the fixed MIT-MAGIC-COOKIE-1 setup. Both peers run the same relay.
use lz4_flex::block::{
    CompressTable, compress_into_with_table, decompress_into, get_maximum_output_size,
};
use std::io::{self, ErrorKind};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};

pub const SETUP_LEN: usize = 48;
const BLOCK: usize = 64 * 1024;
const HEADER: usize = 8;
const MIN_COMPRESS: usize = 256;

pub async fn relay(
    peer: impl AsyncRead + AsyncWrite + Unpin,
    local: impl AsyncRead + AsyncWrite + Unpin,
) -> io::Result<()> {
    let (incoming, outgoing) = tokio::io::split(peer);
    let (reader, writer) = tokio::io::split(local);
    tokio::try_join!(encode(reader, outgoing), decode(incoming, writer))?;
    Ok(())
}

// Send each read immediately. In particular, never wait for a full block on a
// synchronous X11 request. Neither cookies nor earlier blocks form a dictionary.
async fn encode(
    mut src: impl AsyncRead + Unpin,
    mut dst: impl AsyncWrite + Unpin,
) -> io::Result<()> {
    // Reserve the header in both buffers so a literal block never needs a second copy.
    let mut raw = vec![0; HEADER + BLOCK];
    let mut compressed = Vec::new();
    let mut table = None;
    loop {
        let len = src.read(&mut raw[HEADER..]).await?;
        if len == 0 {
            return dst.shutdown().await;
        }
        let mut frame = &mut raw[..HEADER + len];
        if len >= MIN_COMPRESS {
            // LZ4 clears the table for each block. Only its allocation is shared.
            let table = table.get_or_insert_with(CompressTable::default);
            if compressed.len() < HEADER + get_maximum_output_size(len) {
                compressed.resize(HEADER + get_maximum_output_size(len.next_power_of_two()), 0);
            }
            let size = compress_into_with_table(&frame[HEADER..], &mut compressed[HEADER..], table)
                .map_err(io::Error::other)?;
            if size < len {
                frame = &mut compressed[..HEADER + size];
            }
        }
        let size = frame.len() - HEADER;
        frame[..4].copy_from_slice(&(len as u32).to_be_bytes());
        frame[4..HEADER].copy_from_slice(&(size as u32).to_be_bytes());
        dst.write_all(frame).await?;
        dst.flush().await?;
    }
}

async fn decode(src: impl AsyncRead + Unpin, mut dst: impl AsyncWrite + Unpin) -> io::Result<()> {
    // Pick up a short request with its header in one stream read if already available.
    // Larger payloads can bypass this buffer. Never wait for the next request.
    let mut src = BufReader::with_capacity(HEADER + MIN_COMPRESS, src);
    let mut header = [0; HEADER];
    let mut body = Vec::new();
    let mut raw = Vec::new();
    loop {
        let n = src.read(&mut header).await?;
        if n == 0 {
            return dst.shutdown().await;
        }
        if n < HEADER {
            src.read_exact(&mut header[n..]).await?;
        }
        let len = u32::from_be_bytes(header[..4].try_into().unwrap()) as usize;
        let size = u32::from_be_bytes(header[4..].try_into().unwrap()) as usize;
        if size == 0 || size > len || len > BLOCK {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                "invalid X11 block lengths",
            ));
        }
        let buffered = src.buffer().len() >= size;
        let payload: &[u8] = if buffered {
            &src.buffer()[..size]
        } else {
            let body = block_buffer(&mut body, size);
            src.read_exact(body).await?;
            body
        };
        let data = if size == len {
            payload
        } else {
            let raw = block_buffer(&mut raw, len);
            let written = decompress_into(payload, raw)
                .map_err(|e| io::Error::new(ErrorKind::InvalidData, e))?;
            if written != len {
                return Err(io::Error::new(
                    ErrorKind::InvalidData,
                    "wrong X11 block size",
                ));
            }
            raw
        };
        dst.write_all(data).await?;
        if buffered {
            src.consume(size);
        }
        dst.flush().await?;
    }
}

// Grow on demand after validating the lengths, up to one full block.
fn block_buffer(buffer: &mut Vec<u8>, len: usize) -> &mut [u8] {
    if buffer.len() < len {
        buffer.resize(len.next_power_of_two(), 0);
    }
    &mut buffer[..len]
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::duplex;

    #[tokio::test]
    async fn sends_tiny_requests_immediately_and_preserves_half_close() {
        let (mut app, client) = duplex(43);
        let (sender, receiver) = duplex(7);
        let (display, mut server) = duplex(123);
        let first = tokio::spawn(relay(sender, client));
        let second = tokio::spawn(relay(receiver, display));
        let body = vec![0x24; BLOCK * 2 + 39];
        let exchange = async {
            app.write_all(b"?").await.unwrap();
            assert_eq!(server.read_u8().await.unwrap(), b'?');
            app.shutdown().await.unwrap();
            assert_eq!(server.read(&mut [0]).await.unwrap(), 0);
            let send = async {
                server.write_all(&body).await.unwrap();
                server.shutdown().await.unwrap();
            };
            let mut result = Vec::new();
            let (_, len) = tokio::join!(send, app.read_to_end(&mut result));
            assert_eq!(len.unwrap(), body.len());
            assert_eq!(result, body);
            first.await.unwrap().unwrap();
            second.await.unwrap().unwrap();
        };
        tokio::time::timeout(std::time::Duration::from_secs(5), exchange)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn compresses_pixels_and_sends_small_or_incompressible_reads_verbatim() {
        let mut noise = vec![0; BLOCK];
        getrandom::fill(&mut noise).unwrap();
        for (data, compressed) in [
            (vec![42; BLOCK], true),
            (vec![7; 128], false),
            (noise, false),
        ] {
            let mut wire = Vec::new();
            encode(&data[..], &mut wire).await.unwrap();
            if compressed {
                assert!(wire.len() < data.len() / 10);
            } else {
                assert_eq!(wire[HEADER..], data);
            }
            let mut out = Vec::new();
            decode(&wire[..], &mut out).await.unwrap();
            assert_eq!(out, data);
        }
    }

    #[tokio::test]
    async fn reused_buffers_keep_mixed_blocks_independent() {
        let mut data = vec![42; BLOCK * 3 + 17];
        getrandom::fill(&mut data[BLOCK..2 * BLOCK]).unwrap();
        let mut wire = Vec::new();
        encode(&data[..], &mut wire).await.unwrap();
        let mut remaining = &wire[..];
        for (i, expected) in data.chunks(BLOCK).enumerate() {
            let size = u32::from_be_bytes(remaining[4..HEADER].try_into().unwrap()) as usize;
            assert_eq!(size < expected.len(), i == 0 || i == 2);
            let (block, rest) = remaining.split_at(HEADER + size);
            let mut decoded = Vec::new();
            decode(block, &mut decoded).await.unwrap();
            assert_eq!(decoded, expected);
            remaining = rest;
        }
        assert!(remaining.is_empty());
        let mut decoded = Vec::new();
        decode(&wire[..], &mut decoded).await.unwrap();
        assert_eq!(decoded, data);
    }

    #[tokio::test]
    async fn handles_coalesced_requests_and_headers_split_by_read_ahead() {
        let mut wire = Vec::new();
        let mut expected = Vec::new();
        // Leave just three bytes of the next header in the first buffered read.
        for len in [MIN_COMPRESS - 3, 1, 32, 256, 7, BLOCK, 9] {
            let data = vec![len as u8; len];
            encode(&data[..], &mut wire).await.unwrap();
            expected.extend(data);
        }
        let mut decoded = Vec::new();
        decode(&wire[..], &mut decoded).await.unwrap();
        assert_eq!(decoded, expected);
    }

    #[tokio::test]
    async fn rejects_bad_lengths_truncation_and_corrupt_blocks_before_output() {
        for (len, size, data) in [
            (0u32, 0u32, &[][..]),
            (32, 0, &[]),
            (16, 17, &[]),
            (BLOCK as u32 + 1, 1, &[0]),
            (u32::MAX, u32::MAX, &[]),
            (8, 8, &[1, 2]),
            (32, 3, &[0x20, 1, 2]), // Valid LZ4 literal, wrong decoded length.
            (32, 1, &[0xf0]),
        ] {
            let mut wire = len.to_be_bytes().to_vec();
            wire.extend(size.to_be_bytes());
            wire.extend(data);
            let mut out = Vec::new();
            assert!(decode(&wire[..], &mut out).await.is_err());
            assert!(out.is_empty());
        }
        assert_eq!(
            decode(&[0, 0][..], tokio::io::sink())
                .await
                .unwrap_err()
                .kind(),
            ErrorKind::UnexpectedEof
        );
    }
}
