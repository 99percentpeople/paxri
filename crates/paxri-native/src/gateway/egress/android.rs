//! Per-socket Android networking. The host owns a passive NetworkCallback.
use super::{Network, NetworkTransport};
use futures_util::future::BoxFuture;
use iroh::dns::{BoxIter, DnsError, DnsResolver, Resolver, TxtRecordData};
use std::{
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    os::fd::AsRawFd,
    sync::{LazyLock, Mutex, OnceLock},
    time::Duration,
};
use tokio::sync::watch;

/// Keep route changes separate from physical-network discovery, even when callbacks coalesce.
#[derive(Clone, Debug, Default)]
pub(crate) struct PlatformNetworks {
    networks: Vec<Network>,
    pub(crate) system_epoch: u64,
}

static NETWORKS: LazyLock<watch::Sender<PlatformNetworks>> =
    LazyLock::new(|| watch::channel(PlatformNetworks::default()).0);
static UNAVAILABLE: LazyLock<watch::Sender<u64>> = LazyLock::new(|| watch::channel(0).0);
type Lookup = fn(u64, &str) -> Vec<IpAddr>;
type SecondaryDemand = fn(bool);
static LOOKUP: OnceLock<Lookup> = OnceLock::new();
static SECONDARY_DEMAND: OnceLock<SecondaryDemand> = OnceLock::new();
static DEMAND_COUNT: Mutex<usize> = Mutex::new(0);

/// Install Network.getAllByName from the mobile host.
pub fn set_lookup(lookup: Lookup) {
    let _ = LOOKUP.set(lookup);
}

/// Install an on-demand cellular request hook from the mobile host so Android keeps
/// cellular data up alongside Wi-Fi only while preparing or using an auxiliary link.
pub fn set_secondary_interface_demand(demand: SecondaryDemand) {
    let _ = SECONDARY_DEMAND.set(demand);
}

#[derive(Debug)]
pub(crate) struct SecondaryInterfaceLease {
    _private: (),
}

impl Drop for SecondaryInterfaceLease {
    fn drop(&mut self) {
        let mut count = DEMAND_COUNT.lock().unwrap_or_else(|e| e.into_inner());
        *count = count.saturating_sub(1);
        if *count == 0
            && let Some(demand) = SECONDARY_DEMAND.get()
        {
            demand(false);
        }
    }
}

pub(crate) fn acquire_secondary_interface() -> SecondaryInterfaceLease {
    let mut count = DEMAND_COUNT.lock().unwrap_or_else(|e| e.into_inner());
    *count += 1;
    // Call through idempotently so a prior onUnavailable() or monitor restart cannot wedge demand.
    if let Some(demand) = SECONDARY_DEMAND.get() {
        demand(true);
    }
    SecondaryInterfaceLease { _private: () }
}

pub(crate) fn has_active_demand() -> bool {
    *DEMAND_COUNT.lock().unwrap_or_else(|e| e.into_inner()) > 0
}

/// Notify Rust that ConnectivityManager reported the requested cellular network unavailable.
pub fn mark_secondary_unavailable() {
    UNAVAILABLE.send_modify(|epoch| *epoch = epoch.wrapping_add(1));
}

#[derive(Debug)]
pub(crate) enum SecondaryPrepareOutcome {
    /// At least two physical interfaces are now available; hold the optional lease for the link's lifetime.
    Ready(Option<SecondaryInterfaceLease>),
    /// No second interface can be requested (e.g. device is cellular-only or has no non-VPN networks).
    NotApplicable,
    /// Android ConnectivityManager explicitly reported cellular unavailable.
    Unavailable,
    /// Timed out waiting for a second physical interface to come up.
    TimedOut,
}

/// Ensure a second physical interface is ready on Android, requesting cellular only on demand
/// when Wi-Fi/Ethernet is active and cellular is asleep, and aborting promptly on unavailability.
pub(crate) async fn prepare_secondary_interface(
    topology: &crate::gateway::telemetry::NetworkTelemetry,
    limit: Duration,
) -> SecondaryPrepareOutcome {
    let mut changes = topology.subscribe();
    let (network_count, has_cellular) = {
        let snapshot = changes.snapshot();
        let nets = &snapshot.physical;
        (
            nets.len(),
            nets.iter()
                .any(|n| n.network.transport == NetworkTransport::Cellular),
        )
    };
    // Acquiring demand calls the host synchronously; network callbacks must remain free
    // to update NETWORKS while holding the host's network monitor lock.
    if network_count >= 2 {
        return SecondaryPrepareOutcome::Ready(has_cellular.then(acquire_secondary_interface));
    }
    if network_count == 0 || has_cellular {
        return SecondaryPrepareOutcome::NotApplicable;
    }
    let mut unavailable = UNAVAILABLE.subscribe();
    unavailable.borrow_and_update();
    let lease = acquire_secondary_interface();
    let ready = tokio::select! {
        res = changes.wait_for_secondary() => {
            if res.is_ok() {
                SecondaryPrepareOutcome::Ready(Some(lease))
            } else {
                drop(lease);
                SecondaryPrepareOutcome::Unavailable
            }
        }
        res = unavailable.changed() => {
            drop(lease);
            if res.is_ok() {
                SecondaryPrepareOutcome::Unavailable
            } else {
                SecondaryPrepareOutcome::TimedOut
            }
        }
        _ = tokio::time::sleep(limit) => {
            drop(lease);
            SecondaryPrepareOutcome::TimedOut
        }
    };
    ready
}

/// Update the non-VPN internet networks reported by ConnectivityManager.
pub fn update(json: &str) {
    if let Ok(mut next) = serde_json::from_str::<Vec<Network>>(json) {
        next.sort_unstable();
        NETWORKS.send_if_modified(|state| {
            if state.networks == next {
                return false;
            }
            state.networks = next;
            true
        });
    }
}

/// The default VPN or proxy can change while all physical links stay up.
pub fn system_changed() {
    NETWORKS.send_modify(|state| state.system_epoch = state.system_epoch.wrapping_add(1));
}

pub(super) fn networks() -> Vec<Network> {
    NETWORKS.borrow().networks.clone()
}

pub(crate) fn changes() -> watch::Receiver<PlatformNetworks> {
    NETWORKS.subscribe()
}

#[link(name = "android")]
unsafe extern "C" {
    fn android_setsocknetwork(network: u64, fd: std::ffi::c_int) -> std::ffi::c_int;
}

pub(super) fn bind(socket: &socket2::Socket, handle: u64) -> io::Result<()> {
    // The Network handle is supplied by Android. The socket remains owned by the caller.
    if handle != 0 && unsafe { android_setsocknetwork(handle, socket.as_raw_fd()) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[derive(Debug, Clone, Copy)]
struct NetworkDns(u64);

impl NetworkDns {
    fn lookup<T: Send + 'static>(
        &self,
        host: String,
        select: fn(IpAddr) -> Option<T>,
    ) -> BoxFuture<'static, Result<BoxIter<T>, DnsError>> {
        let handle = self.0;
        Box::pin(async move {
            let values = tokio::task::spawn_blocking(move || {
                LOOKUP.get().map(|f| f(handle, &host)).unwrap_or_default()
            })
            .await
            .map_err(|_| n0_error::e!(DnsError::NoResponse))?;
            if values.is_empty() {
                return Err(n0_error::e!(DnsError::NoResponse));
            }
            Ok(Box::new(values.into_iter().filter_map(select)) as BoxIter<T>)
        })
    }
}

impl Resolver for NetworkDns {
    fn lookup_ipv4(&self, host: String) -> BoxFuture<'static, Result<BoxIter<Ipv4Addr>, DnsError>> {
        self.lookup(host, |a| {
            if let IpAddr::V4(ip) = a {
                Some(ip)
            } else {
                None
            }
        })
    }
    fn lookup_ipv6(&self, host: String) -> BoxFuture<'static, Result<BoxIter<Ipv6Addr>, DnsError>> {
        self.lookup(host, |a| {
            if let IpAddr::V6(ip) = a {
                Some(ip)
            } else {
                None
            }
        })
    }
    fn lookup_txt(
        &self,
        _: String,
    ) -> BoxFuture<'static, Result<BoxIter<TxtRecordData>, DnsError>> {
        Box::pin(async { Err(n0_error::e!(DnsError::NoResponse)) })
    }
    fn clear_cache(&self) {}
    fn reset(&self) -> Box<dyn Resolver> {
        Box::new(*self)
    }
}

pub(super) fn resolver(handle: u64) -> DnsResolver {
    DnsResolver::custom(NetworkDns(handle))
}
