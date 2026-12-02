//! Local IPC only. Display credentials and agent paths belong to the initiating desktop.
pub mod agent;

use crate::terminal::{
    Size,
    managed::{Cookie, Key},
};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::{
    path::{Path, PathBuf},
    time::Duration,
};

pub const X11_AUTHORIZATION_SECONDS: u64 = 20 * 60;
pub const X11_AUTH: &[u8] = b"MIT-MAGIC-COOKIE-1";

/// Encode a single Xauthority record. FamilyWild also matches Xlib's local hostname normalization.
pub fn write_xauthority(mut writer: impl std::io::Write, number: u16, cookie: Cookie) -> std::io::Result<()> {
    writer.write_all(&u16::MAX.to_be_bytes())?;
    for field in [b"".as_slice(), number.to_string().as_bytes(), X11_AUTH, &cookie.0] {
        writer.write_all(&(field.len() as u16).to_be_bytes())?;
        writer.write_all(field)?;
    }
    Ok(())
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct LocalForwards {
    pub agent: Option<PathBuf>,
    pub x11: Option<Display>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Display {
    pub address: DisplayAddress,
    pub screen: u16,
    pub cookie: Cookie,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum DisplayAddress {
    Unix(PathBuf),
    Tcp { host: String, port: u16 },
}

pub async fn open(
    path: &Path,
    peer: String,
    key: Key,
    size: Size,
    attach: bool,
    local: LocalForwards,
) -> Result<crate::ControlStream> {
    let (socket, _) = crate::begin::<Vec<Key>>(
        path,
        crate::Command::ForwardedTerminal {
            peer,
            key,
            size: size.validate()?,
            attach,
            local,
        },
        Duration::from_secs(50),
    )
    .await?;
    Ok(socket)
}
