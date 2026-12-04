//! A resident Unix gateway accepts atomic connection tickets on one write-only
//! rendezvous FIFO. Each ticket gets an independent pair of unidirectional FIFOs.
use anyhow::{Context, Result, ensure};
use futures_util::{StreamExt, future::BoxFuture, stream::FuturesUnordered};
use nix::{sys::stat::Mode, unistd::mkfifo};
use paxri_control::{ControlStream, StreamAcceptor};
use std::{
    fs, io,
    os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, BufReader},
    net::unix::pipe::{OpenOptions, Receiver, Sender},
    time::{sleep, timeout},
};

const DEADLINE: Duration = Duration::from_secs(5);
const ENTRY: &str = "paxri-connect-v1";
const TOKEN_LEN: usize = 32;
const HELLO: u8 = 1;

fn make_fifo(path: &Path, mode: u32) -> Result<()> {
    mkfifo(path, Mode::S_IRUSR | Mode::S_IWUSR)?;
    fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
    Ok(())
}

fn no_reader(error: &io::Error) -> bool {
    error.raw_os_error() == Some(nix::libc::ENXIO)
}

fn valid_token(bytes: &[u8]) -> bool {
    bytes.len() == TOKEN_LEN && bytes.iter().all(u8::is_ascii_hexdigit)
}

/// The caller holds the same address lock used by socket listeners. Only remove
/// the FIFO layout we create, and leave unrelated directories and files intact.
pub(super) fn remove_stale(path: &Path) -> Result<()> {
    let dir = fs::symlink_metadata(path)?;
    let entry = path.join(ENTRY);
    ensure!(
        dir.uid() == rustix::process::geteuid().as_raw()
            && dir.mode() & 0o022 == 0
            && fs::symlink_metadata(&entry)
                .is_ok_and(|m| m.file_type().is_fifo() && m.uid() == dir.uid()),
        "IPC address is occupied by another directory: {}",
        path.display()
    );
    match OpenOptions::new().open_sender(&entry) {
        Err(e) if no_reader(&e) => {}
        Err(e) => return Err(e.into()),
        Ok(_) => anyhow::bail!("IPC address already has a FIFO listener"),
    }
    let mut stale = Vec::new();
    for item in fs::read_dir(path)? {
        let item = item?;
        if item.file_name() == ENTRY {
            continue;
        }
        let name = item.file_name();
        let ticket = name
            .to_str()
            .and_then(|s| s.strip_suffix(".in").or_else(|| s.strip_suffix(".out")));
        ensure!(
            ticket.is_some_and(|s| valid_token(s.as_bytes())) && item.file_type()?.is_fifo(),
            "Unexpected entry in FIFO directory: {}",
            item.path().display()
        );
        stale.push(item.path());
    }
    for file in stale {
        fs::remove_file(file)?;
    }
    fs::remove_file(entry)?;
    Ok(fs::remove_dir(path)?)
}

pub(super) struct Listener {
    path: PathBuf,
    reader: BufReader<Receiver>,
    _keep_open: Sender,
    ticket: Vec<u8>,
    pending: FuturesUnordered<BoxFuture<'static, Result<ControlStream>>>,
    _lock: fs::File,
}

impl Listener {
    pub(super) fn bind(path: &Path, lock: fs::File) -> Result<Self> {
        let staging = tempfile::Builder::new()
            .prefix(".paxri-ipc-")
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in(path.parent().unwrap())?;
        let entry = staging.path().join(ENTRY);
        make_fifo(&entry, 0o620)?;
        let reader = OpenOptions::new().open_receiver(&entry)?;
        let keep_open = OpenOptions::new().open_sender(&entry)?;
        // Group operators may traverse to their random ticket. Only the owner
        // can list tickets, read the rendezvous FIFO or create session files.
        fs::set_permissions(staging.path(), fs::Permissions::from_mode(0o2710))?;
        fs::rename(staging.path(), path)?;
        let _ = staging.keep();
        Ok(Self {
            path: path.to_owned(),
            reader: BufReader::new(reader),
            _keep_open: keep_open,
            ticket: Vec::with_capacity(TOKEN_LEN + 1),
            pending: FuturesUnordered::new(),
            _lock: lock,
        })
    }
}

#[async_trait::async_trait]
impl StreamAcceptor for Listener {
    async fn accept_stream(&mut self) -> Result<Option<ControlStream>> {
        loop {
            tokio::select! {
                Some(result) = self.pending.next(), if !self.pending.is_empty() => {
                    if let Ok(stream) = result { return Ok(Some(stream)); }
                }
                byte = self.reader.read_u8(), if self.pending.len() < paxri_config::limits::DEFAULT_MAX_MANAGEMENT_CONNECTIONS => {
                    let byte = byte?;
                    if byte == b'\n' {
                        if valid_token(&self.ticket) {
                            let token = std::str::from_utf8(&self.ticket).expect("ASCII ticket");
                            let base = self.path.join(token);
                            self.pending.push(Box::pin(async move {
                                timeout(DEADLINE, accept_ticket(base)).await?
                            }));
                        }
                        self.ticket.clear();
                    } else if self.ticket.len() <= TOKEN_LEN {
                        self.ticket.push(byte);
                    }
                }
            }
        }
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        self.pending.clear(); // Unlink incomplete handshakes before releasing the address lock.
        let _ = fs::remove_file(self.path.join(ENTRY));
        let _ = fs::remove_dir(&self.path);
    }
}

struct SessionFifo(PathBuf);

impl SessionFifo {
    fn create(path: PathBuf) -> Result<Self> {
        mkfifo(path.as_path(), Mode::S_IRUSR | Mode::S_IWUSR)?;
        let fifo = Self(path);
        fs::set_permissions(&fifo.0, fs::Permissions::from_mode(0o660))?;
        Ok(fifo)
    }
}

impl Drop for SessionFifo {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

async fn accept_ticket(base: PathBuf) -> Result<ControlStream> {
    let requests = SessionFifo::create(base.with_extension("in"))?;
    let replies = SessionFifo::create(base.with_extension("out"))?;
    let opts = OpenOptions::new();
    let guard_out = opts.open_receiver(&replies.0)?;
    let mut output = opts.open_sender(&replies.0)?;
    let mut input = opts.open_receiver(&requests.0)?;
    let guard_in = opts.open_sender(&requests.0)?;
    ensure!(
        input.read_u8().await? == HELLO,
        "Invalid FIFO client handshake"
    );
    drop((requests, replies, guard_in, guard_out));
    output.write_u8(HELLO).await?;
    Ok(Box::new(tokio::io::join(input, output)))
}

pub(super) async fn connect(path: &Path) -> Result<ControlStream> {
    let entry = path.join(ENTRY);
    let opts = OpenOptions::new();
    let mut rendezvous = opts.open_sender(&entry).map_err(|e| {
        if no_reader(&e) {
            io::Error::from(io::ErrorKind::ConnectionRefused)
        } else {
            e
        }
    })?;
    let mut nonce = [0u8; 16];
    getrandom::fill(&mut nonce).context("create FIFO connection ticket")?;
    let token = format!("{:032x}", u128::from_be_bytes(nonce));
    let record = format!("{token}\n");
    // One write below POSIX PIPE_BUF preserves ticket boundaries across processes.
    ensure!(
        rendezvous.write(record.as_bytes()).await? == record.len(),
        "Incomplete FIFO ticket"
    );
    drop(rendezvous);
    let base = path.join(token);
    let requests = base.with_extension("in");
    let replies = base.with_extension("out");
    timeout(DEADLINE, async {
        let mut delay = Duration::from_millis(1);
        let (mut output, mut input) = loop {
            match opts
                .open_sender(&requests)
                .and_then(|w| Ok((w, opts.open_receiver(&replies)?)))
            {
                Ok(pair) => break pair,
                Err(e)
                    if no_reader(&e)
                        || matches!(
                            e.kind(),
                            io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied
                        ) =>
                {
                    sleep(delay).await;
                    delay = (delay * 2).min(Duration::from_millis(20));
                }
                Err(e) => return Err(e.into()),
            }
        };
        output.write_u8(HELLO).await?;
        ensure!(
            input.read_u8().await? == HELLO,
            "Invalid gateway FIFO handshake"
        );
        Ok(Box::new(tokio::io::join(input, output)) as ControlStream)
    })
    .await
    .context("gateway FIFO handshake timed out")?
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bind_shared;
    use paxri_config::startup::IpcTransport;

    #[tokio::test]
    async fn an_existing_endpoint_reconnects_after_a_transport_change() -> Result<()> {
        let parent = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()?;
        let path = parent.path().join("gateway");
        let endpoint = crate::shared_endpoint(&path);
        for transport in [IpcTransport::Socket, IpcTransport::Fifo] {
            let mut listener = bind_shared(&path, transport).await?;
            let (server, mut client) = tokio::try_join!(listener.accept_stream(), endpoint.open_stream())?;
            let mut server = server.expect("shared listener closed");
            client.write_u8(42).await?;
            assert_eq!(server.read_u8().await?, 42);
        }
        Ok(())
    }

    #[tokio::test]
    async fn abandoned_tickets_do_not_block_clients_or_occupy_the_address_after_stop() -> Result<()>
    {
        let parent = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()?;
        let path = parent.path().join("gateway");
        let mut listener = bind_shared(&path, IpcTransport::Fifo).await?;
        assert!(bind_shared(&path, IpcTransport::Socket).await.is_err());
        let mut entry = OpenOptions::new().open_sender(path.join(ENTRY))?;
        entry
            .write_all(b"bad\n00000000000000000000000000000000\n")
            .await?;
        let (server, mut client) = tokio::try_join!(listener.accept_stream(), connect(&path))?;
        let mut server = server.unwrap();
        drop(listener);
        assert!(!path.exists());
        client.write_u8(42).await?;
        assert_eq!(server.read_u8().await?, 42);
        drop(client);
        assert_eq!(server.read(&mut [0u8]).await?, 0);
        Ok(())
    }

    #[tokio::test]
    async fn stale_recovery_preserves_unrelated_files_and_allows_a_transport_switch() -> Result<()>
    {
        let parent = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()?;
        let path = parent.path().join("gateway");
        fs::create_dir(&path)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o2710))?;
        let other = path.join("important");
        fs::write(&other, "keep")?;
        assert!(bind_shared(&path, IpcTransport::Fifo).await.is_err());
        make_fifo(&path.join(ENTRY), 0o620)?;
        let incomplete = path.join("1234567890abcdef1234567890abcdef.in");
        make_fifo(&incomplete, 0o660)?;
        assert!(bind_shared(&path, IpcTransport::Socket).await.is_err());
        assert!(incomplete.exists() && fs::read_to_string(&other)? == "keep");
        fs::remove_file(other)?;
        let socket = bind_shared(&path, IpcTransport::Socket).await?;
        assert!(fs::metadata(&path)?.file_type().is_socket());
        drop(socket);
        Ok(())
    }
}
