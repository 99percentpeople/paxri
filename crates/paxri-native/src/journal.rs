//! Bounded replay and a single compacted network event log per profile.
mod file;
use iroh::endpoint::Connection;
use paxri_core::{
    connection::unix_time_ms,
    network_log::{CAPACITY, MAX_MESSAGE_BYTES, ConnectionKey, EventKind, Level, NetworkEvent, after},
};
use std::{collections::VecDeque, path::Path, sync::{Arc, mpsc}, thread};
use tokio::sync::watch;

#[derive(Clone, Debug, Default)]
pub(crate) struct Journal {
    events: watch::Sender<VecDeque<NetworkEvent>>,
    archive: Option<Arc<Archive>>,
}

#[derive(Debug)]
struct Archive {
    wake: Option<mpsc::SyncSender<()>>,
    worker: Option<thread::JoinHandle<()>>,
}

impl Drop for Archive {
    fn drop(&mut self) {
        drop(self.wake.take());
        if let Some(worker) = self.worker.take() { let _ = worker.join(); }
    }
}

impl Journal {
    pub(crate) fn open(profile: &Path) -> anyhow::Result<Self> {
        let mut history = file::read_network_events(profile)?;
        let profile = profile.to_owned();
        // Sequence numbers are subscription cursors local to this gateway generation.
        for (i, row) in history.iter_mut().enumerate() { row.seq = i as u64 + 1; }
        let mut cursor = history.back().map_or(0, |row| row.seq);
        let (events, replay) = watch::channel(history);
        let (wake, pending) = mpsc::sync_channel(1);
        let worker = thread::Builder::new().name("paxri-network-log".into()).spawn(move || {
            let mut failed = false;
            for () in pending {
                let rows = after(&replay.borrow(), cursor);
                if let Some(first) = rows.first() && first.seq > cursor + 1 {
                    log::warn!("Network history writer fell behind by {} events", first.seq - cursor - 1);
                }
                for row in rows {
                    let result = file::append(&profile, &row);
                    if let Err(e) = &result && !failed {
                        log::warn!("Could not write network history for {}: {e:#}", profile.display());
                    }
                    failed = result.is_err();
                    cursor = row.seq;
                }
            }
        })?;
        Ok(Self {
            events,
            archive: Some(Arc::new(Archive { wake: Some(wake), worker: Some(worker) })),
        })
    }

    pub(crate) fn subscribe(&self) -> watch::Receiver<VecDeque<NetworkEvent>> {
        self.events.subscribe()
    }
}

#[derive(Clone, Debug)]
pub(crate) struct ConnectionLog {
    journal: Journal,
    key: ConnectionKey,
}

impl ConnectionLog {
    pub(crate) fn new(journal: &Journal, conn: &Connection, opened_ms: i64) -> Self {
        Self {
            journal: journal.clone(),
            key: ConnectionKey {
                peer: conn.remote_id().to_string(),
                id: conn.stable_id() as u64,
                opened_ms,
            },
        }
    }

    pub(crate) fn for_link(&self, conn: &Connection, opened_ms: i64) -> Self {
        Self::new(&self.journal, conn, opened_ms)
    }

    pub(crate) fn write(&self, kind: EventKind, level: Level, message: String) {
        append(&self.journal, Some(&self.key), kind, level, message);
    }

    pub(crate) fn turn(&self, level: Level, message: String) {
        self.write(EventKind::Turn, level, message);
    }

    #[cfg(test)]
    pub(crate) fn detached() -> Self {
        Self {
            journal: Journal::default(),
            key: ConnectionKey {
                peer: "test-peer".into(),
                id: 0,
                opened_ms: 0,
            },
        }
    }

    #[cfg(test)]
    pub(crate) fn messages(&self) -> Vec<String> {
        self.journal.events
            .borrow()
            .iter()
            .map(|e| e.message.clone())
            .collect()
    }
}

pub(crate) fn append(
    journal: &Journal,
    key: Option<&ConnectionKey>,
    kind: EventKind,
    level: Level,
    mut message: String,
) {
    // Bound both memory and the worst-case JSON frame, even for escaped error strings.
    if message.len() > MAX_MESSAGE_BYTES {
        message.truncate(message.floor_char_boundary(MAX_MESSAGE_BYTES - '…'.len_utf8()));
        message.push('…');
    }
    let target = match kind {
        EventKind::Route => "paxri_native::gateway::paths",
        EventKind::Turn => "paxri_native::gateway::turn",
        EventKind::Connection | EventKind::Directory => "paxri_native::journal",
    };
    let priority = match level {
        Level::Debug => log::Level::Debug, Level::Info => log::Level::Info, Level::Warn => log::Level::Warn,
    };
    if let Some(key) = key {
        log::log!(target: target, priority, "{kind:?} peer={} connection={}: {message}", key.peer, key.id);
    } else {
        log::log!(target: target, priority, "{kind:?}: {message}");
    }
    journal.events.send_modify(|events| {
        let seq = events.back().map_or(1, |e| e.seq + 1);
        if events.len() == CAPACITY {
            events.pop_front();
        }
        let row = NetworkEvent {
            seq,
            time_ms: unix_time_ms(),
            connection: key.cloned(),
            kind,
            level,
            message,
        };
        events.push_back(row);
    });
    if let Some(archive) = &journal.archive {
        // The ring holds pending records. One outstanding wakeup covers every producer.
        let _ = archive.wake.as_ref().expect("archive running").try_send(());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restart_restores_order_and_recovers_from_a_torn_last_record() -> anyhow::Result<()> {
        use std::io::Write;
        let dir = tempfile::tempdir()?;
        let profile = dir.path().join("test.toml");
        let write = |journal: &Journal, message: &str| {
            append(journal, None, EventKind::Directory, Level::Info, message.into());
        };
        {
            let journal = Journal::open(&profile)?;
            write(&journal, "first");
            write(&journal, "second");
        }
        let path = profile.with_extension("jsonl");
        std::fs::OpenOptions::new().append(true).open(path)?.write_all(b"{")?;
        {
            let journal = Journal::open(&profile)?;
            write(&journal, "third");
        }
        let journal = Journal::open(&profile)?;
        let replay = journal.subscribe();
        let rows = replay.borrow();
        assert_eq!(rows.iter().map(|e| (e.seq, e.message.as_str())).collect::<Vec<_>>(),
            [(1, "first"), (2, "second"), (3, "third")]);
        Ok(())
    }

    #[test]
    fn a_stalled_file_writer_does_not_block_event_producers() -> anyhow::Result<()> {
        use std::time::Duration;
        let dir = tempfile::tempdir()?;
        let profile = dir.path().join("work.toml");
        let journal = Journal::open(&profile)?;
        let (done, finished) = mpsc::channel();
        thread::scope(|scope| -> anyhow::Result<()> {
            paxri_config::file::with_lock(&profile, true, |_| {
                scope.spawn(|| {
                    for i in 0..512 {
                        append(&journal, None, EventKind::Directory, Level::Info, i.to_string());
                    }
                    done.send(()).unwrap();
                });
                finished.recv_timeout(Duration::from_secs(5))?;
                Ok(())
            })
        })?;
        drop(journal); // Flush pending rows after releasing the profile lock.
        let rows = file::read_network_events(&profile)?;
        assert_eq!(rows.len(), 512);
        assert!(rows.iter().enumerate().all(|(i, row)| row.message == i.to_string()));
        Ok(())
    }

    #[test]
    fn replay_is_bounded_ordered_and_unicode_safe_without_subscribers() {
        let journal = Journal::default();
        let key = ConnectionKey {
            peer: "peer".into(),
            id: 42,
            opened_ms: 1,
        };
        let sink = ConnectionLog {
            journal: journal.clone(),
            key: key.clone(),
        };
        for _ in 0..CAPACITY + 5 {
            sink.write(EventKind::Turn, Level::Warn, "🌐".repeat(256));
        }
        let replay = journal.subscribe();
        let rows = replay.borrow();
        assert_eq!(rows.len(), CAPACITY);
        assert_eq!(rows.front().unwrap().seq, 6);
        let last = rows.back().unwrap();
        assert_eq!(last.seq, (CAPACITY + 5) as u64);
        assert_eq!(last.connection.as_ref(), Some(&key));
        assert!(last.message.ends_with('…') && last.message.len() <= 768);
    }
}
