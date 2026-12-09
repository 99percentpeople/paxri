//! Bounded history owned by one gateway generation. Subscribers replay before following.
use iroh::endpoint::Connection;
use paxri_core::{
    connection::unix_time_ms,
    network_log::{CAPACITY, ConnectionKey, EventKind, Level, NetworkEvent},
};
use std::collections::VecDeque;
use tokio::sync::watch;

pub(crate) type Journal = watch::Sender<VecDeque<NetworkEvent>>;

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
        log::log!(target: "paxri_native::gateway::turn", match level {
            Level::Info => log::Level::Info, Level::Warn => log::Level::Warn, Level::Debug => log::Level::Debug,
        }, "{message}");
        self.write(EventKind::Turn, level, message);
    }

    #[cfg(test)]
    pub(crate) fn detached() -> Self {
        Self {
            journal: watch::Sender::new(VecDeque::new()),
            key: ConnectionKey {
                peer: "test-peer".into(),
                id: 0,
                opened_ms: 0,
            },
        }
    }

    #[cfg(test)]
    pub(crate) fn messages(&self) -> Vec<String> {
        self.journal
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
    if message.len() > 768 {
        message.truncate(message.floor_char_boundary(765));
        message.push('…');
    }
    journal.send_modify(|events| {
        let seq = events.back().map_or(1, |e| e.seq + 1);
        if events.len() == CAPACITY {
            events.pop_front();
        }
        events.push_back(NetworkEvent {
            seq,
            time_ms: unix_time_ms(),
            connection: key.cloned(),
            kind,
            level,
            message,
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;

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
