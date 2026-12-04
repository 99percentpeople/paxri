//! Apply proxy exclusions to the actual destination and share CONNECT with TCP-based carriers.
use super::{ConnectError, InterfaceWatch, tls::MaybeTlsStreamBuilder};
use iroh_dns::dns::DnsResolver;
use std::net::SocketAddr;
use tokio::io::{AsyncRead, AsyncWrite};
use url::Url;

#[cfg(target_os = "android")]
static ANDROID_PROXY: std::sync::OnceLock<fn(&Url) -> Option<Url>> = std::sync::OnceLock::new();

/// Install the application host's Android ProxySelector.
#[cfg(target_os = "android")]
pub fn set_android_proxy_selector(selector: fn(&Url) -> Option<Url>) {
    let _ = ANDROID_PROXY.set(selector);
}

fn system_proxy(target: &Url) -> Option<(Url, Option<http::HeaderValue>)> {
    #[cfg(target_os = "android")]
    if let Some(select) = ANDROID_PROXY.get() {
        return select(target).map(|url| (url, None));
    }
    let uri = target.as_str().parse().ok()?;
    let proxy = hyper_util::client::proxy::matcher::Matcher::from_system().intercept(&uri)?;
    if !matches!(proxy.uri().scheme_str(), Some("http" | "https")) {
        return None;
    }
    Some((
        proxy.uri().to_string().parse().ok()?,
        proxy.basic_auth().cloned(),
    ))
}

/// Android's HTTP proxy for a request, honoring platform destination exclusions.
#[cfg(target_os = "android")]
pub fn android_http_proxy(target: &Url) -> Option<Url> {
    system_proxy(target).map(|(url, _)| url)
}

/// Whether the system would use an HTTP CONNECT proxy for this destination.
pub fn has_system_proxy(target: &Url) -> bool {
    system_proxy(target).is_some()
}

pub(super) fn configure(mut builder: MaybeTlsStreamBuilder, target: &Url) -> MaybeTlsStreamBuilder {
    if let Some((url, auth)) = system_proxy(target) {
        builder.proxy_authorization = auth;
        builder = builder.proxy_url(Some(url));
    }
    builder
}

/// Dial a TCP or TLS carrier using the same interface, DNS and HTTP CONNECT logic as a relay.
/// The stream's peer address identifies this connected carrier for framed I/O.
pub async fn connect_carrier(
    target: Url,
    dns: DnsResolver,
    tls: rustls::ClientConfig,
    mut route: InterfaceWatch,
) -> Result<
    (
        impl AsyncRead + AsyncWrite + Unpin + Send + Sync,
        SocketAddr,
        SocketAddr,
    ),
    ConnectError,
> {
    let mut builder = MaybeTlsStreamBuilder::new(target.clone(), dns, tls);
    if let Some(selected) = route.current() {
        builder = builder.dial_interface(Some(selected));
    } else if route.uses_system_proxy() {
        builder = configure(builder, &target);
    }
    let stream = builder.connect().await?;
    let local = stream
        .as_ref()
        .local_addr()
        .map_err(|_| n0_error::e!(ConnectError::NoLocalAddr))?;
    let remote = stream
        .as_ref()
        .peer_addr()
        .map_err(|_| n0_error::e!(ConnectError::NoLocalAddr))?;
    Ok((stream, local, remote))
}
