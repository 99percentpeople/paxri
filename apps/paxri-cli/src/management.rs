use crate::output;
use anyhow::{Context, Result};
use clap::{Args, Subcommand};
use paxri_control::{
    Command, Direction, Forward, ForwardProtocol, PeerForward, forward_target, listen_address, request,
};
use std::{
    io::{self, IsTerminal, Write},
    net::SocketAddr,
    path::Path,
};

#[derive(Subcommand)]
pub enum ForwardAction {
    /// Show forwarding rules, their endpoints and current listener state
    List {
        #[arg(long)]
        json: bool,
    },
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
    id: String,
    /// Optional display name (duplicates allowed; pass empty string to clear on edit)
    #[arg(long)]
    name: Option<String>,
    /// Paired device name, full ID or unique ID prefix
    #[arg(long)]
    peer: Option<String>,
    /// Listening IP and port, or a loopback port
    #[arg(long, value_parser = listen_address)]
    listen: SocketAddr,
    /// Listen on the peer and forward to a target on this device
    #[arg(long)]
    remote: bool,
    /// Destination host:port, or a loopback port
    #[arg(long, value_parser = forward_target)]
    target: String,
    /// Port protocol: tcp or udp. New rules default to tcp; edits keep the current protocol
    #[arg(long, value_name = "tcp|udp")]
    protocol: Option<ForwardProtocol>,
}

impl ForwardAction {
    pub async fn run(mut self, ipc: &Path, owner: Option<String>) -> Result<()> {
        let edit = matches!(self, Self::Edit(_));
        let enabled = matches!(self, Self::Resume { .. });
        if let Self::Add(rule) | Self::Edit(rule) = &mut self
            && let Some(protocol) = rule.protocol
        {
            if !edit && protocol == ForwardProtocol::Tcp {
                rule.protocol = None;
            } else {
                let status = request(ipc, Command::Status).await?;
                if protocol == ForwardProtocol::Udp {
                    anyhow::ensure!(status.udp_forwarding, "Update the local gateway to use UDP forwarding");
                } else {
                    let owner_supports_udp = match owner.as_deref() {
                        Some(owner) => status.peer_capabilities.get(status.resolve_peer(owner)?.0)
                            .is_some_and(|caps| caps.udp_forwarding),
                        None => true,
                    };
                    // Older owners only have TCP rules and reject the optional protocol field.
                    if !status.udp_forwarding || !owner_supports_udp { rule.protocol = None; }
                }
            }
        }
        if let Self::List { json } = self {
            anyhow::ensure!(owner.is_none(), "List shows rules from all online owners");
            let status = request(ipc, Command::ListForwards).await?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "local": status.forwards, "peers": status.peer_forwards
                    }))?
                );
            } else {
                print!("{}", output::forwards(&status));
            }
            return Ok(());
        }
        if let Some(owner) = owner {
            let action = match self {
                Self::Edit(args) => {
                    anyhow::ensure!(
                        args.peer.is_none(),
                        "A peer-owned rule already belongs to this pairing. Omit --peer."
                    );
                    let name = args
                        .name
                        .map(|n| n.trim().to_owned())
                        .filter(|n| !n.is_empty());
                    PeerForward::Edit {
                        protocol: args.protocol,
                        id: args.id,
                        name,
                        target: args.target,
                        listen: args.listen,
                        direction: if args.remote {
                            Direction::Remote
                        } else {
                            Direction::Local
                        },
                    }
                }
                Self::Remove { id } => PeerForward::Remove { id },
                Self::Pause { id } | Self::Resume { id } => {
                    PeerForward::SetEnabled { id, enabled }
                }
                Self::Add(_) => anyhow::bail!("Create a rule with --peer and omit --owner"),
                Self::List { .. } => unreachable!(),
            };
            request(
                ipc,
                Command::ManagePeerForward {
                    owner: owner.clone(),
                    action,
                },
            )
            .await?;
            println!("Updated forwarding rules on {owner}.");
            return Ok(());
        }
        let (id, command) = match self {
            Self::List { .. } => unreachable!(),
            Self::Add(args) | Self::Edit(args) => {
                let name = args
                    .name
                    .map(|n| n.trim().to_owned())
                    .filter(|n| !n.is_empty());
                let rule = Forward {
                    protocol: args.protocol,
                    name,
                    listen: args.listen,
                    peer: args.peer.context("Specify the paired device with --peer")?,
                    target: args.target,
                    direction: if args.remote {
                        Direction::Remote
                    } else {
                        Direction::Local
                    },
                };
                (
                    args.id.clone(),
                    Command::SaveForward {
                        id: args.id,
                        expected_peer: None,
                        edit,
                        rule,
                    },
                )
            }
            Self::Remove { id } => (
                id.clone(),
                Command::RemoveForward {
                    id,
                    expected_peer: None,
                },
            ),
            Self::Resume { id } | Self::Pause { id } => (
                id.clone(),
                Command::SetForward {
                    id,
                    enabled,
                    expected_peer: None,
                },
            ),
        };
        let status = request(ipc, command).await?;
        if let Some(f) = status.forwards.get(&id) {
            println!("{id}: {} ({})", f.route(), f.state());
        } else {
            println!("Removed {id}");
        }
        Ok(())
    }
}

#[derive(Subcommand)]
pub enum PairAction {
    /// Print this device's current pairing code
    Code,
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

impl PairAction {
    pub async fn run(self, ipc: &Path) -> Result<()> {
        let unpair = matches!(self, Self::Remove { .. });
        let qr_svg = match self {
            Self::Qr { svg } => Some(svg),
            _ => None,
        };
        let show_code = qr_svg.is_some() || matches!(self, Self::Code | Self::Refresh);
        let command = match self {
            Self::Code | Self::Qr { .. } | Self::Status => Command::Status,
            Self::Refresh => Command::RefreshPairingCode,
            Self::Join { code } => Command::JoinPairing { code },
            Self::Cancel => Command::CancelPairing,
            Self::Remove { peer } => Command::Unpair {
                peer,
                expected_id: None,
            },
            Self::Accept { device_id } => Command::AnswerPairing {
                device_id,
                request_id: None,
                accept: true,
            },
            Self::Decline { device_id } => Command::AnswerPairing {
                device_id,
                request_id: None,
                accept: false,
            },
        };
        let pairing = request(ipc, command).await?.pairing;
        if unpair {
            println!(
                "{}",
                pairing.message.as_deref().unwrap_or("Device unpaired.")
            );
            return Ok(());
        }
        if show_code {
            let code = pairing.code.context(
                pairing
                    .message
                    .unwrap_or_else(|| "Gateway did not return a pairing code".into()),
            )?;
            if let Some(svg) = qr_svg {
                return print_pairing_qr(&code, svg);
            }
            println!("{code}");
            return Ok(());
        }
        print!("{}", output::pairing(&pairing));
        Ok(())
    }
}

fn print_pairing_qr(code: &str, svg: bool) -> Result<()> {
    let matrix = qrcode::QrCode::new(code)
        .context("Invitation is too large for a QR code. Use paxri pair code.")?;
    let stdout = io::stdout();
    if svg {
        let image = matrix
            .render::<qrcode::render::svg::Color>()
            .min_dimensions(384, 384)
            .build();
        writeln!(stdout.lock(), "{image}")?;
        return Ok(());
    }
    let rows = matrix.render::<qrcode::render::unicode::Dense1x2>().build();
    if !stdout.is_terminal() {
        writeln!(stdout.lock(), "{rows}")?;
        return Ok(());
    }
    let width = matrix.width() + 8; // Four quiet modules on each side.
    let height = rows.lines().count() + 1; // Leave room for the shell prompt.
    if let Some(size) = crate::shell::terminal_size()
        && size.cols != 0
        && size.rows != 0
    {
        anyhow::ensure!(
            usize::from(size.cols) >= width && usize::from(size.rows) >= height,
            "QR code needs {width} columns and {height} rows. Enlarge the terminal or run paxri pair qr --svg > pairing.svg."
        );
    }
    let mut out = anstream::AutoStream::always(stdout.lock());
    for row in rows.lines() {
        writeln!(out, "\x1b[30;107m{row}\x1b[0m")?;
    }
    Ok(())
}
