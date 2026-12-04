use crate::output;
use anyhow::{Context, Result};
use paxri_args::{ForwardAction, PairAction};
use paxri_control::{
    Command, Direction, Forward, ForwardProtocol, PeerForward, request,
};
use std::{
    io::{self, IsTerminal, Write},
};

pub async fn forward(mut args: ForwardAction, ipc: &paxri_control::Endpoint, owner: Option<String>) -> Result<()> {
    let edit = matches!(args, ForwardAction::Edit(_));
    let enabled = matches!(args, ForwardAction::Resume { .. });
    if let ForwardAction::Add(rule) | ForwardAction::Edit(rule) = &mut args
        && let Some(protocol) = rule.protocol
    {
        if !edit && protocol == ForwardProtocol::Tcp {
            rule.protocol = None;
        } else {
            let status = request(ipc, Command::Status).await?;
            if !protocol.is_tcp() {
                status.check_forward_protocol(protocol)?;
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
    if let ForwardAction::List { json } = args {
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
        let action = match args {
            ForwardAction::Edit(args) => {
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
            ForwardAction::Remove { id } => PeerForward::Remove { id },
            ForwardAction::Pause { id } | ForwardAction::Resume { id } => {
                PeerForward::SetEnabled { id, enabled }
            }
            ForwardAction::Add(_) => anyhow::bail!("Create a rule with --peer and omit --owner"),
            ForwardAction::List { .. } => unreachable!(),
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
    let (id, command) = match args {
        ForwardAction::List { .. } => unreachable!(),
        ForwardAction::Add(args) | ForwardAction::Edit(args) => {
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
        ForwardAction::Remove { id } => (
            id.clone(),
            Command::RemoveForward {
                id,
                expected_peer: None,
            },
        ),
        ForwardAction::Resume { id } | ForwardAction::Pause { id } => (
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

pub async fn pair(args: PairAction, ipc: &paxri_control::Endpoint, wait_for_invitation: bool) -> Result<()> {
    let unpair = matches!(args, PairAction::Remove { .. });
    let qr_svg = match args {
        PairAction::Qr { svg } => Some(svg),
        _ => None,
    };
    let show_code = qr_svg.is_some() || matches!(args, PairAction::Code | PairAction::Refresh);
    let command = match args {
        PairAction::Listen(options) => return crate::pair_listen::run(options,
            async |cmd| pairing_request(ipc, cmd, wait_for_invitation).await).await,
        PairAction::Code | PairAction::Qr { .. } | PairAction::Status => Command::Status,
        PairAction::Refresh => Command::RefreshPairingCode,
        PairAction::Join { code } => Command::JoinPairing { code },
        PairAction::Cancel => Command::CancelPairing,
        PairAction::Remove { peer } => Command::Unpair {
            peer,
            expected_id: None,
        },
        PairAction::Accept { device_id } => Command::AnswerPairing {
            device_id,
            request_id: None,
            accept: true,
        },
        PairAction::Decline { device_id } => Command::AnswerPairing {
            device_id,
            request_id: None,
            accept: false,
        },
    };
    let pairing = pairing_request(ipc, command, wait_for_invitation).await?;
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

async fn pairing_request(ipc: &paxri_control::Endpoint, command: Command, wait_for_invitation: bool) -> Result<paxri_control::PairingStatus> {
    if wait_for_invitation && matches!(command, Command::Status | Command::RefreshPairingCode) {
        return paxri_control::pairing_invitation(ipc, matches!(command, Command::RefreshPairingCode)).await;
    }
    Ok(request(ipc, command).await?.pairing)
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
