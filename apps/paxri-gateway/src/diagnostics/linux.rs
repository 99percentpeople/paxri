use std::{
    os::unix::{fs::MetadataExt, net::UnixDatagram},
    sync::OnceLock,
};
use tracing_core::Level;

pub(super) fn send(level: Level, message: &str) -> bool {
    static SOCKET: OnceLock<Option<UnixDatagram>> = OnceLock::new();
    let socket = SOCKET.get_or_init(|| {
        let socket = UnixDatagram::unbound().ok()?;
        socket.set_nonblocking(true).ok()?;
        Some(socket)
    });
    let severity = match level {
        Level::ERROR => 3,
        Level::WARN => 4,
        Level::INFO => 6,
        _ => 7,
    };
    // The local syslog protocol encodes facility LOG_USER and severity in PRI.
    let datagram = format!(
        "<{}>paxri-gateway[{}]: {message}",
        8 + severity,
        std::process::id()
    );
    socket
        .as_ref()
        .is_some_and(|s| s.send_to(datagram.as_bytes(), "/dev/log").is_ok())
}

pub(super) fn stderr_is_journal() -> bool {
    static MATCHES: OnceLock<bool> = OnceLock::new();
    *MATCHES.get_or_init(|| {
        let Ok(stream) = std::env::var("JOURNAL_STREAM") else {
            return false;
        };
        let Ok(fd) = std::fs::metadata("/proc/self/fd/2") else {
            return false;
        };
        stream == format!("{}:{}", fd.dev(), fd.ino())
    })
}
