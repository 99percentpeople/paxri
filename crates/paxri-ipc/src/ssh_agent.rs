//! The initiating client selects the agent. Only its gateway opens it for a peer.
use anyhow::{Context, Result, ensure};
use std::path::{Path, PathBuf};
#[cfg(unix)]
use tokio::net::UnixStream as AgentStream;
#[cfg(windows)]
use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeClient as AgentStream};

#[cfg(windows)]
const OPENSSH_PIPE: &str = r"\\.\pipe\openssh-ssh-agent";

/// Check the initiating user's agent before creating or taking over a shell.
pub async fn local_path() -> Result<PathBuf> {
    let configured = std::env::var_os("SSH_AUTH_SOCK").filter(|value| !value.is_empty());
    #[cfg(unix)]
    let path = PathBuf::from(configured.context("Set SSH_AUTH_SOCK to a running SSH agent")?);
    #[cfg(windows)]
    let path = PathBuf::from(configured.unwrap_or_else(|| OPENSSH_PIPE.into()));
    drop(connect(&path).await?);
    Ok(path)
}

pub fn validate_path(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt;
        ensure!(
            path.is_absolute() && std::fs::metadata(path).is_ok_and(|m| m.file_type().is_socket()),
            "SSH_AUTH_SOCK must point to an absolute Unix socket"
        );
    }
    #[cfg(windows)]
    {
        const PREFIX: &str = r"\\.\pipe\";
        let valid = path
            .to_str()
            .and_then(|s| s.split_at_checked(PREFIX.len()))
            .is_some_and(|(prefix, name)| {
                prefix.eq_ignore_ascii_case(PREFIX)
                    && !matches!(name, "" | "." | "..")
                    && !name.contains(['\\', '/', ':', '\0'])
            });
        ensure!(
            valid,
            r"SSH_AUTH_SOCK must name a local Windows pipe (\\.\pipe\NAME)"
        );
    }
    Ok(())
}

pub async fn connect(path: &Path) -> Result<AgentStream> {
    validate_path(path)?;
    #[cfg(unix)]
    {
        AgentStream::connect(path)
            .await
            .context("Connect to local SSH agent")
    }
    #[cfg(windows)]
    {
        use std::time::Duration;
        use windows_sys::Win32::Foundation::ERROR_PIPE_BUSY;
        // A pipe instance serves one client. Give the provider time to accept another.
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                match ClientOptions::new().open(path) {
                    Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) => {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                    result => return result,
                }
            }
        })
        .await.context("Timed out waiting for the local SSH agent pipe")?
        .with_context(|| format!("Cannot connect to the SSH agent at {}. Start the local agent before enabling forwarding", path.display()))
    }
}

#[cfg(all(windows, test))]
mod tests {
    use super::*;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::windows::named_pipe::ServerOptions,
    };

    #[test]
    fn accepts_only_local_named_pipes() {
        for path in [OPENSSH_PIPE, r"\\.\PIPE\custom-agent"] {
            assert!(validate_path(Path::new(path)).is_ok(), "{path}");
        }
        for path in [
            r"\\otherhost\pipe\agent",
            r"\\?\pipe\agent",
            r"C:\agent",
            r"\\.\pipe\",
            r"\\.\pipe\..",
            r"\\.\pipe\..\agent",
            r"\\.\pipe\foo/bar",
            "agent",
        ] {
            assert!(validate_path(Path::new(path)).is_err(), "{path}");
        }
    }

    #[tokio::test]
    async fn exchanges_agent_frames_over_a_windows_pipe() {
        let path = PathBuf::from(format!(r"\\.\pipe\paxri-test-agent-{}", std::process::id()));
        let mut server = ServerOptions::new()
            .first_pipe_instance(true)
            .create(&path)
            .unwrap();
        let mut client = connect(&path).await.unwrap();
        server.connect().await.unwrap();
        client.write_all(&[0, 0, 0, 1, 11]).await.unwrap();
        let mut request = [0; 5];
        server.read_exact(&mut request).await.unwrap();
        assert_eq!(request, [0, 0, 0, 1, 11]);
        server
            .write_all(&[0, 0, 0, 5, 12, 0, 0, 0, 0])
            .await
            .unwrap();
        let mut reply = [0; 9];
        client.read_exact(&mut reply).await.unwrap();
        assert_eq!(reply, [0, 0, 0, 5, 12, 0, 0, 0, 0]);
    }
}
