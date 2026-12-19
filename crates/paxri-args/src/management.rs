use clap::{Args, Subcommand};
use paxri_config::{ForwardProtocol, ListenPorts, TargetPorts};

#[derive(Subcommand)]
pub enum ForwardAction {
    /// Show forwarding rules, their endpoints and current listener state
    List {
        #[arg(long)]
        json: bool,
    },
    /// Add a rule. Omit either endpoint to use the same ports on 127.0.0.1
    #[cfg_attr(target_os = "android", command(hide = true))]
    #[command(group(clap::ArgGroup::new("ports").args(["listen", "target"]).multiple(true).required(true)))]
    Add(Rule),
    /// Edit a rule. Specify both listen and target ports
    #[command(mut_arg("listen", |a| a.required(true)), mut_arg("target", |a| a.required(true)))]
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
    /// Listening ports, optionally prefixed by IP: (default loopback), e.g. 8000-8002,9000
    #[arg(long)]
    pub listen: Option<ListenPorts>,
    /// Listen on the peer and forward to a target on this device
    #[arg(long)]
    pub remote: bool,
    /// Matching ports in order, optionally prefixed by host: (default loopback), e.g. 3000-3002,5000
    #[arg(long)]
    pub target: Option<TargetPorts>,
    /// Listen with tcp, udp or both on each port. New rules default to tcp. Edits keep the current protocol when omitted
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
