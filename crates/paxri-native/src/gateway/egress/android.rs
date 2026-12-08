//! Per-socket Android networking. The host owns a passive NetworkCallback.
use super::Network;
use futures_util::future::BoxFuture;
use iroh::dns::{BoxIter, DnsError, DnsResolver, Resolver, TxtRecordData};
use std::{
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    os::fd::AsRawFd,
    sync::{LazyLock, Mutex, OnceLock},
};
use tokio::sync::watch;

static NETWORKS: LazyLock<watch::Sender<Vec<Network>>> =
    LazyLock::new(|| watch::channel(Vec::new()).0);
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
    let was_zero = *count == 0;
    *count += 1;
    if was_zero
        && let Some(demand) = SECONDARY_DEMAND.get()
    {
        demand(true);
    }
    SecondaryInterfaceLease { _private: () }
}

/// Update the non-VPN internet networks reported by ConnectivityManager.
pub fn update(json: &str) {
    if let Ok(mut next) = serde_json::from_str::<Vec<Network>>(json) {
        next.sort_unstable();
        NETWORKS.send_if_modified(|old| {
            if *old == next {
                return false;
            }
            *old = next;
            true
        });
    }
}

/// The default VPN or proxy can change while all physical links stay up.
pub fn system_changed() {
    NETWORKS.send_modify(|_| {});
}

pub(super) fn networks() -> Vec<Network> {
    NETWORKS.borrow().clone()
}

pub(crate) fn changes() -> watch::Receiver<Vec<Network>> {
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
