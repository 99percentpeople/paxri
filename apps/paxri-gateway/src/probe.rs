use anyhow::{Context, Result};
use paxri_args::ProbeCommand;
use paxri_native as native;

pub(super) async fn run(command: ProbeCommand<native::EndpointTicket>) -> Result<()> {
    let node = match &command {
        ProbeCommand::Listen(node) | ProbeCommand::Connect { node, .. } => node,
    };
    let config = paxri_config::file::read_config(&node.config)?;
    let peer = config
        .resolve_peer(&node.peer)?
        .1
        .endpoint_id
        .parse()
        .context("invalid peer public key")?;
    let key = native::identity::load(&node.key)?;
    let no_relay = node.no_relay || config.native.configured_relays() == Some(&[]);
    let directory = native::directory::Directory::start(&node.config, config.native.directory_urls.as_deref(), !no_relay);
    let bind = native::bind_probe_with_directory(key, &config.native, no_relay, node.relay_only, Some(directory.subscribe()));
    match command {
        ProbeCommand::Listen(_) => {
            let router = native::listen(bind.await?, peer);
            let ticket = native::ticket(router.endpoint(), no_relay).await?;
            if !no_relay && ticket.endpoint_addr().relay_urls().next().is_none() {
                eprintln!("Relay unavailable. This ticket contains direct addresses only.");
            }
            println!("ticket={ticket}");
            tokio::signal::ctrl_c().await?;
            router.shutdown().await?;
        }
        ProbeCommand::Connect { ticket, count, .. } => {
            let ticket = match ticket {
                Some(ticket) => ticket,
                None => native::relay_ticket(peer, &config.native)?,
            };
            let endpoint = bind.await?;
            let result = native::probe(&endpoint, ticket, peer, count, |sample| {
                println!(
                    "seq={} echo_ms={:.2} path={} addr={} path_tx_bytes={} path_rx_bytes={}",
                    sample.sequence,
                    sample.elapsed.as_secs_f64() * 1000.0,
                    sample.path,
                    sample.address,
                    sample.path_tx_bytes,
                    sample.path_rx_bytes
                );
            })
            .await;
            endpoint.close().await;
            result?;
        }
    }
    Ok(())
}
