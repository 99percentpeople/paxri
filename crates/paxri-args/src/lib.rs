//! Command-line definitions shared by the desktop executables and Android CLI.
use clap::{Args, Subcommand};
use paxri_config::startup::Startup;
use std::path::PathBuf;

mod management;
mod probe;
pub use management::{ForwardAction, PairAction, PairListen, Rule};
pub use probe::{Node, ProbeCommand};

#[derive(Subcommand)]
pub enum NetworkAction {
    /// Refresh all selected directories now
    Refresh,
}

#[derive(Args)]
pub struct GatewayOptions {
    /// Run this gateway operation through a private gateway child and exit
    #[arg(long, global = true, conflicts_with = "ipc")]
    #[cfg_attr(target_os = "android", arg(hide = true))]
    pub oneshot: bool,
    /// Select the temporary gateway's config.toml (device.key is beside it)
    #[arg(long, global = true, requires = "oneshot", value_name = "FILE")]
    #[cfg_attr(target_os = "android", arg(hide = true))]
    pub profile: Option<PathBuf>,
    /// Gateway socket or FIFO directory on Unix, or local pipe name on Windows
    #[arg(long, global = true)]
    #[cfg_attr(target_os = "android", arg(hide = true))]
    pub ipc: Option<PathBuf>,
}

#[derive(Subcommand)]
pub enum Command {
    #[cfg(windows)]
    #[command(hide = true)]
    BootGateway {
        #[arg(long)]
        client: PathBuf,
        #[arg(long)]
        node_file: PathBuf,
    },
    /// Manage the local background gateway and its startup policy
    #[cfg_attr(target_os = "android", command(hide = true))]
    Gateway {
        /// Node TOML (defaults to the current user's node)
        #[arg(
            id = "gateway_config",
            long = "config",
            global = true,
            value_name = "FILE"
        )]
        config: Option<PathBuf>,
        #[command(subcommand)]
        action: GatewayAction,
    },
    /// Show the running gateway, peers and bound ports
    #[command(after_help = "Device status shows cumulative bytes sent, bytes received, and the current round-trip time.")]
    Status {
        /// Paired device name, full ID or unique ID prefix (at least 4 hex digits)
        peer: Option<String>,
        /// Contact the named device before reporting its connection
        #[arg(long, requires = "peer")]
        check: bool,
        /// Print the full status as JSON, including complete device IDs
        #[arg(long)]
        json: bool,
    },
    /// Show or change inbound access. A device inherits global permissions until customized.
    #[cfg_attr(target_os = "android", command(hide = true))]
    Permissions {
        /// Paired device alias or ID. Omit for global settings.
        #[arg(long)]
        peer: Option<String>,
        #[arg(long, value_parser = ["allow", "deny"], conflicts_with_all = ["port_forwarding", "inherit"])]
        commands: Option<String>,
        #[arg(long, value_parser = ["allow", "deny"], conflicts_with = "inherit")]
        port_forwarding: Option<String>,
        /// Remove the device's custom permissions
        #[arg(long, requires = "peer")]
        inherit: bool,
    },
    /// Manage network node directories
    Network {
        #[command(subcommand)]
        action: NetworkAction,
    },
    /// Pair devices by code and approval for terminal, file and TCP/UDP access
    #[cfg_attr(target_os = "android", command(hide = true))]
    Pair {
        #[command(subcommand)]
        action: PairAction,
    },
    /// Export the running gateway connection ticket
    Ticket,
    /// Copy files between this computer and a paired device
    Cp(CopyArgs),
    /// Open a TCP address on a paired device using stdin/stdout
    Connect {
        /// Paired device name, full ID or unique ID prefix
        peer: String,
        #[arg(value_parser = paxri_config::tcp_target)]
        target: String,
    },
    /// Open an interactive shell on this computer or a paired device
    Shell {
        /// Paired device name, full ID or unique ID prefix. Omit for this computer.
        peer: Option<String>,
        #[command(flatten)]
        options: ShellOptions,
    },
    /// Run a command on a paired device and return its exit status
    #[command(
        after_help = "Examples\n  paxri exec home top\n  paxri exec home -- vim notes.txt\n  paxri exec home -c 'uname -a'\n  paxri exec --pipe home -- cat image.png > copy.png"
    )]
    Exec {
        /// Use byte-preserving stdin, stdout and stderr pipes without a terminal
        #[arg(long)]
        pipe: bool,
        /// Paired device name, full ID or unique ID prefix
        peer: String,
        /// Run one script in the remote device's default shell
        #[arg(
            short = 'c',
            long = "command",
            value_name = "SCRIPT",
            conflicts_with = "argv"
        )]
        script: Option<String>,
        /// Remote executable followed by its literal arguments
        #[arg(trailing_var_arg = true, num_args = 1.., required_unless_present = "script", value_names = ["PROGRAM", "ARG"])]
        argv: Vec<String>,
    },
    /// Manage local and remote TCP and UDP listeners
    #[cfg_attr(target_os = "android", command(
        about = "List or manage rules stored on paired devices",
        after_help = "Use --owner DEVICE for edits. Create new rules in the Paxri app."
    ))]
    #[cfg_attr(not(target_os = "android"), command(
        after_help = "Examples\n  paxri forward add web --peer home --listen 8080 --target 3000\n  paxri forward add media --peer home --target 9000-9002\n  paxri forward add apps --peer home --listen 8000-8002,9000 --target 3000-3002,5000\n  paxri forward add dns --protocol both --peer home --listen 1053 --target 53\n  paxri forward add preview --remote --peer home --listen 9000 --target 5000"
    ))]
    Forward {
        /// Manage an existing rule stored on this paired device
        #[arg(long, global = true)]
        owner: Option<String>,
        #[command(subcommand)]
        action: ForwardAction,
    },
    /// Inspect a local configuration file
    Config {
        #[command(subcommand)]
        command: ConfigCommand,
    },
    /// Print the device public key, creating the private key if needed
    #[cfg_attr(target_os = "android", command(hide = true))]
    Identity { key: PathBuf },
    /// Test an authenticated native connection
    #[cfg_attr(target_os = "android", command(hide = true))]
    Probe {
        #[command(subcommand)]
        command: ProbeCommand,
    },
}

#[derive(Subcommand)]
pub enum ConfigCommand {
    /// Initialize a profile, migrating the former default filename when present
    Init { file: PathBuf },
    /// Validate a TOML file
    Check { file: PathBuf },
}

#[derive(Clone, Copy, Debug, Subcommand)]
pub enum GatewayAction {
    /// Start the gateway in the background
    Start,
    /// Stop the background gateway
    Stop,
    /// Restart using the same node identity and configuration
    Restart,
    /// Show whether the selected gateway is running
    Status,
    /// Read or select the IPC transport for the next resident start (socket or fifo)
    IpcTransport { mode: Option<paxri_config::startup::IpcTransport> },
    /// Read or change startup (manual, gui, temporary, login, system)
    Startup { mode: Option<Startup> },
}

#[derive(Args)]
#[command(
    after_help = "Examples\n  paxri cp build.zip home:Downloads/\n  paxri cp -rp home:projects/demo ./backups/\n  paxri cp -nv one.txt two.txt home:Documents/"
)]
pub struct CopyArgs {
    /// Copy directories, including hidden files and empty directories
    #[arg(short = 'r', long)]
    pub recursive: bool,
    /// Preserve timestamps and Unix permission bits where supported
    #[arg(short = 'p', long)]
    pub preserve: bool,
    /// Skip existing files
    #[arg(short = 'n', long)]
    pub no_clobber: bool,
    /// Suppress progress and file listings
    #[arg(short = 'q', long, conflicts_with = "verbose")]
    pub quiet: bool,
    /// List each copied or skipped file on stderr
    #[arg(short = 'v', long)]
    pub verbose: bool,
    /// Local paths or PEER:PATH, where PEER is a device name, full ID or unique ID prefix
    #[arg(required = true, num_args = 1.., value_name = "SOURCE")]
    pub sources: Vec<String>,
    /// File name or directory on the receiving device
    #[arg(value_name = "DESTINATION")]
    pub destination: String,
}

#[derive(clap::Args, Debug, Default)]
pub struct ShellOptions {
    /// Start this session with a host shell, saved profile or absolute executable path
    #[arg(long, value_name = "NAME_OR_PATH", conflicts_with_all = ["list", "attach", "list_shells"])]
    pub shell: Option<String>,
    /// List available shells and saved profiles on the selected host
    #[arg(long, conflicts_with_all = ["list", "attach", "x11", "agent"])]
    pub list_shells: bool,
    /// List local shells or this device's shells on the selected peer
    #[arg(long, conflicts_with_all = ["attach", "x11", "agent"])]
    pub list: bool,
    /// Resume a shell by its session number or full ID
    #[arg(long, value_name = "SESSION")]
    pub attach: Option<String>,
    /// Forward this desktop's X11 display with untrusted authorization
    #[arg(short = 'X', long)]
    #[cfg_attr(target_os = "android", arg(hide = true))]
    pub x11: bool,
    /// Forward this user's SSH agent for listing keys and signing
    #[arg(short = 'A', long)]
    #[cfg_attr(target_os = "android", arg(hide = true))]
    pub agent: bool,
}
