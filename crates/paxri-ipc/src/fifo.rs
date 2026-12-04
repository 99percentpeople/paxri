//! One exclusive local connection between a launcher and its child. Open the
//! parent's pipe ends before spawning so startup never depends on open order.
use crate::ControlStream;
use anyhow::{Result, ensure};
use std::path::Path;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
#[cfg(windows)]
use {anyhow::Context, std::path::PathBuf};

const HELLO: &[u8; 8] = b"PAXFIFO1";

pub struct Listener {
    #[cfg(unix)]
    dir: tempfile::TempDir,
    #[cfg(unix)]
    io: ControlStream,
    // Hold the opposite ends until the child's hello. This prevents ENXIO at
    // open and an early EOF before the child has opened its reply FIFO.
    #[cfg(unix)]
    _guards: (
        tokio::net::unix::pipe::Receiver,
        tokio::net::unix::pipe::Sender,
    ),
    #[cfg(windows)]
    name: PathBuf,
    #[cfg(windows)]
    listener: crate::ControlListener,
}

#[cfg(unix)]
const REQUESTS: &str = "to-gateway";
#[cfg(unix)]
const REPLIES: &str = "from-gateway";

impl Listener {
    pub async fn bind() -> Result<Self> {
        #[cfg(unix)]
        {
            use nix::{sys::stat::Mode, unistd::mkfifo};
            use std::os::unix::fs::PermissionsExt;
            use tokio::net::unix::pipe::OpenOptions;
            let dir = tempfile::Builder::new()
                .prefix("paxri-fifo-")
                .permissions(std::fs::Permissions::from_mode(0o700))
                .tempdir()?;
            let requests = dir.path().join(REQUESTS);
            let replies = dir.path().join(REPLIES);
            for path in [&requests, &replies] {
                mkfifo(path.as_path(), Mode::S_IRUSR | Mode::S_IWUSR)?;
            }
            let pipes = OpenOptions::new();
            let request_guard = pipes.open_receiver(&requests)?;
            let reader = pipes.open_receiver(&replies)?;
            let reply_guard = pipes.open_sender(&replies)?;
            let writer = pipes.open_sender(&requests)?;
            Ok(Self {
                dir,
                io: Box::new(tokio::io::join(reader, writer)),
                _guards: (request_guard, reply_guard),
            })
        }
        #[cfg(windows)]
        {
            let mut nonce = [0u8; 16];
            getrandom::fill(&mut nonce).context("create private pipe name")?;
            let name = PathBuf::from(format!("paxri-private-{:032x}", u128::from_le_bytes(nonce)));
            let listener = crate::ControlListener::bind(&name).await?;
            Ok(Self { name, listener })
        }
    }

    pub fn path(&self) -> &Path {
        #[cfg(unix)]
        return self.dir.path();
        #[cfg(windows)]
        return &self.name;
    }

    pub async fn accept(self) -> Result<ControlStream> {
        #[cfg(unix)]
        let mut io = self.io;
        #[cfg(windows)]
        let mut io: ControlStream = Box::new(self.listener.accept().await?);
        let mut hello = [0u8; HELLO.len()];
        io.read_exact(&mut hello).await?;
        ensure!(&hello == HELLO, "unexpected private pipe handshake");
        #[cfg(unix)]
        self.dir.close()?;
        Ok(io)
    }
}

pub async fn connect(path: &Path) -> Result<ControlStream> {
    #[cfg(unix)]
    let mut io = open_fifos(path)?;
    #[cfg(windows)]
    let mut io: ControlStream = Box::new(crate::connect_local(path).await?);
    io.write_all(HELLO).await?;
    io.flush().await?;
    Ok(io)
}

#[cfg(unix)]
fn open_fifos(path: &Path) -> Result<ControlStream> {
    use rustix::fs::{FileType, Mode, OFlags, fstat, open, openat};
    use tokio::net::unix::pipe::{Receiver, Sender};
    let dir = open(
        path,
        OFlags::DIRECTORY | OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
        Mode::empty(),
    )?;
    let uid = rustix::process::geteuid().as_raw();
    let meta = fstat(&dir)?;
    ensure!(
        meta.st_uid == uid && meta.st_mode & 0o077 == 0,
        "FIFO directory must be private and owned by the gateway user"
    );
    let open_end = |name, access| {
        let fd = openat(
            &dir,
            name,
            access | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        let meta = fstat(&fd)?;
        ensure!(
            FileType::from_raw_mode(meta.st_mode) == FileType::Fifo
                && meta.st_uid == uid
                && meta.st_mode & 0o077 == 0,
            "expected a private FIFO at {name}"
        );
        Ok::<_, anyhow::Error>(fd)
    };
    let reader = Receiver::from_owned_fd(open_end(REQUESTS, OFlags::RDONLY)?)?;
    let writer = Sender::from_owned_fd(open_end(REPLIES, OFlags::WRONLY)?)?;
    Ok(Box::new(tokio::io::join(reader, writer)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn named_pipe_is_private_after_rendezvous_and_delivers_owner_eof() -> Result<()> {
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let listener = Listener::bind().await?;
            let path = listener.path().to_owned();
            #[cfg(unix)]
            {
                use std::os::unix::fs::{FileTypeExt, PermissionsExt};
                assert_eq!(path.metadata()?.permissions().mode() & 0o777, 0o700);
                for name in [REQUESTS, REPLIES] {
                    let metadata = path.join(name).metadata()?;
                    assert!(metadata.file_type().is_fifo());
                    assert_eq!(metadata.permissions().mode() & 0o777, 0o600);
                }
            }
            let (mut parent, mut child) = tokio::try_join!(listener.accept(), connect(&path))?;
            #[cfg(unix)]
            assert!(!path.exists());
            parent.write_all(b"request").await?;
            let mut data = [0u8; 7];
            child.read_exact(&mut data).await?;
            assert_eq!(&data, b"request");
            child.write_u8(17).await?;
            assert_eq!(parent.read_u8().await?, 17);
            drop(parent);
            assert_eq!(child.read(&mut data).await?, 0);
            Ok(())
        })
        .await?
    }
}
