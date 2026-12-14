use paxri_control::Endpoint;

use anyhow::{Context, Result};
use clap::Parser;
use paxri_args::{Command, ConfigCommand, GatewayOptions, NetworkAction};
use paxri_client::gateway;

mod copy;
mod gateway_command;
mod management;
mod oneshot;
mod output;
mod pair_listen;
mod shell;
mod status;
mod stdio;

#[derive(Parser)]
#[command(
    name = "paxri",
    version,
    about = "Open terminals, copy files, and forward ports between paired devices"
)]
struct Cli {
    #[command(flatten)]
    gateway: GatewayOptions,
    #[command(subcommand)]
    command: Command,
}

fn main() -> anyhow::Result<()> {
    #[cfg(target_os = "android")]
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("--termux-pty")) {
        let port = std::env::args().nth(2).context("Missing Termux port")?.parse()?;
        return paxri_control::terminal::termux::run(port);
    }
    let cli = Cli::parse();
    run(cli.command, cli.gateway)
}

/// Run a command in the calling terminal, forwarding a remote program's exit status.
fn run(args: Command, options: GatewayOptions) -> Result<()> {
    if cfg!(target_os = "android") {
        anyhow::ensure!(!options.oneshot && options.ipc.is_none(),
            "Android uses the app's embedded gateway");
        anyhow::ensure!(!matches!(args, Command::Gateway { .. } | Command::Probe { .. }
            | Command::Pair { .. } | Command::Permissions { .. } | Command::Identity { .. }),
            "Manage this device in the Paxri app");
        if let Command::Shell { options, .. } = &args {
            anyhow::ensure!(!options.agent && !options.x11, "Android does not support terminal forwarding");
        }
        if let Command::Forward { action, owner } = &args {
            anyhow::ensure!(!matches!(action, paxri_args::ForwardAction::Add(_)),
                "Create forwarding rules in the Paxri app");
            anyhow::ensure!(owner.is_some() || matches!(action, paxri_args::ForwardAction::List { .. }),
                "Use --owner DEVICE to manage an existing rule");
        }
        anyhow::ensure!(paxri_ipc::ipc_from_env().is_some(), "Run paxri inside a Paxri terminal");
    }
    if !options.oneshot && matches!(args, Command::Probe { .. }) {
        return paxri_client::run_sibling("paxri-gateway");
    }
    let uses_stdio = matches!(
        args,
        Command::Shell { .. } | Command::Exec { .. } | Command::Connect { .. }
            | Command::Pair { action: paxri_args::PairAction::Listen(_) }
    );
    let runtime = tokio::runtime::Runtime::new()?;
    let result = runtime.block_on(dispatch(args, options));
    if uses_stdio {
        // A canceled Tokio stdin read may still be blocking on the terminal.
        runtime.shutdown_background();
    }
    let code = result?;
    if code != 0 {
        std::process::exit(code as i32);
    }
    Ok(())
}

async fn dispatch(command: Command, options: GatewayOptions) -> Result<u32> {
    let selected = options.ipc;
    if options.oneshot {
        return oneshot::run(options.profile, command).await;
    }
    if let Command::Gateway { action, config } = command {
        gateway_command::run(action, selected.as_deref(), config).await?;
        return Ok(0);
    }
    #[cfg(windows)]
    if let Command::BootGateway { client, node_file } = command {
        return gateway::boot_gateway(&client, &node_file, selected.as_deref());
    }
    let discover = selected.is_none()
        && paxri_ipc::ipc_from_env().is_none()
        && !matches!(
            command,
            Command::Config { .. } | Command::Identity { .. } | Command::Probe { .. }
        );
    let temporary = discover && gateway::profile_path(None).ok()
        .and_then(|profile| paxri_config::file::startup(&profile).ok())
        == Some(paxri_config::startup::Startup::Temporary);
    if !temporary && let Command::Status { peer: Some(peer), check, json } = command {
        status::show_peer(selected.as_deref(), &peer, check, json).await?;
        return Ok(0);
    }
    let auto_start = temporary || discover
        && matches!(
            command,
            Command::Cp(..)
                | Command::Shell { .. }
                | Command::Exec { .. }
                | Command::Connect { .. }
                | Command::Pair { .. }
                | Command::Permissions { .. }
                | Command::Ticket
                | Command::Forward { .. }
        );
    let active = if auto_start {
        match gateway::open_for_command(None, None).await? {
            Some(status) => Some(status),
            None => return oneshot::run(None, command).await,
        }
    } else if discover {
        let found = gateway::discover(None, None).await?;
        if found.is_none() && gateway::is_manual_startup(None) {
            anyhow::bail!(
                "Gateway is not running (startup is set to manual). Run `paxri gateway start` first."
            );
        }
        found
    } else {
        None
    };
    let ipc = selected
        .or_else(|| active.as_ref()?.ipc_path.clone())
        .unwrap_or_else(paxri_ipc::default_address);
    run_connected(command, paxri_ipc::shared_endpoint(ipc), active).await
}

async fn run_connected(command: Command, ipc: Endpoint, active: Option<paxri_control::Status>) -> Result<u32> {
    match command {
        #[cfg(windows)]
        Command::BootGateway { .. } => unreachable!(),
        Command::Gateway { .. } => unreachable!(),
        Command::Cp(args) => return copy::run(args, &ipc).await,
        Command::Shell { peer, options } => {
            let selection = options.list_shells || options.shell.is_some();
            let result = shell::run(&ipc, peer, None, options).await;
            // Older local gateways reject the new IPC variants before dispatch.
            if selection && let Err(error) = &result {
                let message = error.to_string();
                if ["ListShells", "CreateShell", "ForwardedShell"].iter()
                    .any(|name| message.starts_with(&format!("unknown variant `{name}`")))
                {
                    anyhow::bail!("Update the local gateway to list or select shells");
                }
            }
            return result;
        }
        Command::Exec { peer, script, argv, pipe } => {
            let command = invocation(script, argv)?;
            if pipe {
                return shell::pipe(&ipc, peer, command).await;
            }
            return shell::run(&ipc, Some(peer), Some(command), Default::default()).await;
        }
        Command::Connect { peer, target } => {
            connect_stdio(&ipc, peer, target, false).await?;
        }
        Command::Status { peer: Some(peer), check, json } => {
            let snapshot = paxri_control::peer_status(&ipc, &peer, check).await?;
            status::print_peer(snapshot, json)?;
        }
        Command::Status { json, .. } => {
            let status = match active {
                Some(status) => status,
                None => {
                    paxri_control::request(&ipc, paxri_control::Command::Status).await?
                }
            };
            if json {
                println!("{}", serde_json::to_string_pretty(&status)?);
            } else {
                print!("{}", output::status(&status));
            }
        }
        Command::Permissions { peer, commands, port_forwarding, inherit } => {
            use paxri_config::permissions::{Change, Setting};
            let mut status = match active {
                Some(status) => status,
                None => paxri_control::request(&ipc, paxri_control::Command::Status).await?,
            };
            let device = peer.as_deref().map(|p| status.resolve_peer(p).map(|(_, id)| id.to_ascii_lowercase())).transpose()?;
            anyhow::ensure!(status.permissions.is_some(), "Update the gateway to manage permissions");
            let setting = commands.map(|v| Setting::Commands(v == "allow"))
                .or_else(|| port_forwarding.map(|v| Setting::PortForwarding(v == "allow")))
                .or_else(|| inherit.then_some(Setting::Inherit(true)));
            if let Some(setting) = setting {
                let change = Change { device: device.clone(), setting };
                status = paxri_control::request(&ipc, paxri_control::Command::SetPermission { change }).await?;
            }
            let policy = status.permissions.context("Missing permissions in the gateway reply")?;
            let custom = device.as_ref().and_then(|id| policy.devices.get(id));
            let selected = custom.unwrap_or(&policy.global);
            let mode = if device.is_none() { "Global" } else if custom.is_some() { "Custom" } else { "Inherited" };
            let show = |allowed| if allowed { "allow" } else { "deny" };
            println!("{mode}\nCommands: {}\nPort forwarding: {}", show(selected.commands), show(selected.port_forwarding));
        }
        Command::Network { action: NetworkAction::Refresh } => {
            let status = paxri_control::request(&ipc, paxri_control::Command::Status).await?;
            anyhow::ensure!(status.relays.and_then(|r| r.directory).is_some(), "Update the gateway to refresh node directories.");
            paxri_control::request(&ipc, paxri_control::Command::RefreshNodeDirectories).await?;
            println!("Node directory refresh requested.");
        }
        Command::Pair { action } => management::pair(action, &ipc, false).await?,
        Command::Ticket => println!(
            "{}",
            paxri_control::request(&ipc, paxri_control::Command::Status)
                .await?
                .ticket
        ),
        Command::Forward { action, owner } => management::forward(action, &ipc, owner).await?,
        Command::Config { command: ConfigCommand::Init { file } } => {
            paxri_config::file::prepare_dir(&file)?;
            paxri_config::file::init(&file)?;
        }
        Command::Config {
            command: ConfigCommand::Check { file },
        } => {
            let config = paxri_config::file::read_config(&file)?;
            println!(
                "{}: OK ({} peers, {} forwards)",
                file.display(),
                config.peers.len(),
                config.forwards.len()
            );
        }
        Command::Identity { key } => println!("{}", paxri_identity::init(&key)?.public()),
        Command::Probe { .. } => unreachable!(),
    }
    Ok(0)
}

fn invocation(script: Option<String>, argv: Vec<String>) -> Result<paxri_control::terminal::exec::Invocation> {
    use paxri_control::terminal::exec::Invocation;
    Ok(match script {
        Some(script) => Invocation::Shell { script },
        None => {
            let mut args = argv.into_iter();
            Invocation::Program { program: args.next().context("missing remote program")?, args: args.collect() }
        }
    })
}

async fn connect_stdio(ipc: &Endpoint, peer: String, target: String, delivery_ack: bool) -> Result<()> {
    paxri_control::connect_tcp(ipc, peer, target, delivery_ack, stdio::input()?, stdio::output()?).await
}
