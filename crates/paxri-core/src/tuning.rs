//! Fixed gateway settings shared by desktop and Android.
use std::num::NonZeroUsize;
use std::time::Duration;

/// Balance bulk transfer CPU cost with small-request latency under load.
pub const GATEWAY_WORKER_THREADS: usize = 2;
/// A TCP port forward has one copy buffer in each direction.
pub(crate) const TCP_FORWARD_BUFFER_BYTES: usize = 8 * 1024;
/// Maximum UDP datagrams the TURN endpoint accepts in one QUIC transmit.
pub const TURN_MAX_TRANSMIT_SEGMENTS: NonZeroUsize = NonZeroUsize::new(8).unwrap();

/// Delay before retrying a failed forwarding listener.
pub const LISTENER_RETRY_DELAY: Duration = Duration::from_millis(250);

/// Pending events between the native transport and the gateway.
pub mod gateway_queue {
    pub const PAIRING_REQUESTS: usize = 16;
    pub const INCOMING_STREAMS: usize = 64;
    pub const PEER_ADDRESSES: usize = 32;
}

pub mod relay {
    use std::time::Duration;

    pub const INBOUND_DATAGRAMS: usize = 128;
    pub const OUTBOUND_DATAGRAMS: usize = 128;
    pub const MAX_OUTBOUND_SOJOURN: Duration = Duration::from_millis(100);

    pub const PROBE_INTERVAL: Duration = Duration::from_secs(300);
    /// Maximum lifetime of a local or peer-reported relay RTT, in wire milliseconds.
    pub const RTT_VALIDITY_MS: i64 = 600_000;
}
