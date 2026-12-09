//! One gateway-wide topology observation source. Policies subscribe to snapshots;
//! the collector does not select paths or send network probes.
use crate::gateway::{
    direct::DirectUdp,
    egress::{Network, NetworkTransport, PhysicalInterface, Routes},
};
use iroh::{Endpoint, Watcher};
use std::{sync::Arc, time::Duration};
use tokio::{
    sync::watch,
    time::{Instant, MissedTickBehavior, interval_at},
};

pub(crate) type OsInterface = netdev::interface::interface::Interface;

/// A topology notification can wake discovery without invalidating a live system-route carrier.
#[derive(Clone, Copy, Debug, Default)]
struct NetworkChange {
    observed: bool,
    major: bool,
    system_route: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(in crate::gateway) struct TopologyReport {
    /// Incremented only when a new or replacement physical binding is observed.
    pub(in crate::gateway) binding_epoch: u64,
    pub(in crate::gateway) secondary_possible: bool,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct NetworkSnapshot {
    pub(crate) physical: Arc<[Arc<PhysicalInterface>]>,
    pub(crate) os_interfaces: Arc<[OsInterface]>,
    pub(crate) default_route: Option<String>,
    network_epoch: u64,
    major_epoch: u64,
    binding_epoch: u64,
}

impl NetworkSnapshot {
    pub(in crate::gateway) fn report(&self) -> TopologyReport {
        TopologyReport {
            binding_epoch: self.binding_epoch,
            secondary_possible: self.physical.len() >= 2 || self.can_request_cellular(),
        }
    }

    pub(crate) fn can_request_cellular(&self) -> bool {
        cfg!(target_os = "android")
            && !self.physical.is_empty()
            && (self.physical.len() >= 2
                || self.physical[0].network.transport != NetworkTransport::Cellular)
    }

    pub(crate) fn network_epoch(&self) -> u64 {
        self.network_epoch
    }
}

/// Independent subscribers coalesce changes and always see the latest complete snapshot.
#[derive(Clone, Debug, Default)]
pub(crate) struct NetworkTelemetry {
    tx: watch::Sender<Arc<NetworkSnapshot>>,
}

pub(crate) struct NetworkWatch {
    rx: watch::Receiver<Arc<NetworkSnapshot>>,
    network_epoch: u64,
    major_epoch: u64,
}

impl NetworkWatch {
    pub(crate) fn snapshot(&self) -> Arc<NetworkSnapshot> {
        self.rx.borrow().clone()
    }

    pub(crate) async fn changed(
        &mut self,
    ) -> Result<Arc<NetworkSnapshot>, watch::error::RecvError> {
        self.rx.changed().await?;
        Ok(self.rx.borrow_and_update().clone())
    }

    pub(crate) async fn network_changed(&mut self) -> Result<(), watch::error::RecvError> {
        let old = self.network_epoch;
        let next = self.rx.wait_for(|s| s.network_epoch != old).await?;
        self.network_epoch = next.network_epoch;
        Ok(())
    }

    pub(crate) async fn major_changed(&mut self) -> Result<(), watch::error::RecvError> {
        let old = self.major_epoch;
        let next = self.rx.wait_for(|s| s.major_epoch != old).await?;
        self.major_epoch = next.major_epoch;
        Ok(())
    }

    pub(in crate::gateway) async fn report_changed(
        &mut self,
        previous: TopologyReport,
    ) -> Result<(), watch::error::RecvError> {
        self.rx.wait_for(|s| s.report() != previous).await?;
        Ok(())
    }

    #[cfg(target_os = "android")]
    pub(crate) async fn wait_for_secondary(&mut self) -> Result<(), watch::error::RecvError> {
        self.rx.wait_for(|s| s.physical.len() >= 2).await?;
        Ok(())
    }
}

impl NetworkTelemetry {
    pub(crate) fn subscribe(&self) -> NetworkWatch {
        let rx = self.tx.subscribe();
        let (network_epoch, major_epoch) = {
            let current = rx.borrow();
            (current.network_epoch, current.major_epoch)
        };
        NetworkWatch {
            rx,
            network_epoch,
            major_epoch,
        }
    }

    pub(crate) fn snapshot(&self) -> Arc<NetworkSnapshot> {
        self.tx.borrow().clone()
    }

    fn publish(
        &self,
        physical: Vec<Arc<PhysicalInterface>>,
        os_interfaces: Arc<[OsInterface]>,
        default_route: Option<String>,
        network_event: bool,
        major: bool,
    ) {
        let previous = self.snapshot();
        let changed = !physical
            .iter()
            .map(|i| &i.network)
            .eq(previous.physical.iter().map(|i| &i.network));
        let new_binding = physical
            .iter()
            .any(|i| !previous.physical.iter().any(|old| i.shares_binding(old)));
        let network_event = network_event || changed;
        let major = major || changed;
        self.tx.send_replace(Arc::new(NetworkSnapshot {
            physical: physical.into(),
            os_interfaces,
            default_route,
            network_epoch: previous
                .network_epoch
                .wrapping_add(u64::from(network_event)),
            major_epoch: previous.major_epoch.wrapping_add(u64::from(major)),
            binding_epoch: previous.binding_epoch.wrapping_add(u64::from(new_binding)),
        }));
    }

    #[cfg(test)]
    pub(in crate::gateway) fn publish_test(&self, physical: Vec<Arc<PhysicalInterface>>) {
        let previous = self.snapshot();
        self.publish(
            physical,
            previous.os_interfaces.clone(),
            previous.default_route.clone(),
            false,
            false,
        );
    }

    /// Apply one collected snapshot before notifying consumers. Physical bindings own
    /// their cancellation; only a changed default route invalidates unbound carriers.
    fn apply(
        &self,
        routes: &Routes,
        direct: Option<&DirectUdp>,
        (os, networks): (Vec<OsInterface>, Vec<Network>),
        default_route: Option<String>,
        mut change: NetworkChange,
    ) {
        let previous = self.snapshot();
        routes.replace_bindings(networks);
        let physical = routes.candidates();
        let old_default = previous.physical.iter().find(|i| i.network.default);
        let new_default = physical.iter().find(|i| i.network.default);
        let default_binding_changed = match (old_default, new_default) {
            (Some(old), Some(new)) => !old.shares_binding(new),
            (None, None) => false,
            _ => true,
        };
        change.system_route |= previous.default_route != default_route || default_binding_changed;
        if change.system_route {
            routes.invalidate_system_route();
            change.observed = true;
            change.major = true;
        }
        if let Some(direct) = direct {
            direct.refresh();
        }
        self.publish(physical, os.into(), default_route, change.observed, change.major);
    }

    async fn refresh(
        &self,
        routes: &Routes,
        direct: Option<&DirectUdp>,
        default_route: Option<String>,
        change: NetworkChange,
        mapping: bool,
    ) {
        if !routes.enabled() {
            // Presence and ordinary node probes still need system-change
            // notifications, but no physical enumeration or binding is needed.
            self.publish(
                Vec::new(),
                Arc::default(),
                default_route,
                change.observed,
                change.major,
            );
            return;
        }
        let scan_os = !cfg!(target_os = "android") || mapping;
        let collected = tokio::task::spawn_blocking(move || {
            let os = if scan_os {
                netdev::get_interfaces()
            } else {
                Vec::new()
            };
            let networks = crate::gateway::egress::physical_networks(&os);
            (os, networks)
        })
        .await;
        if let Ok(collected) = collected {
            self.apply(routes, direct, collected, default_route, change);
        }
    }

    /// Initial enumeration before the endpoint binds its custom UDP transport.
    pub(in crate::gateway) async fn initialize(&self, routes: &Routes) {
        if routes.enabled() {
            self.refresh(routes, None, None, NetworkChange::default(), false).await;
        }
    }

    /// Start the only OS/Android topology listener for this endpoint.
    /// The existing LAN discovery retry cadence is retained here when mapping is enabled.
    pub(crate) async fn start(
        &self,
        endpoint: Endpoint,
        routes: Routes,
        direct: Option<DirectUdp>,
        mapping: bool,
    ) {
        let mut os = endpoint.watch_network_interfaces();
        let mut previous = os.get();
        #[cfg(target_os = "android")]
        let mut android = crate::gateway::egress::android::changes();
        #[cfg(target_os = "android")]
        let mut system_epoch = android.borrow_and_update().system_epoch;
        self.refresh(
            &routes,
            direct.as_ref(),
            previous.default_route_interface.clone(),
            NetworkChange::default(),
            mapping,
        )
        .await;
        let telemetry = self.clone();
        tokio::spawn(async move {
            let mut periodic = interval_at(
                Instant::now() + Duration::from_secs(30),
                Duration::from_secs(30),
            );
            periodic.set_missed_tick_behavior(MissedTickBehavior::Skip);
            loop {
                let mut change = tokio::select! {
                    _ = endpoint.closed() => return,
                    event = os.updated() => {
                        if event.is_err() { return; }
                        NetworkChange { observed: true, ..Default::default() }
                    }
                    result = async {
                        #[cfg(target_os = "android")]
                        { android.changed().await.is_ok() }
                        #[cfg(not(target_os = "android"))]
                        { std::future::pending::<bool>().await }
                    } => {
                        if !result { return; }
                        NetworkChange { observed: true, ..Default::default() }
                    }
                    _ = periodic.tick(), if mapping => NetworkChange::default(),
                };
                // Read the latest state once, coalescing OS and Android callbacks.
                let latest = os.get();
                let resumed = latest.last_unsuspend != previous.last_unsuspend;
                change.observed |= latest != previous;
                change.major = latest.is_major_change(&previous) || resumed;
                change.system_route = resumed
                    || latest.default_route_interface != previous.default_route_interface;
                if let Some(name) = &latest.default_route_interface {
                    let old = previous.interfaces.get(name);
                    let new = latest.interfaces.get(name);
                    change.system_route |= old != new;
                    if let (Some(old), Some(new)) = (old, new) {
                        change.system_route |= !old.addrs().eq(new.addrs());
                    }
                }
                previous = latest;
                #[cfg(target_os = "android")]
                {
                    change.observed |= android.has_changed().unwrap_or(false);
                    let latest = android.borrow_and_update();
                    // Android also reports VPN/proxy changes with unchanged physical links.
                    change.system_route |= latest.system_epoch != system_epoch;
                    system_epoch = latest.system_epoch;
                }
                change.major |= change.system_route;
                tokio::select! {
                    _ = endpoint.closed() => return,
                    _ = telemetry.refresh(&routes, direct.as_ref(), previous.default_route_interface.clone(), change, mapping) => {}
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::IpAddr;

    fn network(id: u64, address: &str, default: bool) -> Network {
        Network {
            id,
            addresses: vec![address.parse::<IpAddr>().unwrap()],
            dns: Vec::new(),
            transport: NetworkTransport::Ethernet,
            default,
        }
    }

    #[tokio::test]
    async fn observers_share_latest_complete_snapshot_without_missed_epochs() {
        let a = network(1, "192.0.2.1", true);
        let b = network(2, "198.51.100.2", false);
        let routes = Routes::with_networks(vec![a.clone()]);
        let mut major = routes.topology().subscribe();
        let mut all = routes.topology().subscribe();
        let first = major.snapshot();
        routes.replace(vec![a.clone(), b.clone()]);
        let mut moved = a.clone();
        moved.default = false;
        let mut other = b.clone();
        other.default = true;
        routes.replace(vec![moved.clone(), other.clone()]);
        tokio::time::timeout(Duration::from_millis(100), major.major_changed())
            .await
            .unwrap()
            .unwrap();
        let latest = tokio::time::timeout(Duration::from_millis(100), all.changed())
            .await
            .unwrap()
            .unwrap();
        assert!(Arc::ptr_eq(&latest, &major.snapshot()));
        assert_eq!(latest.physical.len(), 2);
        assert_eq!(
            latest.report().binding_epoch,
            first.report().binding_epoch + 1
        );
        assert!(latest.physical[0].shares_binding(&first.physical[0]));
        // A removal is visible but does not imply a new usable physical binding.
        routes.replace(vec![other]);
        major.major_changed().await.unwrap();
        assert_eq!(
            major.snapshot().report().binding_epoch,
            latest.report().binding_epoch
        );
        // Changing the address of a reused interface ID is a replacement binding.
        routes.replace(vec![network(2, "198.51.100.3", true)]);
        major.major_changed().await.unwrap();
        assert_eq!(
            major.snapshot().report().binding_epoch,
            latest.report().binding_epoch + 1
        );
    }

    fn apply_networks(routes: &Routes, networks: Vec<Network>, system_route: bool) {
        routes.topology().apply(
            routes,
            None,
            (Vec::new(), networks),
            None,
            NetworkChange { observed: true, major: true, system_route },
        );
    }

    #[tokio::test]
    async fn secondary_churn_preserves_system_carriers_and_switch_hysteresis() {
        use futures_util::FutureExt;

        let wifi = network(1, "192.0.2.1", true);
        let mut secondary = network(2, "198.51.100.2", false);
        let routes = Routes::with_networks(vec![wifi.clone()]);
        let url = "turn:turn.test:3478".parse().unwrap();
        routes.measure(&url, |mut watch| {
            std::future::ready(Some(Duration::from_millis(
                if watch.current().is_none() { 80 } else { 100 },
            )))
        }).await;
        let mut system = routes.selected(&url);
        let mut pinned_wifi = routes.watch_interface(1).unwrap();
        assert!(system.current().is_none());
        assert!(pinned_wifi.current().is_some());

        // An Android cellular callback is a major discovery event, not a default-route change.
        apply_networks(&routes, vec![wifi.clone(), secondary.clone()], false);
        assert!(system.changed().now_or_never().is_none());
        assert!(pinned_wifi.changed().now_or_never().is_none());
        assert!(routes.rtts(&url).is_some());

        // Adding an interface retains the steady-state 20 ms switch margin.
        let measured = routes.measure(&url, |watch| {
            let ms = match routes.physical_for_watch(watch) {
                None => 80,
                Some(interface) if interface.network.id == 2 => 65,
                Some(_) => 100,
            };
            std::future::ready(Some(Duration::from_millis(ms)))
        }).await;
        assert_eq!(measured, Some(Duration::from_millis(80)));
        assert!(system.current().is_none());
        assert!(system.changed().now_or_never().is_none());

        // Replacing or removing the secondary cancels only its own pinned carrier.
        let mut pinned_secondary = routes.watch_interface(2).unwrap();
        assert!(pinned_secondary.current().is_some());
        secondary.dns = vec!["198.51.100.53".parse().unwrap()];
        apply_networks(&routes, vec![wifi.clone(), secondary], false);
        assert!(pinned_secondary.changed().now_or_never().is_some());
        assert!(pinned_secondary.current().is_some());
        assert!(system.changed().now_or_never().is_none());
        assert!(pinned_wifi.changed().now_or_never().is_none());
        apply_networks(&routes, vec![wifi], false);
        assert!(pinned_secondary.changed().now_or_never().is_some());
        assert!(pinned_secondary.current().is_none());
        assert!(system.changed().now_or_never().is_none());
        assert!(pinned_wifi.changed().now_or_never().is_none());
    }

    #[tokio::test]
    async fn default_route_changes_notify_system_carriers_without_cancelling_other_bindings() {
        use futures_util::FutureExt;

        let mut wifi = network(1, "192.0.2.1", true);
        let mut secondary = network(2, "198.51.100.2", false);
        let routes = Routes::with_networks(vec![wifi.clone(), secondary.clone()]);
        let url = "https://relay.test".parse().unwrap();
        let mut system = routes.selected(&url);
        let mut pinned_wifi = routes.watch_interface(1).unwrap();
        let mut pinned_secondary = routes.watch_interface(2).unwrap();
        system.current();
        pinned_wifi.current();
        pinned_secondary.current();

        // An explicit VPN/proxy or resume event matters even with identical physical links.
        apply_networks(&routes, vec![wifi.clone(), secondary.clone()], true);
        assert!(system.changed().now_or_never().is_some());
        assert!(pinned_wifi.changed().now_or_never().is_none());
        assert!(pinned_secondary.changed().now_or_never().is_none());

        // Default-role changes move the system route while preserving physical bindings.
        wifi.default = false;
        secondary.default = true;
        apply_networks(&routes, vec![wifi.clone(), secondary.clone()], false);
        assert!(system.changed().now_or_never().is_some());
        assert!(pinned_wifi.changed().now_or_never().is_none());
        assert!(pinned_secondary.changed().now_or_never().is_none());

        // A new address on the default network invalidates both that binding and the system route.
        secondary.addresses = vec!["198.51.100.3".parse().unwrap()];
        apply_networks(&routes, vec![wifi, secondary], false);
        assert!(system.changed().now_or_never().is_some());
        assert!(pinned_secondary.changed().now_or_never().is_some());
        assert!(pinned_wifi.changed().now_or_never().is_none());

        // A virtual default route is still detected when physical bindings stay identical.
        routes.topology().apply(
            &routes,
            None,
            (Vec::new(), routes.candidates().iter().map(|i| i.network.clone()).collect()),
            Some("vpn0".into()),
            NetworkChange::default(),
        );
        assert!(system.changed().now_or_never().is_some());
        assert!(pinned_wifi.changed().now_or_never().is_none());
        assert!(pinned_secondary.changed().now_or_never().is_none());
    }

    #[tokio::test]
    async fn periodic_mapping_refresh_does_not_notify_path_policy_or_peer() {
        let routes = Routes::with_networks(vec![network(1, "192.0.2.1", true)]);
        let telemetry = routes.topology();
        let mut every = telemetry.subscribe();
        let mut major = telemetry.subscribe();
        let mut network = telemetry.subscribe();
        let mut peer = telemetry.subscribe();
        let old = telemetry.snapshot();
        telemetry.publish(routes.candidates(), Arc::default(), None, false, false);
        every.changed().await.unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(20), major.major_changed())
                .await
                .is_err()
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(20), network.network_changed())
                .await
                .is_err()
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(20), peer.report_changed(old.report()))
                .await
                .is_err()
        );
        telemetry.publish(
            routes.candidates(),
            Arc::default(),
            Some("vpn".into()),
            true,
            true,
        );
        major.major_changed().await.unwrap();
        network.network_changed().await.unwrap();
        assert_eq!(major.snapshot().default_route.as_deref(), Some("vpn"));
        assert_eq!(major.snapshot().report(), old.report());
    }
}
