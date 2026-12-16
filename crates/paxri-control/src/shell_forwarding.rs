//! Local IPC only. Display credentials and agent paths belong to the initiating desktop.

use crate::terminal::{
    managed::{Cookie, Key, Request},
};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::{
    path::PathBuf,
    time::Duration,
};

pub const X11_AUTHORIZATION_SECONDS: u64 = 20 * 60;
pub const X11_AUTH: &[u8] = b"MIT-MAGIC-COOKIE-1";

/// Shell-side X11 endpoint. Only the substitute cookie enters the shell account.
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct ProxyDisplay {
    pub number: u16,
    pub screen: u16,
    pub cookie: Cookie,
}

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
    endpoint: &crate::Endpoint,
    peer: String,
    action: Request,
    local: LocalForwards,
) -> Result<crate::ControlStream> {
    // A distinct command keeps older gateways from silently ignoring an override.
    let command = match action {
        Request::CreateShell(key, size, shell, _) => crate::Command::ForwardedShell {
            peer, key, size: size.validate()?, shell, local,
        },
        Request::Create(key, size) | Request::Attach(key, size) => crate::Command::ForwardedTerminal {
            peer, key, size: size.validate()?, attach: matches!(action, Request::Attach(..)), local,
        },
        _ => anyhow::bail!("Invalid terminal forwarding action"),
    };
    let (socket, _) = crate::begin::<Vec<Key>>(
        endpoint,
        command,
        Duration::from_secs(50),
    )
    .await?;
    Ok(socket)
}
