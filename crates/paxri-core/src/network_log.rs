//! Local network diagnostic records shared by the gateway and both front ends.
use serde::{Deserialize, Serialize};

pub const CAPACITY: usize = 4096;
pub const MAX_MESSAGE_BYTES: usize = 768;

/// Return just the new records for an existing subscription.
pub fn after(events: &std::collections::VecDeque<NetworkEvent>, cursor: u64) -> Vec<NetworkEvent> {
    let start = events.partition_point(|event| event.seq <= cursor);
    events.range(start..).cloned().collect()
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectionKey {
    pub peer: String,
    pub id: u64,
    pub opened_ms: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventKind {
    Connection,
    Directory,
    Route,
    Turn,
}

/// Ordered from least to most severe for minimum-level filtering.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Level {
    #[default]
    Debug,
    Info,
    Warn,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct NetworkEvent {
    pub seq: u64,
    pub time_ms: i64,
    pub connection: Option<ConnectionKey>,
    pub kind: EventKind,
    pub level: Level,
    pub message: String,
}
