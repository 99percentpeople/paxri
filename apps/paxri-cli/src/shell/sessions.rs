use super::{Size, forwarding};
use anyhow::{Context, Result, ensure};
use paxri_control::{
    ControlStream,
    terminal::managed::{self, Key, Request},
};

use paxri_args::ShellOptions;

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

async fn connected_peer(ipc: &paxri_control::Endpoint, peer: &str) -> Result<String> {
    let status = paxri_control::peer_status(ipc, peer, false).await?;
    let id = status.device_id;
    if status.connections.as_ref().is_none_or(Vec::is_empty) {
        paxri_control::peer_status(ipc, &id, true).await?;
    }
    Ok(id)
}

pub(super) async fn list_shells(ipc: &paxri_control::Endpoint, peer: Option<&str>) -> Result<()> {
    let id = match peer {
        Some(peer) => Some(connected_peer(ipc, peer).await?),
        None => None,
    };
    let choices = paxri_control::list_shells(ipc, id).await?;
    println!("  {:<20}  DESCRIPTION", "SHELL");
    for choice in choices {
        let mark = if choice.selected { "*" } else { " " };
        let suffix = if choice.available { "" } else { " (unavailable)" };
        // Treat text from a peer as data even when the output is a terminal.
        let clean = |s: &str| s.chars().filter(|c| !c.is_control()).collect::<String>();
        let label = if choice.label == choice.selector { String::new() } else { clean(&choice.label) };
        let row = format!("{mark} {:<20}  {label}{suffix}", clean(&choice.selector));
        println!("{}", row.trim_end());
    }
    Ok(())
}

async fn directory(ipc: &paxri_control::Endpoint, peer: Option<&str>) -> Result<(Option<String>, Vec<Key>)> {
    let Some(peer) = peer else {
        let (_, keys) = paxri_control::local_terminal(ipc, Request::List).await?;
        return Ok((None, keys));
    };
    let id = connected_peer(ipc, peer).await?;
    let (_, keys) = paxri_control::managed_terminal(ipc, id.clone(), Request::List).await?;
    Ok((Some(id), keys))
}

pub(super) async fn list(ipc: &paxri_control::Endpoint, peer: Option<&str>) -> Result<()> {
    let (_, keys) = directory(ipc, peer).await?;
    if keys.is_empty() {
        println!("No sessions on {}", peer.unwrap_or("this computer"));
    } else {
        println!("SESSION  ID");
        for key in keys {
            println!("{:<7}  {}", key.number, session_id(key));
        }
    }
    Ok(())
}

pub(super) async fn open(
    args: ShellOptions,
    ipc: &paxri_control::Endpoint,
    peer: Option<&str>,
    size: Size,
) -> Result<(ControlStream, Vec<u8>, Option<forwarding::ForwardingLease>)> {
    let forwarded = args.agent || args.x11;
    ensure!(!forwarded || peer.is_some(), "Terminal forwarding requires a paired device");
    if let Some(peer) = peer && args.attach.is_none() && args.shell.is_none() && !forwarded {
        return Ok((
            paxri_control::open_terminal(ipc, peer.to_owned(), size).await?,
            Vec::new(), None,
        ));
    }
    let (id, available) = directory(ipc, peer).await?;
    let key = match &args.attach {
        Some(selector) => select_key(&available, selector)?,
        None => Key::new(
            available.iter().map(|k| k.number).max().unwrap_or(0)
                .checked_add(1).context("Session numbers exhausted")?,
        )?,
    };
    let action = if args.attach.is_some() {
        Request::Attach(key, size)
    } else if let Some(shell) = args.shell {
        Request::CreateShell(key, size, shell, Default::default())
    } else {
        Request::Create(key, size)
    };
    let (mut socket, lease) = match id {
        None => (paxri_control::local_terminal(ipc, action).await?.0, None),
        Some(id) if forwarded => {
            let (stream, lease) = forwarding::connect(ipc, id, action, args.agent, args.x11).await?;
            (stream, Some(lease))
        }
        Some(id) => (paxri_control::managed_terminal(ipc, id, action).await?.0, None),
    };
    let replay = managed::read_history(&mut socket).await?;
    Ok((socket, replay, lease))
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
