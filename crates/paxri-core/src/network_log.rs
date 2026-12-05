//! Local network diagnostic records shared by the gateway and both front ends.
use serde::{Deserialize, Serialize};

pub const CAPACITY: usize = 192;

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

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Level {
    Info,
    Warn,
    Debug,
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
