use super::{Size, forwarding};
use anyhow::{Context, Result, ensure};
use paxri_control::{
    ControlStream,
    terminal::managed::{self, Key, Request},
};
use std::path::Path;

#[derive(clap::Args, Debug, Default)]
pub struct Options {
    /// List this device's managed shells on the peer
    #[arg(long, conflicts_with_all = ["attach", "x11", "agent"])]
    pub(super) list: bool,
    /// Resume a shell by its session number or full ID
    #[arg(long, value_name = "SESSION")]
    attach: Option<String>,
    /// Forward this desktop's X11 display with untrusted authorization
    #[arg(short = 'X', long)]
    x11: bool,
    /// Forward this user's SSH agent for listing keys and signing
    #[arg(short = 'A', long)]
    agent: bool,
}

fn session_id(key: Key) -> String {
    format!("{}-{:016x}", key.number, key.nonce)
}

fn select_key(keys: &[Key], selector: &str) -> Result<Key> {
    let number = selector.parse::<usize>().ok();
    let mut matches = keys.iter().filter(|key| {
        number == Some(key.number) || session_id(**key).eq_ignore_ascii_case(selector)
    });
    let key = matches
        .next()
        .with_context(|| format!("No session {selector}. Run shell --list for this peer."))?;
    ensure!(
        matches.next().is_none(),
        "Several sessions have number {selector}. Use a full ID from --list."
    );
    Ok(*key)
}

async fn directory(ipc: &Path, peer: &str) -> Result<(String, Vec<Key>)> {
    let status = paxri_control::peer_status(ipc, peer, false).await?;
    let id = status.device_id;
    if status.connections.as_ref().is_none_or(Vec::is_empty) {
        paxri_control::peer_status(ipc, &id, true).await?;
    }
    let (_, keys) = paxri_control::managed_terminal(ipc, id.clone(), Request::List).await?;
    Ok((id, keys))
}

pub(super) async fn list(ipc: &Path, peer: &str) -> Result<()> {
    let (_, keys) = directory(ipc, peer).await?;
    if keys.is_empty() {
        println!("No sessions on {peer}");
    } else {
        println!("SESSION  ID");
        for key in keys {
            println!("{:<7}  {}", key.number, session_id(key));
        }
    }
    Ok(())
}

impl Options {
    pub(super) async fn open(
        self,
        ipc: &Path,
        peer: &str,
        size: Size,
    ) -> Result<(ControlStream, Vec<u8>, Option<forwarding::ForwardingLease>)> {
        let forwarded = self.agent || self.x11;
        if self.attach.is_some() || forwarded {
            let (id, available) = directory(ipc, peer).await?;
            let attach = self.attach.is_some();
            let key = match &self.attach {
                Some(selector) => select_key(&available, selector)?,
                None => Key::new(
                    available
                        .iter()
                        .map(|k| k.number)
                        .max()
                        .unwrap_or(0)
                        .checked_add(1)
                        .context("Session numbers exhausted")?,
                )?,
            };
            let (mut socket, lease) = if forwarded {
                let (stream, lease) = forwarding::connect(ipc, id, key, size, attach, self.agent, self.x11).await?;
                (stream, Some(lease))
            } else {
                (paxri_control::managed_terminal(ipc, id, Request::Attach(key, size)).await?.0, None)
            };
            let replay = managed::read_history(&mut socket).await?;
            Ok((socket, replay, lease))
        } else {
            Ok((
                paxri_control::open_terminal(ipc, peer.to_owned(), size).await?,
                Vec::new(), None,
            ))
        }
    }
}

// OpenSSH-style escapes are recognized only at the start of a line in a managed shell.
pub(super) struct Escapes {
    line_start: bool,
    tilde: bool,
}
impl Escapes {
    pub(super) fn new() -> Self {
        Self {
            line_start: true,
            tilde: false,
        }
    }
    pub(super) fn input(&mut self, bytes: &[u8]) -> (Vec<u8>, bool) {
        let mut result = Vec::with_capacity(bytes.len());
        for &byte in bytes {
            if self.tilde {
                self.tilde = false;
                if byte == b'.' {
                    return (result, true);
                }
                if byte != b'~' {
                    result.push(b'~');
                }
            } else if self.line_start && byte == b'~' {
                self.tilde = true;
                continue;
            }
            self.line_start = matches!(byte, b'\r' | b'\n');
            result.push(byte);
        }
        (result, false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ambiguous_numbers_require_full_ids() {
        let keys = [
            Key {
                number: 1,
                nonce: 3,
            },
            Key {
                number: 1,
                nonce: 4,
            },
        ];
        assert!(select_key(&keys, "1").is_err());
        assert_eq!(select_key(&keys, &session_id(keys[1])).unwrap(), keys[1]);
        assert!(select_key(&keys, "2").is_err());
    }

    #[test]
    fn line_start_escapes_work_across_input_reads() {
        let mut escapes = Escapes::new();
        assert_eq!(escapes.input(b"one~.\r~"), (b"one~.\r".to_vec(), false));
        assert_eq!(escapes.input(b"~.\n~x\n~"), (b"~.\n~x\n".to_vec(), false));
        assert_eq!(escapes.input(b"."), (Vec::new(), true));
    }
}
