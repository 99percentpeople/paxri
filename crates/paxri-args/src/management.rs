use clap::{Args, Subcommand};
use paxri_config::{ForwardProtocol, forward_target, listen_address};
use std::net::SocketAddr;

#[derive(Subcommand)]
pub enum ForwardAction {
    /// Show forwarding rules, their endpoints and current listener state
    List {
        #[arg(long)]
        json: bool,
    },
    #[cfg_attr(target_os = "android", command(hide = true))]
    Add(Rule),
    Edit(Rule),
    Remove {
        id: String,
    },
    Pause {
        id: String,
    },
    Resume {
        id: String,
    },
}

#[derive(Args)]
pub struct Rule {
    /// Unique rule ID
    pub id: String,
    /// Optional display name (duplicates allowed; pass empty string to clear on edit)
    #[arg(long)]
    pub name: Option<String>,
    /// Paired device name, full ID or unique ID prefix
    #[arg(long)]
    pub peer: Option<String>,
    /// Listening IP and port, or a loopback port
    #[arg(long, value_parser = listen_address)]
    pub listen: SocketAddr,
    /// Listen on the peer and forward to a target on this device
    #[arg(long)]
    pub remote: bool,
    /// Destination host:port, or a loopback port
    #[arg(long, value_parser = forward_target)]
    pub target: String,
    /// Listen with tcp, udp or both on one port. New rules default to tcp. Edits keep the current protocol when omitted
    #[arg(long, value_name = "tcp|udp|both")]
    pub protocol: Option<ForwardProtocol>,
}

#[derive(Args)]
pub struct PairListen {
    /// Approve valid incoming invitations without an interactive confirmation
    #[arg(long)]
    pub auto_accept: bool,
    /// Stop waiting after this many seconds (default: wait until the device limit is reached)
    #[arg(long, value_name = "SECONDS", value_parser = clap::value_parser!(u32).range(1..))]
    pub timeout: Option<u32>,
    /// Exit after approving this many distinct devices
    #[arg(long, default_value_t = 1, value_name = "COUNT", value_parser = clap::value_parser!(u32).range(1..))]
    pub max_devices: u32,
}

#[derive(Subcommand)]
pub enum PairAction {
    /// Print this device's current pairing code
    Code,
    /// Print the invitation and listen for pairing requests in this terminal
    Listen(PairListen),
    /// Display the current invitation as a QR code for a phone to scan
    Qr {
        /// Write an SVG image to stdout (e.g. --svg > pairing.svg)
        #[arg(long)]
        svg: bool,
    },
    /// Replace this device's code and dismiss requests made with the old code
    Refresh,
    /// Request pairing with another device
    Join { code: String },
    /// Show pending requests and the last pairing result
    Status,
    /// Unpair a device by name, full ID or unique ID prefix
    ///
    /// Revoke local access, close connections and remove forwarding rules.
    /// The gateway tries to notify the peer in the background for up to two minutes.
    Remove { peer: String },
    /// Withdraw this device's outgoing request
    Cancel,
    /// Approve the pending request by full device ID or unique ID prefix
    Accept { device_id: String },
    /// Decline the pending request by full device ID or unique ID prefix
    Decline { device_id: String },
}
