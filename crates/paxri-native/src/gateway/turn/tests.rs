use super::*;
use crate::gateway::{NativeSession, connections::Connections};
use ::turn::{
    auth::{AuthHandler, generate_auth_key},
    relay::relay_static::RelayAddressGeneratorStatic,
    server::{
        Server,
        config::{ConnConfig, ServerConfig},
    },
};
use allocation::{Framed, Servers, Socket};
use iroh::{RelayMode, RelayUrl, endpoint::presets, protocol::Router};
use iroh_relay::server::{RelayConfig, Server as IrohRelay, ServerConfig as IrohConfig};
use paxri_config::Url;
use paxri_config::{DeviceInfo, DevicePlatform};
use paxri_core::{
    PeerSession, StreamKind,
    connection::PathKind,
    session::{IncomingStream, PROTOCOL},
};
use std::net::{Ipv4Addr, SocketAddr};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::{TcpListener, TcpStream, UdpSocket},
    sync::{mpsc, oneshot},
};
use tokio_rustls::TlsAcceptor;
use webrtc_util::vnet::net::Net;

#[derive(Debug)]
struct DialRecorder {
    dns: iroh::dns::DnsResolver,
    ports: Mutex<Vec<u16>>,
}

impl iroh_relay::client::DialInterface for DialRecorder {
    fn resolver(&self) -> &iroh::dns::DnsResolver {
        &self.dns
    }
    fn bind(&self, _: &socket2::Socket, destination: SocketAddr) -> std::io::Result<()> {
        self.ports.lock().unwrap().push(destination.port());
        Ok(())
    }
}

struct Auth;

#[test]
fn old_issuer_profile_loads_without_opening_credential_files() -> Result<()> {
    use paxri_config::{NativeChange, file};
    let dir = tempfile::tempdir()?;
    let profile = dir.path().join("config.toml");
    std::fs::write(
        &profile,
        "version=1\n[native.turn]\nkey_id='retired'\ntoken_file='absent'\ncredentials_file='absent'\n",
    )?;
    let settings = file::set_native(&profile, NativeChange::TurnEnabled(true), false)?.turn;
    let configure = |disabled| {
        Network::configured(
            &settings,
            disabled,
            watch::channel(Default::default()).1,
            Default::default(),
        )
    };
    assert!(configure(false).is_some());
    assert!(configure(true).is_none());
    assert!(!serde_json::to_string(&settings)?.contains("absent"));
    Ok(())
}

impl AuthHandler for Auth {
    fn auth_handle(
        &self,
        name: &str,
        realm: &str,
        _: SocketAddr,
    ) -> Result<Vec<u8>, ::turn::Error> {
        if !matches!(name, "device-0" | "device-1") {
            return Err(::turn::Error::Other("unknown login".into()));
        }
        Ok(generate_auth_key(name, realm, "fixture-secret"))
    }
}

async fn turn_server(socket: Socket, relay_ip: Ipv4Addr) -> Result<Server> {
    Ok(Server::new(ServerConfig {
        conn_configs: vec![ConnConfig {
            conn: socket,
            relay_addr_generator: Box::new(RelayAddressGeneratorStatic {
                relay_address: relay_ip.into(),
                address: relay_ip.to_string(),
                net: Arc::new(Net::new(None)),
            }),
        }],
        realm: "localhost".into(),
        auth_handler: Arc::new(Auth),
        channel_bind_timeout: Duration::ZERO,
        alloc_close_notify: None,
    })
    .await?)
}

async fn node_directory(
    urls: Vec<Url>,
    expected_fetches: usize,
    issuance_delay: Duration,
) -> Result<(Url, tokio::task::JoinHandle<Result<()>>)> {
    use tokio::io::{AsyncBufReadExt, BufReader};
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let source = format!("http://{}/v1/nodes", listener.local_addr()?).parse()?;
    let task = tokio::spawn(async move {
        let mut fetched = 0;
        let mut issued = 0;
        while fetched < expected_fetches || issued < 2 {
            let mut request = BufReader::new(listener.accept().await?.0);
            let mut line = String::new();
            request.read_line(&mut line).await?;
            let body = match line.trim_end() {
                "GET /v1/nodes HTTP/1.1" => {
                    fetched += 1;
                    serde_json::json!({"version": 1, "turn": urls, "turn_credentials_url": "/v1/turn/credentials"})
                }
                "POST /v1/turn/credentials HTTP/1.1" => {
                    sleep(issuance_delay).await;
                    let name = format!("device-{issued}");
                    issued += 1;
                    serde_json::json!({
                        "expires_at": paxri_core::connection::unix_time_ms()/1000+3600,
                        "iceServers":[{"urls":urls, "username":name, "credential":"fixture-secret"}]
                    })
                }
                _ => anyhow::bail!("unexpected directory request"),
            }.to_string();
            loop {
                line.clear();
                ensure!(
                    request.read_line(&mut line).await? > 0,
                    "incomplete HTTP request"
                );
                if line == "\r\n" {
                    break;
                }
                assert!(!line.to_ascii_lowercase().starts_with("authorization:"));
            }
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            request.get_mut().write_all(response.as_bytes()).await?;
        }
        Ok(())
    });
    Ok((source, task))
}

#[tokio::test]
async fn binding_probes_use_each_carrier_without_creating_allocations() -> Result<()> {
    use paxri_config::nodes::TurnEndpoint;
    let udp = Arc::new(UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await?);
    let port = udp.local_addr()?.port();
    let server = turn_server(udp, Ipv4Addr::LOCALHOST).await?;
    let probe = Servers::fixture(&[port], None, None);
    let ep = TurnEndpoint::parse(&probe.selected_urls()[0]).map_err(anyhow::Error::msg)?;
    timeout(Duration::from_secs(4), probe.measure(&ep)).await??;
    assert!(server.get_allocations_info(None).await?.is_empty());
    server.close().await?;
    for tls in [false, true] {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let port = listener.local_addr()?.port();
        let (certs, config) = iroh_relay::server::testing::self_signed_tls_certs_and_config();
        let roots = iroh_relay::tls::CaTlsConfig::custom_roots(certs)
            .client_config(iroh_relay::tls::default_provider())?;
        let (done, check) = oneshot::channel();
        let task = tokio::spawn(async move {
            let (tcp, remote) = listener.accept().await?;
            let local = tcp.local_addr()?;
            let socket: Socket = if tls {
                Arc::new(Framed::new(
                    TlsAcceptor::from(Arc::new(config)).accept(tcp).await?,
                    local,
                    remote,
                ))
            } else {
                Arc::new(Framed::new(tcp, local, remote))
            };
            let server = turn_server(socket, Ipv4Addr::LOCALHOST).await?;
            check.await?;
            assert!(server.get_allocations_info(None).await?.is_empty());
            server.close().await?;
            Ok::<_, anyhow::Error>(())
        });
        let scheme = if tls { "turns" } else { "turn" };
        let url: Url = format!("{scheme}:localhost:{port}?transport=tcp").parse()?;
        let ep = TurnEndpoint::parse(&url).map_err(anyhow::Error::msg)?;
        let probe = Servers::fixture(&[], Some(port), Some(Arc::new(roots)));
        timeout(Duration::from_secs(4), probe.measure(&ep)).await??;
        done.send(()).unwrap();
        timeout(Duration::from_secs(4), task).await???;
    }
    Ok(())
}

#[tokio::test]
async fn new_allocation_tries_the_measured_entry_first_and_retains_fallbacks() -> Result<()> {
    use paxri_core::connection::{TurnProbe, unix_time_ms};
    let a = Arc::new(UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await?);
    let b = Arc::new(UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await?);
    let ports = [a.local_addr()?.port(), b.local_addr()?.port()];
    let a = turn_server(a, Ipv4Addr::LOCALHOST).await?;
    let b = turn_server(b, Ipv4Addr::LOCALHOST).await?;
    let mut servers = Servers::fixture(&ports, None, None);
    let (source, issuer) =
        node_directory(servers.selected_urls(), 1, Duration::from_millis(450)).await?;
    let profile = tempfile::tempdir()?;
    let directory = crate::directory::Directory::start(
        &profile.path().join("config.toml"),
        Some(&[source]),
        true,
    );
    let mut updates = directory.subscribe();
    timeout(
        Duration::from_secs(4),
        updates.wait_for(|d| !d.turn_credentials.is_empty()),
    )
    .await??;
    servers.directory = Some(updates);
    let now = unix_time_ms();
    let probes = servers
        .selected_urls()
        .iter()
        .zip([180, 23])
        .map(|(url, ms)| {
            let url = paxri_config::nodes::NodeList::Turn.key(url);
            (
                url,
                TurnProbe {
                    routes: None,
                    checked_at_ms: Some(now),
                    rtt_ms: Some(ms),
                },
            )
        })
        .collect();
    servers.probes.send_replace(probes);
    let allocation = servers.allocate(|_| None).await?;
    assert!(a.get_allocations_info(None).await?.is_empty());
    assert_eq!(b.get_allocations_info(None).await?.len(), 1);
    drop(allocation);
    b.close().await?;
    let _fallback = servers.allocate(|_| None).await?;
    assert_eq!(a.get_allocations_info(None).await?.len(), 1);
    a.close().await?;
    timeout(Duration::from_secs(4), issuer).await???;
    Ok(())
}

#[test]
fn turn_ranking_keeps_ties_and_unmeasured_fallbacks_in_configured_order() {
    use paxri_config::nodes::TurnEndpoint;
    use paxri_core::connection::{TurnProbe, TurnProbes};
    let now = 1_000_000;
    let mut endpoints: Vec<_> = (1..=6)
        .map(|port| {
            TurnEndpoint::parse(&format!("turn:localhost:{port}").parse().unwrap()).unwrap()
        })
        .collect();
    let measurements = [
        (now - 601_000, Some(1)),
        (now, Some(34)),
        (now, None),
        (now, Some(42)),
        (now, Some(30)),
        (now + 300, Some(2)),
    ];
    let probes: TurnProbes = endpoints
        .iter()
        .zip(measurements)
        .map(|(ep, (checked, rtt_ms))| {
            (
                ep.url(),
                TurnProbe {
                    routes: None,
                    checked_at_ms: Some(checked),
                    rtt_ms,
                },
            )
        })
        .collect();
    super::probes::rank(&mut endpoints, &probes, now);
    assert_eq!(
        endpoints.iter().map(|ep| ep.port).collect::<Vec<_>>(),
        [2, 5, 4, 1, 3, 6]
    );
}

// A slightly slower bootstrap relay makes automatic RTT selection deterministic. It can be
// paused without closing QUIC to prove the test payload actually crossed the TURN allocations.
async fn gated_copy(
    mut rx: impl AsyncRead + Unpin,
    mut tx: impl AsyncWrite + Unpin,
    mut enabled: watch::Receiver<bool>,
) -> Result<()> {
    let mut buf = [0; 32768];
    loop {
        let n = rx.read(&mut buf).await?;
        if n == 0 {
            return Ok(());
        }
        enabled.wait_for(|yes| *yes).await?;
        sleep(Duration::from_millis(12)).await;
        tx.write_all(&buf[..n]).await?;
    }
}

async fn bootstrap() -> Result<(
    IrohRelay,
    RelayUrl,
    watch::Sender<bool>,
    tokio::task::JoinHandle<()>,
)> {
    let mut config = IrohConfig::default();
    config.relay = Some(RelayConfig::new((Ipv4Addr::LOCALHOST, 0)));
    let server = IrohRelay::spawn(config).await?;
    let dest = server.http_addr().unwrap();
    let proxy = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let url = format!("http://{}", proxy.local_addr()?).parse()?;
    let (gate, enabled) = watch::channel(true);
    let task = tokio::spawn(async move {
        let mut copies = tokio::task::JoinSet::new();
        while let Ok((client, _)) = proxy.accept().await {
            let enabled = enabled.clone();
            copies.spawn(async move {
                let server = TcpStream::connect(dest).await?;
                let (cr, cw) = client.into_split();
                let (sr, sw) = server.into_split();
                tokio::select! { r = gated_copy(cr, sw, enabled.clone()) => r, r = gated_copy(sr, cw, enabled) => r }
            });
        }
    });
    Ok((server, url, gate, task))
}

async fn endpoint(
    net: &Network,
    relay: RelayUrl,
    policy: &super::super::paths::Policy,
    direct: bool,
) -> Result<Endpoint> {
    let builder = Endpoint::builder(presets::Minimal).clear_ip_transports();
    let builder = if direct {
        builder.bind_addr((Ipv4Addr::LOCALHOST, 0))?
    } else {
        builder
    };
    let ep = builder
        .relay_interface(net.servers.test_interface.clone().unwrap_or_default())
        .relay_mode(RelayMode::custom([relay]))
        .add_custom_transport(Arc::new(net.clone()))
        .path_selector(Arc::new(policy.clone()))
        .bind()
        .await?;
    timeout(Duration::from_secs(6), ep.online()).await?;
    Ok(ep)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn direct_connection_validates_turn_as_a_faster_relay_backup() -> Result<()> {
    use crate::gateway::paths::Policy;
    use paxri_core::connection::{RelayNodeStatus, TurnProbe, unix_time_ms};
    let socket = Arc::new(UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await?);
    let port = socket.local_addr()?.port();
    let turn = turn_server(socket, Ipv4Addr::LOCALHOST).await?;
    let (relay, url, _gate, proxy) = bootstrap().await?;
    let relays = watch::Sender::new(vec![RelayNodeStatus {
        url: url.clone().into(),
        connected: true,
        checked_at_ms: Some(unix_time_ms()),
        rtt_ms: Some(55),
        routes: None,
    }]);
    let bind = |user| {
        let url = url.clone();
        let relays = relays.subscribe();
        async move {
            let servers = Servers::fixture(&[port], None, None).with_fixture_login(user);
            // TURN's two legs total 30 ms, between loopback direct and the 110 ms native relay.
            let carrier = paxri_config::nodes::NodeList::Turn.key(&servers.selected_urls()[0]);
            servers.probes.send_replace(
                [(
                    carrier,
                    TurnProbe {
                        checked_at_ms: Some(unix_time_ms()),
                        rtt_ms: Some(15),
                        routes: None,
                    },
                )]
                .into(),
            );
            let net = Network::new(servers);
            let policy = Policy::default();
            let ep = endpoint(&net, url, &policy, true).await?;
            policy.monitor(ep.clone(), relays, net.servers.probes.subscribe());
            Ok::<_, anyhow::Error>((ep, net, policy))
        }
    };
    let ((a, na, policy_a), (b, nb, policy_b)) =
        tokio::try_join!(bind("device-0"), bind("device-1"))?;
    let (pa, _rx_a, ra) = paired(&a, &b, na, policy_a)?;
    let (pb, mut rx_b, rb) = paired(&b, &a, nb, policy_b)?;
    for pool in [&pa, &pb] {
        pool.local_info.send_modify(|i| {
            i.capabilities.turn_paths = false;
            i.capabilities.relay_rtts = true;
        });
    }
    let session = pa.get(&a, b.addr()).await?;
    let peer = pb.get(&b, a.addr()).await?;
    for s in [&session, &peer] {
        timeout(SETUP, async {
            loop {
                let status = s.status();
                if status.path == PathKind::Direct
                    && status
                        .path_candidates
                        .iter()
                        .any(|p| p.kind == PathKind::Relay)
                {
                    break;
                }
                sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .context("direct primary with native relay standby")?;
    }
    for pool in [&pa, &pb] {
        pool.local_info
            .send_modify(|i| i.capabilities.turn_paths = true);
    }
    for s in [&session, &peer] {
        timeout(SETUP, async {
            loop {
                let status = s.status();
                if status
                    .path_candidates
                    .iter()
                    .any(|p| p.kind == PathKind::Turn && !p.selected && p.rtt_ms < 110)
                {
                    assert_eq!(status.path, PathKind::Direct);
                    assert!(
                        status
                            .path_candidates
                            .iter()
                            .any(|p| p.kind == PathKind::Relay && !p.selected)
                    );
                    break;
                }
                sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .context("validated TURN standby on direct connection")?;
    }
    let mut stream = session.open(StreamKind::Terminal).await?;
    stream.write_u8(17).await?;
    let mut incoming = timeout(SETUP, rx_b.recv())
        .await?
        .context("incoming stream")?
        .stream;
    assert_eq!(incoming.read_u8().await?, 17);
    let conn = session.quic_connection();
    let direct = conn
        .paths()
        .iter()
        .find(|p| p.is_selected())
        .unwrap()
        .remote_addr()
        .clone();
    let mut changes = std::pin::pin!(conn.path_events());
    a.withdraw_remote_path(b.id(), direct.clone()).await;
    timeout(Duration::from_secs(5), async {
        while let Some(event) = changes.next().await {
            if let iroh::endpoint::PathEvent::Selected { remote_addr, .. } = event
                && remote_addr != direct
            {
                ensure!(
                    super::super::paths::kind(&remote_addr) == PathKind::Turn,
                    "unexpected backup {remote_addr}"
                );
                return Ok(());
            }
        }
        anyhow::bail!("connection closed")
    })
    .await
    .context("TURN takes over from direct")??;
    timeout(Duration::from_secs(5), async {
        incoming.write_u8(23).await?;
        ensure!(
            stream.read_u8().await? == 23,
            "original stream after failover"
        );
        Ok::<_, anyhow::Error>(())
    })
    .await??;
    tokio::try_join!(ra.shutdown(), rb.shutdown())?;
    proxy.abort();
    relay.shutdown().await?;
    turn.close().await?;
    Ok(())
}

fn paired(
    local: &Endpoint,
    peer: &Endpoint,
    net: Network,
    policy: super::super::paths::Policy,
) -> Result<(
    Arc<Connections>,
    mpsc::Receiver<IncomingStream<NativeSession>>,
    Router,
)> {
    let config = paxri_config::parse(&format!(
        "version=1\n[peers.peer]\nendpoint_id=\"{}\"",
        peer.id()
    ))
    .map_err(anyhow::Error::msg)?;
    let config = watch::channel(Arc::new(config)).1;
    let (incoming, received) = mpsc::channel(8);
    let caps = DeviceCapabilities {
        turn_paths: true,
        turn_issuer: false,
        turn_local: true,
        ..Default::default()
    };
    let info = DeviceInfo {
        platform: DevicePlatform::Linux,
        capabilities: caps,
        device_name: None,
    };
    let pool = Arc::new(Connections::new(
        local.clone(),
        config,
        incoming,
        mpsc::channel(8).0,
        info,
        Some(net),
        None,
        None,
        Default::default(),
        false,
        watch::channel(Vec::new()).1,
        policy,
        Default::default(),
    ));
    let router = Router::builder(local.clone())
        .accept(PROTOCOL, pool.clone())
        .spawn();
    Ok((pool, received, router))
}

async fn wait_path(session: &NativeSession, expected: PathKind, deadline: Duration) -> Result<()> {
    timeout(deadline, async {
        while session.status().path != expected {
            sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .with_context(|| {
        format!(
            "expected {expected:?}, observed {:?}",
            session.status().path
        )
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn paired_session_uses_public_directory_for_mixed_turn_and_moves_live_streams() -> Result<()>
{
    mixed_turn_path(false).await
}

#[tokio::test]
async fn paired_session_uses_custom_turn_with_independent_logins() -> Result<()> {
    mixed_turn_path(true).await
}

async fn mixed_turn_path(local_logins: bool) -> Result<()> {
    let udp = Arc::new(UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await?);
    let udp_port = udp.local_addr()?.port();
    let udp_server = turn_server(udp, Ipv4Addr::LOCALHOST).await?;
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let tls_port = listener.local_addr()?.port();
    let (certs, server_tls) = iroh_relay::server::testing::self_signed_tls_certs_and_config();
    let roots = iroh_relay::tls::CaTlsConfig::custom_roots(certs)
        .client_config(iroh_relay::tls::default_provider())?;
    let (cut, stop) = oneshot::channel();
    // Linux routes 127/8 to loopback, so the two TURN servers can allocate on separate IPs.
    let tls_relay_ip = if cfg!(target_os = "linux") {
        Ipv4Addr::new(127, 0, 0, 2)
    } else {
        Ipv4Addr::LOCALHOST
    };
    let tls_server = tokio::spawn(async move {
        let (tcp, remote) = listener.accept().await?;
        tcp.set_nodelay(true)?;
        let local = tcp.local_addr()?;
        let tls = TlsAcceptor::from(Arc::new(server_tls)).accept(tcp).await?;
        let socket: Socket = Arc::new(Framed::new(tls, local, remote));
        let server = turn_server(socket.clone(), tls_relay_ip).await?;
        let _ = stop.await;
        socket.close().await?;
        server.close().await?;
        Ok::<_, anyhow::Error>(())
    });
    let blackhole = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let recorder = Arc::new(DialRecorder {
        dns: iroh::dns::DnsResolver::new(),
        ports: Mutex::new(Vec::new()),
    });
    let (_tx, rx) = watch::channel(Some(
        recorder.clone() as Arc<dyn iroh_relay::client::DialInterface>
    ));
    let interface = iroh_relay::client::InterfaceWatch::new(rx);
    let mut servers_a = Servers::fixture(&[udp_port], None, None);
    servers_a.test_interface = Some(interface.clone());
    let mut servers_b = Servers::fixture(
        &[blackhole.local_addr()?.port()],
        Some(tls_port),
        Some(Arc::new(roots)),
    );
    servers_b.test_interface = Some(interface);
    let profiles = tempfile::tempdir()?;
    let mut directories = Vec::new();
    let (net_a, net_b, issued) = if local_logins {
        (
            Network::new(servers_a.with_fixture_login("device-0")),
            Network::new(servers_b.with_fixture_login("device-1")),
            None,
        )
    } else {
        let urls: Vec<_> = servers_a
            .urls
            .iter()
            .chain(&servers_b.urls)
            .flatten()
            .cloned()
            .collect();
        let (source, issued) = node_directory(urls, 2, Duration::ZERO).await?;
        for (name, servers) in [("a.toml", &mut servers_a), ("b.toml", &mut servers_b)] {
            let directory = crate::directory::Directory::start(
                &profiles.path().join(name),
                Some(std::slice::from_ref(&source)),
                true,
            );
            servers.directory = Some(directory.subscribe());
            directories.push(directory);
        }
        (
            Network::new(servers_a),
            Network::new(servers_b),
            Some(issued),
        )
    };
    let (bootstrap, url, gate, proxy) = bootstrap().await?;
    let relay_port = url.port().unwrap();
    let policy_a = super::super::paths::Policy::default();
    let policy_b = super::super::paths::Policy::default();
    let (a, b) = tokio::try_join!(
        endpoint(&net_a, url.clone(), &policy_a, false),
        endpoint(&net_b, url.clone(), &policy_b, false)
    )?;
    // Exercise the production selector with observations specific to each active
    // carrier. Both ends use the same TURN hostname, one over UDP and one over TLS.
    let relay_rows = watch::Sender::new(vec![paxri_core::connection::RelayNodeStatus {
        url: url.into(),
        connected: true,
        checked_at_ms: Some(paxri_core::connection::unix_time_ms()),
        rtt_ms: Some(55),
        routes: None,
    }]);
    if !local_logins {
        for (ep, net, policy) in [(&a, &net_a, &policy_a), (&b, &net_b, &policy_b)] {
            let probes = net
                .servers
                .selected_urls()
                .iter()
                .map(|url| {
                    (
                        paxri_config::nodes::NodeList::Turn.key(url),
                        paxri_core::connection::TurnProbe {
                            checked_at_ms: Some(paxri_core::connection::unix_time_ms()),
                            rtt_ms: Some(2),
                            routes: None,
                        },
                    )
                })
                .collect();
            net.servers.probes.send_replace(probes);
            policy.monitor(
                ep.clone(),
                relay_rows.subscribe(),
                net.servers.probes.subscribe(),
            );
        }
    }
    let (pa, _rx_a, ra) = paired(&a, &b, net_a, policy_a)?;
    let (pb, mut rx_b, rb) = paired(&b, &a, net_b, policy_b)?;
    if !local_logins {
        pa.local_info
            .send_modify(|i| i.capabilities.relay_rtts = true);
        pb.local_info
            .send_modify(|i| i.capabilities.relay_rtts = true);
    }
    // Withhold the receiving peer's support, regardless of which endpoint won the election.
    let receiver_caps = if b.id() < a.id() {
        &pa.local_info
    } else {
        &pb.local_info
    };
    receiver_caps.send_modify(|i| i.capabilities.turn_paths = false);
    // TURN negotiation uses the admitted connection regardless of which device dialed it.
    let peer = pb.get(&b, a.addr()).await?;
    let main = pa.get(&a, b.addr()).await?;
    let mut stream = main.open(StreamKind::Terminal).await?;
    stream.write_u8(17).await?;
    let mut other = timeout(Duration::from_secs(5), rx_b.recv())
        .await?
        .context("incoming terminal")?
        .stream;
    assert_eq!(other.read_u8().await?, 17);
    sleep(Duration::from_secs(4)).await;
    assert_eq!(main.status().path, PathKind::Relay);
    assert!(udp_server.get_allocations_info(None).await?.is_empty());
    receiver_caps.send_modify(|i| i.capabilities.turn_paths = true);
    tokio::try_join!(
        wait_path(&main, PathKind::Turn, SETUP),
        wait_path(&peer, PathKind::Turn, SETUP)
    )?;
    for (session, port, peer_ip) in [
        (&main, udp_port, tls_relay_ip),
        (&peer, tls_port, Ipv4Addr::LOCALHOST),
    ] {
        let status = session.status();
        let selected = status
            .path_candidates
            .iter()
            .find(|p| p.selected)
            .context("selected TURN route")?;
        let carrier = selected.turn_url.as_ref().context("local TURN carrier")?;
        assert_eq!(
            paxri_config::nodes::TurnEndpoint::parse(carrier)
                .unwrap()
                .port,
            port
        );
        assert_eq!(
            selected.address.parse::<SocketAddr>()?.ip(),
            std::net::IpAddr::V4(peer_ip)
        );
        assert_eq!(Some(&selected.address), status.address.as_ref());
        assert!(
            status
                .path_candidates
                .iter()
                .any(|p| !p.selected && p.kind == PathKind::Relay)
        );
    }
    if let Some(issued) = issued {
        issued.await??;
    }
    {
        let ports = recorder.ports.lock().unwrap();
        assert!(
            ports.contains(&udp_port) && ports.contains(&tls_port) && ports.contains(&relay_port),
            "TURN UDP, TURN TLS and the native relay must all use the selected interface"
        );
    }
    let mut ticket = iroh::EndpointAddr::new(b.id());
    main.add_paths(&mut ticket);
    assert!(
        ticket
            .addrs
            .iter()
            .chain(a.addr().addrs.iter())
            .all(|a| !matches!(a, TransportAddr::Custom(_)))
    );

    gate.send_replace(false);
    let payload: Vec<_> = (0..1024 * 1024).map(|i| (i ^ (i >> 9)) as u8).collect();
    let mut received = vec![0; payload.len()];
    timeout(Duration::from_secs(12), async {
        use paxri_core::session::{FileDirection, StreamRequest};
        let mut file = main
            .open(StreamRequest::File {
                direction: FileDirection::Upload,
            })
            .await?;
        let incoming = rx_b.recv().await.context("incoming file stream")?;
        assert_eq!(incoming.kind, StreamKind::Files);
        let mut file_peer = incoming.stream;
        tokio::try_join!(
            file.write_all(&payload),
            file_peer.read_exact(&mut received),
            stream.write_all(b"T"),
            async {
                assert_eq!(other.read_u8().await?, b'T');
                Ok::<_, std::io::Error>(())
            }
        )?;
        assert_eq!(received, payload);
        tokio::try_join!(other.write_all(&payload), stream.read_exact(&mut received))?;
        assert_eq!(received, payload);
        Ok::<_, anyhow::Error>(())
    })
    .await
    .context("bidirectional application traffic through TURN")??;
    gate.send_replace(true);
    // An OS network-change notification while the bound local IP stays valid must probe the
    // active TURN path in place instead of abandoning it back to the native relay.
    let (endpoint, conn) = if main.quic_connection().side().is_client() == local_logins {
        (&a, main.quic_connection())
    } else {
        (&b, peer.quic_connection())
    };
    let (old_id, address) = conn
        .paths()
        .iter()
        .find(|p| p.is_selected() && matches!(p.remote_addr(), TransportAddr::Custom(_)))
        .map(|p| (p.id(), p.remote_addr().clone()))
        .context("selected TURN path")?;
    let mut events = std::pin::pin!(conn.path_events());
    a.network_change().await;
    b.network_change().await;
    timeout(Duration::from_secs(4), async {
        stream.write_u8(42).await?;
        assert_eq!(other.read_u8().await?, 42);
        Ok::<_, anyhow::Error>(())
    })
    .await
    .context("traffic across TURN after non-destructive network change")??;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        conn.paths()
            .iter()
            .any(|p| p.id() == old_id && p.is_selected() && p.remote_addr() == &address),
        "network_change abandoned an active recoverable TURN path: {:?}",
        conn.paths()
            .iter()
            .map(|p| (p.id(), p.is_selected(), p.remote_addr().clone()))
            .collect::<Vec<_>>()
    );
    while let Ok(Some(event)) = timeout(Duration::from_millis(20), events.next()).await {
        assert!(
            !matches!(event, iroh::endpoint::PathEvent::Closed { id, .. } if id == old_id),
            "unexpected TURN path close on non-destructive network change: {event:?}"
        );
    }
    // Retire just the QUIC path. The negotiated addresses and the relay sockets remain live.
    endpoint
        .withdraw_remote_path(conn.remote_id(), address.clone())
        .await;
    timeout(Duration::from_secs(2), async {
        while let Some(event) = events.next().await {
            if matches!(event, iroh::endpoint::PathEvent::Closed { id, .. } if id == old_id) {
                return Ok::<_, anyhow::Error>(());
            }
        }
        anyhow::bail!("primary connection closed")
    })
    .await
    .context("either QUIC role withdraws a failed carrier immediately")??;
    timeout(Duration::from_secs(12), async {
        let mut updates = std::pin::pin!(conn.paths_stream());
        while let Some(paths) = updates.next().await {
            if paths
                .iter()
                .any(|p| p.is_selected() && p.remote_addr() == &address && p.id() != old_id)
            {
                return Ok::<_, anyhow::Error>(());
            }
        }
        anyhow::bail!("primary connection closed");
    })
    .await
    .context("revalidate the existing TURN allocation on the same connection")??;
    cut.send(()).unwrap();
    tls_server.await??;
    tokio::try_join!(
        wait_path(&main, PathKind::Relay, Duration::from_secs(40)),
        wait_path(&peer, PathKind::Relay, Duration::from_secs(40))
    )?;
    timeout(Duration::from_secs(6), async {
        stream.write_u8(99).await?;
        assert_eq!(other.read_u8().await?, 99);
        Ok::<_, anyhow::Error>(())
    })
    .await
    .context("original terminal after TURN failure")??;
    for (pool, session) in [(&pa, &main), (&pb, &peer)] {
        use paxri_core::network_log::EventKind;
        let status = session.status();
        let mut journal = pool.journal.subscribe();
        timeout(
            Duration::from_secs(4),
            journal.wait_for(|records| {
                let switches = records.iter().filter(|e| {
                    e.kind == EventKind::Route
                        && e.connection.as_ref().is_some_and(|key| {
                            Some(key.id) == status.connection_id
                                && key.opened_ms == status.traffic.unwrap().connected_at_ms
                        })
                });
                switches.clone().any(|e| {
                    e.message.starts_with("Switched from iroh Relay")
                        && e.message.contains("to TURN")
                }) && switches.clone().any(|e| {
                    e.message.starts_with("Switched from TURN")
                        && e.message.contains("to iroh Relay")
                })
            }),
        )
        .await
        .context("observe relay, TURN and fallback in the physical connection journal")??;
    }
    tokio::try_join!(ra.shutdown(), rb.shutdown())?;
    proxy.abort();
    bootstrap.shutdown().await?;
    udp_server.close().await?;
    Ok(())
}

#[test]
fn routes_are_owned_by_one_pair_and_expire_with_the_lease() -> Result<()> {
    let network = Network::new(Servers::default());
    let a = iroh::SecretKey::generate().public();
    let b = iroh::SecretKey::generate().public();
    for ip in [
        "127.0.0.1",
        "10.4.5.6",
        "100.64.0.1",
        "169.254.2.3",
        "224.1.2.3",
        "198.18.0.1",
    ] {
        assert!(!Candidate::new((ip.parse::<Ipv4Addr>()?, 40404).into())?.valid());
    }
    let candidate = Candidate::new("1.1.1.1:40404".parse()?)?;
    assert!(candidate.valid());
    let addr = candidate.custom();
    let url = "turn:relay.example:3478?transport=udp".parse::<paxri_config::Url>()?;
    let lease = network.register(a, candidate, url.clone(), None, None)?;
    assert_eq!(network.carrier(a, &candidate.custom()), Some(url.clone()));
    assert_eq!(network.carrier(b, &candidate.custom()), None);
    assert!(network.active(a, &addr));
    assert!(!network.active(b, &addr));
    assert!(network.register(b, candidate, url, None, None).is_err());
    drop(lease);
    assert!(!network.active(a, &addr));
    Ok(())
}

#[tokio::test]
async fn tls_turn_frames_preserve_datagrams_across_stream_boundaries() -> Result<()> {
    use webrtc_util::Conn;
    let addr = "127.0.0.1:443".parse()?;
    let (raw, stream) = tokio::io::duplex(64);
    let framed = Framed::new(stream, addr, addr);
    let (mut input, mut output) = tokio::io::split(raw);
    let mut stun = [0u8; 20];
    stun[1] = 1;
    stun[4..8].copy_from_slice(&[0x21, 0x12, 0xa4, 0x42]);
    let channel = [0x40, 0, 0, 1, 9, 0, 0, 0];
    output.write_all(&channel[..2]).await?;
    output.write_all(&[&channel[2..], &stun].concat()).await?;
    let mut buf = [0; 24];
    let n = framed.recv(&mut buf).await?;
    assert_eq!(&buf[..n], &channel);
    let n = framed.recv(&mut buf).await?;
    assert_eq!(&buf[..n], &stun);
    framed.send(&channel[..5]).await?;
    input.read_exact(&mut buf[..8]).await?;
    assert_eq!(&buf[..8], &channel);
    assert!(framed.send(&channel[..4]).await.is_err());
    assert!(framed.send(&stun[..19]).await.is_err());
    Ok(())
}

#[tokio::test]
async fn turns_rejects_an_untrusted_server_certificate() -> Result<()> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let port = listener.local_addr()?.port();
    let (_, server) = iroh_relay::server::testing::self_signed_tls_certs_and_config();
    let (unrelated, _) = iroh_relay::server::testing::self_signed_tls_certs_and_config();
    let tls = iroh_relay::tls::CaTlsConfig::custom_roots(unrelated)
        .client_config(iroh_relay::tls::default_provider())?;
    let server = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await?;
        assert!(
            TlsAcceptor::from(Arc::new(server))
                .accept(tcp)
                .await
                .is_err()
        );
        Ok::<_, anyhow::Error>(())
    });
    let servers = Servers::fixture(&[], Some(port), Some(Arc::new(tls)));
    assert!(
        servers
            .with_fixture_login("device-0")
            .allocate(|_| None)
            .await
            .is_err()
    );
    timeout(Duration::from_secs(3), server).await???;
    Ok(())
}

#[tokio::test]
async fn vanished_pinned_turn_interface_does_not_fall_back_to_system() -> Result<()> {
    let udp = Arc::new(UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await?);
    let turn_port = udp.local_addr()?.port();
    let turn_srv = turn_server(udp, Ipv4Addr::LOCALHOST).await?;
    let network =
        Network::new(Servers::fixture(&[turn_port], None, None).with_fixture_login("device-0"));

    let recorder = Arc::new(DialRecorder {
        dns: iroh::dns::DnsResolver::new(),
        ports: Default::default(),
    });
    let (iface_tx, iface_rx) = watch::channel(Some(
        recorder.clone() as Arc<dyn iroh_relay::client::DialInterface>
    ));
    let pinned = iroh_relay::client::InterfaceWatch::new(iface_rx);

    // Prove the fixture works and a live pinned interface really invokes bind().
    let healthy = timeout(
        Duration::from_secs(3),
        network.allocate_auxiliary(|_| None, Some(pinned.clone()), Some(42)),
    )
    .await??;
    assert_eq!(healthy.bound_local_if, Some(42));
    assert_eq!(*recorder.ports.lock().unwrap(), vec![turn_port]);
    drop(healthy);
    recorder.ports.lock().unwrap().clear();

    // The interface can disappear while fetching credentials or staggering candidates.
    iface_tx.send_replace(None);
    let result = timeout(
        Duration::from_secs(3),
        network.allocate_auxiliary(|_| None, Some(pinned), Some(42)),
    )
    .await?;
    let unexpected = match result {
        Ok(pending) => {
            let details = format!(
                "bound_local_if={:?}, local_if={:?}, socket_local={:?}, recorder_bind_ports={:?}",
                pending.bound_local_if,
                pending.local_if,
                pending.allocation.client.local,
                *recorder.ports.lock().unwrap(),
            );
            drop(pending);
            Some(details)
        }
        Err(_) => None,
    };
    turn_srv.close().await?;
    assert!(
        unexpected.is_none(),
        "a vanished pinned interface must not allocate on the system route: {}",
        unexpected.unwrap_or_default(),
    );
    Ok(())
}

#[tokio::test]
async fn pinned_turn_interface_removal_during_dial_cancels_allocation() -> Result<()> {
    #[derive(Debug)]
    struct RemovingInterface {
        recorder: DialRecorder,
        removed: watch::Sender<Option<Arc<dyn iroh_relay::client::DialInterface>>>,
    }
    impl iroh_relay::client::DialInterface for RemovingInterface {
        fn resolver(&self) -> &iroh::dns::DnsResolver {
            &self.recorder.dns
        }
        fn bind(&self, _: &socket2::Socket, destination: SocketAddr) -> std::io::Result<()> {
            self.recorder.ports.lock().unwrap().push(destination.port());
            self.removed.send_replace(None);
            Ok(())
        }
    }

    let udp = Arc::new(UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await?);
    let turn_port = udp.local_addr()?.port();
    let turn_srv = turn_server(udp, Ipv4Addr::LOCALHOST).await?;
    let network =
        Network::new(Servers::fixture(&[turn_port], None, None).with_fixture_login("device-0"));
    let (iface_tx, iface_rx) = watch::channel(None);
    let interface = Arc::new(RemovingInterface {
        recorder: DialRecorder {
            dns: iroh::dns::DnsResolver::new(),
            ports: Default::default(),
        },
        removed: iface_tx.clone(),
    });
    iface_tx.send_replace(Some(
        interface.clone() as Arc<dyn iroh_relay::client::DialInterface>
    ));
    let result = timeout(
        Duration::from_secs(3),
        network.allocate_auxiliary(
            |_| None,
            Some(iroh_relay::client::InterfaceWatch::new(iface_rx)),
            Some(42),
        ),
    )
    .await?;
    let allocated = result.is_ok();
    drop(result);
    iface_tx.send_replace(None);
    turn_srv.close().await?;
    assert_eq!(*interface.recorder.ports.lock().unwrap(), vec![turn_port]);
    assert!(
        !allocated,
        "removing the pinned interface inside bind() must cancel the allocation"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn auxiliary_turn_allocates_on_secondary_interface_alongside_primary_turn() -> Result<()> {
    let mut cfg = IrohConfig::default();
    cfg.relay = Some(RelayConfig::new((Ipv4Addr::LOCALHOST, 0)));
    let relay = IrohRelay::spawn(cfg).await?;
    let relay_url: RelayUrl = format!("http://{}", relay.http_addr().unwrap()).parse()?;

    let udp = Arc::new(UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await?);
    let turn_port = udp.local_addr()?.port();
    let turn_srv = turn_server(udp, Ipv4Addr::LOCALHOST).await?;

    let mut servers_a = Servers::fixture(&[turn_port], None, None).with_fixture_login("device-0");
    servers_a.routes =
        crate::gateway::egress::Routes::with_networks(vec![crate::gateway::egress::Network {
            id: 7,
            addresses: vec![Ipv4Addr::LOCALHOST.into()],
            dns: vec![],
            transport: Default::default(),
            default: true,
        }]);
    let net_a = Network::new(servers_a);
    let net_b =
        Network::new(Servers::fixture(&[turn_port], None, None).with_fixture_login("device-1"));

    let a = Endpoint::builder(presets::Minimal)
        .clear_ip_transports()
        .relay_mode(RelayMode::custom([relay_url.clone()]))
        .add_custom_transport(Arc::new(net_a.clone()))
        .bind()
        .await?;
    let b = Endpoint::builder(presets::Minimal)
        .clear_ip_transports()
        .relay_mode(RelayMode::custom([relay_url.clone()]))
        .add_custom_transport(Arc::new(net_b.clone()))
        .bind()
        .await?;
    timeout(Duration::from_secs(8), async {
        tokio::join!(a.online(), b.online())
    })
    .await?;

    #[derive(Debug)]
    struct AcceptAux(Mutex<Option<oneshot::Sender<iroh::endpoint::Connection>>>);
    impl iroh::protocol::ProtocolHandler for AcceptAux {
        async fn accept(
            &self,
            conn: iroh::endpoint::Connection,
        ) -> Result<(), iroh::protocol::AcceptError> {
            if let Some(tx) = self.0.lock().unwrap().take() {
                let _ = tx.send(conn);
            }
            Ok(())
        }
    }

    let aux_alpn = b"paxri/test-aux-turn";
    let (aux_tx, aux_rx) = oneshot::channel();
    let (pa, _rx_a, ra) = paired(&a, &b, net_a.clone(), Default::default())?;
    let config_b = paxri_config::parse(&format!(
        "version=1\n[peers.peer]\nendpoint_id=\"{}\"",
        a.id()
    ))
    .map_err(anyhow::Error::msg)?;
    let (inc_b_tx, mut rx_b) = mpsc::channel(8);
    let pb = Arc::new(Connections::new(
        b.clone(),
        watch::channel(Arc::new(config_b)).1,
        inc_b_tx,
        mpsc::channel(8).0,
        DeviceInfo {
            platform: DevicePlatform::Linux,
            capabilities: DeviceCapabilities {
                turn_paths: true,
                turn_issuer: false,
                turn_local: true,
                ..Default::default()
            },
            device_name: None,
        },
        Some(net_b.clone()),
        None,
        None,
        Default::default(),
        false,
        watch::channel(Vec::new()).1,
        Default::default(),
        Default::default(),
    ));
    let rb = Router::builder(b.clone())
        .accept(PROTOCOL, pb.clone())
        .accept(aux_alpn, AcceptAux(Mutex::new(Some(aux_tx))))
        .spawn();

    // 1. Primary session upgrades onto TURN.
    let session_a = pa.get(&a, b.addr()).await?;
    let session_b = pb.get(&b, a.addr()).await?;
    wait_path(&session_a, PathKind::Turn, Duration::from_secs(12)).await?;
    wait_path(&session_b, PathKind::Turn, Duration::from_secs(12)).await?;
    let primary_remote = session_a
        .quic_connection()
        .paths()
        .iter()
        .find(|p| p.is_selected())
        .context("primary TURN path")?
        .remote_addr()
        .clone();

    let mut primary_tx = session_a.open(StreamKind::Terminal).await?;
    primary_tx.write_u8(11).await?;
    let mut primary_rx = timeout(Duration::from_secs(5), rx_b.recv())
        .await?
        .context("missing primary stream")?
        .stream;
    assert_eq!(primary_rx.read_u8().await?, 11);

    // 2. Allocate a second TURN path on the SAME TURN server bound to a simulated secondary
    //    interface (via DialRecorder + local_if = Some(42)) alongside the live primary TURN.
    let recorder = Arc::new(DialRecorder {
        dns: iroh::dns::DnsResolver::new(),
        ports: Default::default(),
    });
    let (_iface_tx, iface_rx) = watch::channel(Some(
        recorder.clone() as Arc<dyn iroh_relay::client::DialInterface>
    ));
    let alt_watch = iroh_relay::client::InterfaceWatch::new(iface_rx);

    let (pending_a, pending_b) = tokio::try_join!(
        net_a.allocate_auxiliary(|_| None, None, None),
        net_b.allocate_auxiliary(|_| None, Some(alt_watch), Some(42)),
    )?;
    let cand_a = pending_a.candidate();
    let cand_b = pending_b.candidate();

    // Open a separate auxiliary QUIC connection and activate AuxTurn on both sides.
    let (aux_conn_a, aux_conn_b) = tokio::try_join!(
        async { Ok::<_, anyhow::Error>(a.connect(b.addr(), aux_alpn).await?) },
        async { Ok::<_, anyhow::Error>(timeout(Duration::from_secs(8), aux_rx).await??) }
    )?;
    let (aux_turn_a, aux_turn_b) = tokio::try_join!(
        net_a.activate_auxiliary(pending_a, cand_b, a.clone(), aux_conn_a.clone()),
        net_b.activate_auxiliary(pending_b, cand_a, b.clone(), aux_conn_b.clone()),
    )?;

    assert!(
        recorder.ports.lock().unwrap().contains(&turn_port),
        "secondary TURN socket must bind through the secondary interface override"
    );
    // The single-interface peer reports its actual route without claiming a secondary binding.
    assert_eq!(aux_turn_a.local_if, Some(7));
    assert_eq!(aux_turn_a.bound_local_if, None);
    assert_eq!(net_a.local_interface(b.id(), &aux_turn_a.addr), Some(7));
    assert_eq!(aux_turn_b.local_if, Some(42));
    assert_eq!(aux_turn_b.bound_local_if, Some(42));
    assert_eq!(net_b.local_interface(a.id(), &aux_turn_b.addr), Some(42));
    let aux_target_a = TransportAddr::Custom(aux_turn_a.addr.clone());
    assert_ne!(
        aux_target_a, primary_remote,
        "AuxTURN must use a distinct remote allocation"
    );

    assert!(
        a.prefer_connection_path(&aux_conn_a, aux_target_a.clone())
            .await
    );
    timeout(Duration::from_secs(8), async {
        let mut updates = std::pin::pin!(aux_conn_a.paths_stream());
        while let Some(paths) = updates.next().await {
            if paths
                .iter()
                .any(|p| p.is_selected() && p.remote_addr() == &aux_target_a)
            {
                return Ok::<_, anyhow::Error>(());
            }
        }
        anyhow::bail!("auxiliary connection closed")
    })
    .await??;

    // 3. Concurrent bidirectional traffic flows over BOTH auxiliary TURN and primary TURN.
    let (mut aux_tx_stream, _aux_rx_stream) = aux_conn_a.open_bi().await?;
    aux_tx_stream.write_all(b"aux-turn-ok").await?;
    let (_b_tx, mut b_rx) = timeout(Duration::from_secs(5), aux_conn_b.accept_bi()).await??;
    let mut buf = [0u8; 11];
    b_rx.read_exact(&mut buf).await?;
    assert_eq!(&buf, b"aux-turn-ok");

    // 4. Retiring AuxTurn tears down the auxiliary allocation without affecting primary TURN.
    drop(aux_turn_a);
    drop(aux_turn_b);
    aux_conn_a.close(0u32.into(), b"done");
    aux_conn_b.close(0u32.into(), b"done");
    primary_tx.write_u8(22).await?;
    assert_eq!(primary_rx.read_u8().await?, 22);
    assert_eq!(session_a.status().path, PathKind::Turn);

    tokio::try_join!(ra.shutdown(), rb.shutdown())?;
    relay.shutdown().await?;
    turn_srv.close().await?;
    Ok(())
}
