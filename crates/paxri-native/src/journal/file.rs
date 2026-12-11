//! The profile's single JSON Lines file. All writers share the existing profile lock.
use super::{CAPACITY, MAX_MESSAGE_BYTES, NetworkEvent};
use anyhow::{Result, ensure};
use paxri_config::file::{journal_path, prepare_log_names, with_lock};
use std::{
    collections::VecDeque,
    fs::{File, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    path::Path,
};
use tempfile::NamedTempFile;

const MAX_BYTES: usize = 4 * 1024 * 1024;
const KEEP_BYTES: usize = MAX_BYTES / 2;

fn decode(line: &[u8]) -> Option<NetworkEvent> {
    // Includes room for JSON escapes in a full-sized message.
    if line.len() > 8192 {
        return None;
    }
    let row: NetworkEvent = serde_json::from_slice(line).ok()?;
    (row.message.len() <= MAX_MESSAGE_BYTES
        && row
            .connection
            .as_ref()
            .is_none_or(|key| key.peer.len() <= 64))
    .then_some(row)
}

/// Read at most one extra byte to distinguish a line boundary from a partial first record.
fn tail(file: &mut File, len: u64, budget: usize) -> io::Result<Vec<u8>> {
    let start = len.saturating_sub(budget as u64);
    file.seek(SeekFrom::Start(start.saturating_sub(1)))?;
    let mut bytes = Vec::new();
    file.take(budget as u64 + 1).read_to_end(&mut bytes)?;
    if start > 0 {
        let skip = bytes
            .iter()
            .position(|b| *b == b'\n')
            .map_or(bytes.len(), |i| i + 1);
        bytes.drain(..skip);
    }
    Ok(bytes)
}

fn replace(path: &Path, retained: &[u8], record: &[u8]) -> Result<()> {
    let mut temp = NamedTempFile::new_in(path.parent().expect("profile directory"))?;
    temp.write_all(retained)?;
    temp.write_all(record)?;
    temp.as_file().sync_all()?;
    temp.persist(path)?;
    Ok(())
}

pub(super) fn read_network_events(profile: &Path) -> Result<VecDeque<NetworkEvent>> {
    with_lock(profile, true, |profile| {
        let path = journal_path(profile);
        prepare_log_names(profile)?;
        let mut file = match File::open(&path) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(VecDeque::new()),
            Err(e) => return Err(e.into()),
        };
        let len = file.metadata()?.len();
        let oversized = len > MAX_BYTES as u64;
        let mut bytes = tail(
            &mut file,
            len,
            if oversized { KEEP_BYTES } else { MAX_BYTES },
        )?;
        drop(file);
        let torn = !bytes.is_empty() && !bytes.ends_with(b"\n");
        if torn {
            let start = bytes.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
            if serde_json::from_slice::<serde_json::Value>(&bytes[start..])
                .is_ok_and(|v| v.is_object())
            {
                bytes.push(b'\n');
                if bytes.len() > MAX_BYTES {
                    let first = bytes.iter().position(|b| *b == b'\n').unwrap();
                    bytes.drain(..=first);
                }
            } else {
                bytes.truncate(start);
            }
        }
        if torn || oversized {
            replace(&path, &bytes, &[])?;
        }
        let mut events = VecDeque::new();
        for row in bytes
            .rsplit(|b| *b == b'\n')
            .filter_map(decode)
            .take(CAPACITY)
        {
            events.push_front(row);
        }
        Ok(events)
    })
}

pub(super) fn append(profile: &Path, row: &impl serde::Serialize) -> Result<()> {
    let mut record = serde_json::to_vec(row)?;
    record.push(b'\n');
    ensure!(
        record.len() <= KEEP_BYTES,
        "journal record exceeds file limit"
    );
    with_lock(profile, true, |profile| {
        let path = journal_path(profile);
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&path)?;
        let len = file.seek(SeekFrom::End(0))?;
        if len + record.len() as u64 <= MAX_BYTES as u64 {
            if let Err(error) = file.write_all(&record) {
                // Keep the next successful append separate after a short write (e.g. ENOSPC).
                file.set_len(len)?;
                return Err(error.into());
            }
        } else {
            let retained = tail(&mut file, len, KEEP_BYTES)?;
            drop(file);
            replace(&path, &retained, &record)?;
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use paxri_core::network_log::{EventKind, Level};
    #[test]
    fn adopts_old_name_and_preserves_other_record_kinds() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let profile = dir.path().join("node.toml");
        std::fs::write(&profile, "version=1\n")?;
        let legacy = dir.path().join("node.network.jsonl");
        let other = br#"{"kind":"startup","message":"ready"}"#;
        std::fs::write(&legacy, other)?;
        assert!(read_network_events(&profile)?.is_empty());
        assert_eq!(
            std::fs::read(dir.path().join(paxri_config::file::DEFAULT_LOG))?,
            [other.as_slice(), b"\n"].concat()
        );
        assert!(!legacy.exists());
        assert_ne!(
            journal_path(&dir.path().join("custom.jsonl")),
            dir.path().join("custom.jsonl")
        );
        Ok(())
    }

    #[test]
    fn compaction_keeps_complete_newest_records_in_one_file() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let profile = dir.path().join("work.toml");
        let path = journal_path(&profile);
        let mut row = NetworkEvent {
            seq: 1,
            time_ms: 0,
            connection: None,
            kind: EventKind::Route,
            level: Level::Info,
            message: "路径".repeat(80),
        };
        let mut line = serde_json::to_vec(&row)?;
        line.push(b'\n');
        std::fs::write(&path, line.repeat(MAX_BYTES / line.len()))?;
        row.seq = 2;
        append(&profile, &row)?;
        let contents = std::fs::read(&path)?;
        assert!(contents.len() <= KEEP_BYTES + line.len());
        let lines: Vec<_> = contents.split_inclusive(|b| *b == b'\n').collect();
        assert!(lines.len() > 1 && lines.iter().all(|line| decode(line).is_some()));
        assert_eq!(read_network_events(&profile)?.back().unwrap().seq, 2);
        assert!(!path.with_added_extension("1").exists());
        Ok(())
    }
}
