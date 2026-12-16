//! Private files must be created by the account that runs the shell, including in Termux.
use anyhow::{Context, Result};
use paxri_control::{
    shell_forwarding::{ProxyDisplay, write_xauthority},
    terminal::{managed::Cookie, pty::CommandBuilder},
};
use std::{fs::Permissions, os::unix::fs::PermissionsExt, path::Path};
use tempfile::{NamedTempFile, TempDir};
use tokio::net::UnixListener;

pub struct SessionFiles {
    directory: TempDir,
    display: Option<u16>,
}

impl SessionFiles {
    pub fn prepare(
        cmd: &mut CommandBuilder,
        parent: &Path,
        agent: bool,
        display: Option<ProxyDisplay>,
    ) -> Result<(Self, Option<UnixListener>)> {
        let directory = tempfile::Builder::new()
            .prefix("paxri-shell-")
            .permissions(Permissions::from_mode(0o700))
            .tempdir_in(parent)?;
        let listener = if agent {
            let path = directory.path().join("agent.sock");
            let listener = UnixListener::bind(&path).context("bind session SSH agent socket")?;
            cmd.env("SSH_AUTH_SOCK", path);
            Some(listener)
        } else {
            None
        };
        let files = Self {
            directory,
            display: display.map(|d| d.number),
        };
        if let Some(ProxyDisplay {
            number,
            screen,
            cookie,
        }) = display
        {
            cmd.env("DISPLAY", format!("127.0.0.1:{number}.{screen}"));
            cmd.env("XAUTHORITY", files.directory.path().join("Xauthority"));
            files.authorize(cookie)?;
        }
        Ok((files, listener))
    }

    pub fn authorize(&self, cookie: Cookie) -> Result<()> {
        let number = self.display.context("This shell has no X11 display")?;
        let mut file = NamedTempFile::new_in(self.directory.path())?;
        write_xauthority(&mut file, number, cookie)?;
        file.persist(self.directory.path().join("Xauthority"))?;
        Ok(())
    }
}
