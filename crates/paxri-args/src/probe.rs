use clap::{Args, Subcommand};
use std::path::PathBuf;

#[derive(Args)]
pub struct Node {
    /// Path to this device's private identity file
    #[arg(long)]
    pub key: PathBuf,
    /// Local TOML configuration
    #[arg(long)]
    pub config: PathBuf,
    /// Configured peer name, full ID or unique ID prefix
    #[arg(long)]
    pub peer: String,
    /// Use direct IP connectivity only
    #[arg(long)]
    pub no_relay: bool,
    /// Disable direct paths to measure the actual relay fallback
    #[arg(long, conflicts_with = "no_relay")]
    pub relay_only: bool,
}

#[derive(Subcommand)]
pub enum ProbeCommand<T = String>
where
    T: std::str::FromStr + Clone + Send + Sync + 'static,
    T::Err: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    /// Print a connection ticket and answer probes until Ctrl-C
    Listen(Node),
    /// Send numbered echoes on one connection and sample the selected path
    Connect {
        #[command(flatten)]
        node: Node,
        /// Peer ticket. Omit when both devices have a shared relay in network.relay_urls
        #[arg(long, required_if_eq("no_relay", "true"))]
        ticket: Option<T>,
        #[arg(long, default_value_t = 20, value_parser = clap::value_parser!(u16).range(1..=300))]
        count: u16,
    },
}
