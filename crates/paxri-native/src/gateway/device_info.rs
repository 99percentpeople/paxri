//! After the admission acknowledgement, each end publishes length-prefixed JSON on the
//! selected connection's admission stream. Old peers finish that stream after the handshake.
use std::time::Duration;

use anyhow::{Result, ensure};
use iroh::EndpointId;
use paxri_config::DeviceInfo;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    sync::watch,
    time::{sleep, timeout},
};

use super::{paths::{Observations, Report}, telemetry::{NetworkWatch, TopologyReport}};
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize)]
struct Message {
    #[serde(flatten)]
    info: DeviceInfo,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    relay_rtts: Option<Report>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    topology: Option<TopologyReport>,
}

const MAX_INFO: usize = 4096;

pub(super) fn record(
    peers: &watch::Sender<super::PeerDeviceInfo>,
    id: EndpointId,
    info: DeviceInfo,
) {
    let key = id.to_string();
    peers.send_if_modified(|peers| {
        if peers.get(&key) == Some(&info) {
            return false;
        }
        peers.insert(key, info);
        true
    });
}

pub(super) async fn publish(
    mut tx: impl AsyncWrite + Unpin,
    mut local: watch::Receiver<DeviceInfo>,
    mut samples: watch::Receiver<Observations>,
    mut sharing: watch::Receiver<bool>,
    mut topology: NetworkWatch,
    mut android_access: Option<(watch::Receiver<std::sync::Arc<paxri_config::Config>>, String)>,
) -> Result<()> {
    loop {
        let mut info = local.borrow_and_update().clone();
        // An Android peer can launch a terminal only after an explicit grant.
        // Refresh the launcher on a live connection when that grant changes.
        let allowed = android_access.as_mut().is_none_or(|(config, id)| {
            config.borrow_and_update().allows_android_shell(id)
        });
        if !allowed {
            info.capabilities.shell = false;
            info.capabilities.exec = false;
            info.capabilities.managed_terminals = false;
            info.capabilities.shell_selection = false;
            info.capabilities.terminal_heartbeat = false;
        }
        let enabled = *sharing.borrow_and_update() && info.capabilities.relay_rtts;
        let topology_report = info.capabilities.bulk_paths.then(|| topology.snapshot().report());
        let message = Message {
            topology: topology_report,
            info,
            relay_rtts: enabled.then(|| {
                samples
                    .borrow_and_update()
                    .report(paxri_core::connection::unix_time_ms())
            }),
        };
        let bytes = serde_json::to_vec(&message)?;
        ensure!(bytes.len() <= MAX_INFO, "Device information too large");
        tx.write_u16(bytes.len() as u16).await?;
        tx.write_all(&bytes).await?;
        tx.flush().await?;
        tokio::select! {
            res = local.changed() => res?,
            res = async {
                let Some((config, id)) = &mut android_access else {
                    return std::future::pending().await;
                };
                config.wait_for(|cfg| cfg.allows_android_shell(id) != allowed).await.map(|_| ())
            } => res?,
            res = sharing.changed() => res?,
            res = samples.changed(), if enabled => res?,
            res = topology.report_changed(topology_report.unwrap_or_default()), if topology_report.is_some() => res?,
        }
    }
}

pub(super) async fn receive(
    mut rx: impl AsyncRead + Unpin,
    mut update: impl FnMut(DeviceInfo, Option<Report>, Option<TopologyReport>),
) -> Result<()> {
    loop {
        let len = rx.read_u16().await? as usize;
        ensure!(
            (1..=MAX_INFO).contains(&len),
            "Invalid device information size"
        );
        let mut buf = vec![0; len];
        timeout(crate::CONNECT_TIMEOUT, rx.read_exact(&mut buf)).await??;
        let Message {
            mut info,
            relay_rtts,
            topology,
        } = serde_json::from_slice(&buf)?;
        info.device_name = info
            .device_name
            .filter(|n| !n.trim().is_empty() && n.len() <= 256 && !n.chars().any(char::is_control));
        update(info, relay_rtts, topology);
        sleep(Duration::from_millis(250)).await;
    }
}
