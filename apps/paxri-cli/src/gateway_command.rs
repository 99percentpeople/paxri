use anyhow::Result;
use paxri_args::GatewayAction as Action;
use paxri_client::gateway;
use std::path::{Path, PathBuf};

pub async fn run(action: Action, ipc: Option<&Path>, config: Option<PathBuf>) -> Result<()> {
    let active = gateway::apply(action, ipc, config.clone()).await?;
    let preferred = ipc
        .map(Path::to_owned)
        .unwrap_or_else(paxri_ipc::default_address);
    if matches!(action, Action::IpcTransport { .. }) {
        let mode = if let Some(status) = &active {
            status.configured_ipc_transport
                .ok_or_else(|| anyhow::anyhow!("Update the gateway to select its IPC transport"))?
        } else {
            let path = gateway::profile_path(config)?;
            paxri_config::file::read_local(&path)?.gateway.ipc_transport
        };
        println!("Resident IPC on next start: {}", mode.as_str());
        return Ok(());
    }
    if !matches!(action, Action::Startup { .. }) {
        if let Some(s) = &active {
            let address = s.ipc_path.as_deref().unwrap_or(&preferred);
            println!(
                "Gateway running ({}) at {}",
                if s.user_managed {
                    "background"
                } else {
                    "externally managed"
                },
                address.display()
            );
            #[cfg(unix)]
            if let Some(transport) = s.ipc_transport {
                println!("Active IPC: {}", transport.as_str());
            }
            if let Some(image) = gateway::running_image(s) {
                println!("{image}");
            }
        } else if matches!(action, Action::Stop) {
            println!("Gateway stopped");
        } else {
            println!("Gateway stopped at {}", preferred.display());
        }
    }
    if matches!(action, Action::Startup { .. } | Action::Status) {
        let path = gateway::profile_path(config.or_else(|| active.and_then(|s| s.config_path)))?;
        let mode = paxri_config::file::startup(&path)?;
        println!("Startup: {}", mode.as_str());
        #[cfg(windows)]
        for line in gateway::startup_report(&path) {
            println!("{line}");
        }
    }
    Ok(())
}
