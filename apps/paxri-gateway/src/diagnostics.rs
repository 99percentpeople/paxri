//! Send gateway diagnostics to the host, including when a launcher has detached stderr.
use std::{
    io::{self, Write},
    sync::Once,
};
use tracing_core::{Level, Metadata};
use tracing_subscriber::fmt::MakeWriter;

#[cfg(target_os = "linux")]
#[path = "diagnostics/linux.rs"]
mod platform;

#[cfg(target_os = "macos")]
#[path = "diagnostics/macos.rs"]
mod platform;

#[cfg(windows)]
#[path = "diagnostics/windows.rs"]
mod platform;

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
mod platform {
    pub(super) fn send(_: tracing_core::Level, _: &str) -> bool {
        false
    }
}

struct PlatformLog;

struct Output(Level);

impl<'a> MakeWriter<'a> for PlatformLog {
    type Writer = Output;

    fn make_writer(&'a self) -> Output {
        Output(Level::INFO)
    }

    fn make_writer_for(&'a self, meta: &Metadata<'_>) -> Output {
        Output(*meta.level())
    }
}

impl Write for Output {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let text = String::from_utf8_lossy(bytes);
        // The formatter emits one complete event per write. Foreground commands
        // and container runtimes also consume the original stderr stream.
        let delivered = platform::send(self.0, text.trim_end_matches('\n'));
        #[cfg(target_os = "linux")]
        if delivered && platform::stderr_is_journal() {
            return Ok(bytes.len());
        }
        #[cfg(not(target_os = "linux"))]
        let _ = delivered;
        let _ = io::stderr().write_all(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        io::stderr().flush()
    }
}

/// Publish before replying over the private pipe, since the owner may then exit.
pub(super) fn record_failure(error: &anyhow::Error) {
    static REPORTED: Once = Once::new();
    REPORTED.call_once(|| {
        // TOML parser errors can contain excerpts of the private profile on later lines.
        let message = format!("{error:#}");
        let summary = message.lines().next().unwrap_or("Gateway failed");
        let delivered = platform::send(Level::ERROR, summary);
        #[cfg(target_os = "linux")]
        if platform::stderr_is_journal() {
            if !delivered { let _ = writeln!(io::stderr(), "Error: {summary}"); }
            return;
        }
        #[cfg(not(target_os = "linux"))]
        let _ = delivered;
        let _ = writeln!(io::stderr(), "Error: {error:?}");
    });
}

pub(super) fn init() {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| {
        tracing_subscriber::EnvFilter::new(
            "paxri_gateway=info,paxri_core=warn,paxri_native=warn,paxri_native::journal=info,paxri_native::relay=info,paxri_native::gateway::lan_mapping=info,paxri_native::gateway::paths=info,paxri_native::gateway::turn=info,paxri_native::gateway::bulk=info,turn::client=warn",
        )
    });
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(PlatformLog)
        .with_ansi(false)
        .try_init();
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |panic| {
        platform::send(Level::ERROR, &panic.to_string());
        previous(panic);
    }));
}
