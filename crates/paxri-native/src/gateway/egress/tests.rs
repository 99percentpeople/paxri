use super::*;

#[tokio::test]
async fn independent_node_probes_do_not_enable_primary_bypass() {
    let routes = Routes { state: Some(Arc::new(Mutex::new(State {
        probe_only: true,
        ..Default::default()
    }))), ..Default::default() };
    let networks = vec![
        Network { id: 20, addresses: vec!["192.0.2.20".parse().unwrap()], dns: vec![], transport: NetworkTransport::Wifi, default: true },
        Network { id: 19, addresses: vec!["192.0.2.19".parse().unwrap()], dns: vec![], transport: NetworkTransport::Ethernet, default: false },
    ];
    routes.replace(networks.clone());
    let wifi = routes.candidates().into_iter().find(|r| r.network.id == 20).unwrap();
    let ethernet = routes.candidates().into_iter().find(|r| r.network.id == 19).unwrap();
    let udp: Url = "turn:turn.test:3478?transport=udp".parse().unwrap();
    let tls: Url = "turns:turn.test:443?transport=tcp".parse().unwrap();
    let probe = |url: &Url| {
        let routes = routes.clone();
        let url = url.clone();
        let udp = udp.clone();
        async move {
            routes.measure(&url, |watch| {
                let physical = routes.physical_for_watch(watch);
                std::future::ready(match physical {
                    None => Some(Duration::from_millis(40)),
                    Some(r) if r.network.id == 19 && url == udp => None,
                    Some(_) => Some(Duration::from_millis(10)),
                })
            }).await
        }
    };
    assert_eq!(probe(&udp).await, Some(Duration::from_millis(40)));
    assert_eq!(probe(&tls).await, Some(Duration::from_millis(40)));
    assert_eq!(wifi.node_reachability(&udp), Reachability::Unknown);
    assert_eq!(wifi.node_reachability(&tls), Reachability::Unknown);
    #[cfg(not(target_os = "android"))]
    {
        assert_eq!(ethernet.node_reachability(&udp), Reachability::Failed);
        assert_eq!(ethernet.node_reachability(&tls), Reachability::Reachable(Some(Duration::from_millis(10))));
    }
    #[cfg(target_os = "android")]
    assert_eq!(ethernet.node_reachability(&tls), Reachability::Unknown);
    // The faster secondary must not change the system-only primary selection.
    assert!(routes.selected(&tls).current().is_none());
    assert_eq!(routes.selected_interface_id(&tls), None);
    wifi.record_node(udp.clone(), Reachability::Reachable(Some(Duration::from_millis(9))));
    ethernet.record_node(tls.clone(), Reachability::Reachable(None));
    ethernet.record_node(udp.clone(), Reachability::Failed);
    let mut candidates = vec![udp.clone(), tls.clone()];
    candidates.sort_by_cached_key(|url| ethernet.node_reachability(url).rank());
    assert_eq!(candidates, vec![tls.clone(), udp.clone()]);
    candidates.sort_by_cached_key(|url| wifi.node_reachability(url).rank());
    assert_eq!(candidates, vec![udp.clone(), tls.clone()]);
    // Changing the default role preserves binding-scoped evidence.
    let mut next = networks;
    next[0].default = false;
    next[1].default = true;
    routes.replace(next.clone());
    let current = routes.candidates().into_iter().find(|r| r.network.id == 19).unwrap();
    assert!(current.shares_binding(&ethernet));
    assert_eq!(current.node_reachability(&udp), Reachability::Failed);
    // Replacing the address or DNS invalidates the old binding and its observations.
    next[1].dns = vec!["192.0.2.53".parse().unwrap()];
    routes.replace(next);
    let current = routes.candidates().into_iter().find(|r| r.network.id == 19).unwrap();
    assert!(!current.shares_binding(&ethernet));
    assert_eq!(current.node_reachability(&udp), Reachability::Unknown);
    assert_eq!(current.node_reachability(&tls), Reachability::Unknown);
}

#[tokio::test(start_paused = true)]
async fn direct_failure_is_scoped_to_binding_peer_and_exact_candidate() {
    let network = |id| Network { id, addresses: vec!["192.0.2.1".parse().unwrap()], dns: vec![], transport: NetworkTransport::Ethernet, default: id == 1 };
    let routes = Routes::with_networks(vec![network(1), network(2)]);
    let first = routes.candidates()[0].clone();
    let second = routes.candidates()[1].clone();
    let peer = iroh::SecretKey::generate().public();
    let other = iroh::SecretKey::generate().public();
    let addr = TransportAddr::Ip("198.51.100.7:1234".parse().unwrap());
    let changed = TransportAddr::Ip("198.51.100.7:1235".parse().unwrap());
    first.record_direct(peer, addr.clone(), Reachability::Failed);
    assert_eq!(first.direct_reachability(peer, &addr), Reachability::Failed);
    assert_eq!(second.direct_reachability(peer, &addr), Reachability::Unknown);
    assert_eq!(first.direct_reachability(other, &addr), Reachability::Unknown);
    assert_eq!(first.direct_reachability(peer, &changed), Reachability::Unknown);
    tokio::time::advance(Duration::from_secs(60)).await;
    assert_eq!(first.direct_reachability(peer, &addr), Reachability::Unknown);
}

#[cfg(not(target_os = "android"))]
mod bound_dns {
    use super::*;
    use socket2::Type;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[derive(Debug, Default)]
    struct RecordingBinder {
        calls: Mutex<Vec<(Type, SocketAddr)>>,
        reject: bool,
    }

    impl SocketBinder for RecordingBinder {
        fn bind(&self, socket: &socket2::Socket, destination: SocketAddr) -> io::Result<()> {
            self.calls.lock().unwrap().push((socket.r#type()?, destination));
            if self.reject {
                return Err(io::Error::new(io::ErrorKind::PermissionDenied, "test binding rejected"));
            }
            Ok(())
        }
    }

    // Minimal fixture response: preserve the question and ID, omit the query's
    // EDNS record, and optionally force TCP by returning a truncated answer.
    fn answer(query: &[u8], truncated: bool) -> Vec<u8> {
        let mut end = 12;
        while query[end] != 0 {
            end += usize::from(query[end]) + 1;
        }
        end += 5;
        let mut response = query[..2].to_vec();
        response.extend_from_slice(&[
            if truncated { 0x83 } else { 0x81 }, 0x80,
            0, 1, 0, if truncated { 0 } else { 1 }, 0, 0, 0, 0,
        ]);
        response.extend_from_slice(&query[12..end]);
        if !truncated {
            response.extend_from_slice(&[0xc0, 0x0c, 0, 1, 0, 1, 0, 0, 0, 60, 0, 4, 192, 0, 2, 42]);
        }
        response
    }

    #[tokio::test]
    async fn dns_binding_covers_udp_tcp_fallback_and_reset() {
        let tcp = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = tcp.local_addr().unwrap();
        let udp = tokio::net::UdpSocket::bind(addr).await.unwrap();
        let server = tokio::spawn(async move {
            for _ in 0..2 {
                let mut buf = [0; 4096];
                let (len, peer) = udp.recv_from(&mut buf).await.unwrap();
                udp.send_to(&answer(&buf[..len], true), peer).await.unwrap();
                let (mut stream, _) = tcp.accept().await.unwrap();
                let len = stream.read_u16().await.unwrap() as usize;
                let mut query = vec![0; len];
                stream.read_exact(&mut query).await.unwrap();
                let response = answer(&query, false);
                stream.write_u16(response.len() as u16).await.unwrap();
                stream.write_all(&response).await.unwrap();
            }
        });
        let binder = Arc::new(RecordingBinder::default());
        let resolver = DnsResolver::builder()
            .with_fallback_mode(FallbackMode::Never)
            .add_nameserver_config(NameserverConfig::udp(addr.ip()).with_port(addr.port()))
            .with_socket_binder(binder.clone())
            .build();
        for host in ["first.paxri.test.", "second.paxri.test."] {
            let ips = resolver.lookup_ipv4(host, Duration::from_secs(3)).await.unwrap().collect::<Vec<_>>();
            assert_eq!(ips, vec!["192.0.2.42".parse::<IpAddr>().unwrap()]);
            resolver.reset();
        }
        tokio::time::timeout(Duration::from_secs(3), server).await.unwrap().unwrap();
        let calls = binder.calls.lock().unwrap();
        assert!(calls.iter().all(|(_, destination)| *destination == addr));
        assert!(calls.iter().filter(|(kind, _)| *kind == Type::DGRAM).count() >= 2);
        assert!(calls.iter().filter(|(kind, _)| *kind == Type::STREAM).count() >= 2);
    }

    #[tokio::test]
    async fn dns_binding_failure_never_sends_on_an_unbound_socket() {
        let udp = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let addr = udp.local_addr().unwrap();
        let tcp = tokio::net::TcpListener::bind(addr).await.unwrap();
        let binder = Arc::new(RecordingBinder { reject: true, ..Default::default() });
        let resolver = DnsResolver::builder()
            .with_fallback_mode(FallbackMode::Never)
            .add_nameserver_config(NameserverConfig::udp(addr.ip()).with_port(addr.port()))
            .with_socket_binder(binder.clone())
            .build();
        assert!(resolver.lookup_ipv4("blocked.paxri.test.", Duration::from_secs(2)).await.is_err());
        let mut buf = [0; 512];
        assert!(tokio::time::timeout(Duration::from_millis(50), udp.recv_from(&mut buf)).await.is_err());
        assert!(tokio::time::timeout(Duration::from_millis(50), tcp.accept()).await.is_err());
        assert!(!binder.calls.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn default_role_change_preserves_pinned_physical_carrier() {
    use futures_util::FutureExt;

    let mut networks = vec![
        Network {
            id: 7,
            addresses: vec!["192.0.2.7".parse().unwrap()],
            dns: vec![],
            transport: NetworkTransport::Wifi,
            default: true,
        },
        Network {
            id: 8,
            addresses: vec!["192.0.2.8".parse().unwrap()],
            dns: vec![],
            transport: NetworkTransport::Cellular,
            default: false,
        },
    ];
    let routes = Routes::with_networks(networks.clone());
    let mut cellular = routes.watch_interface(8).expect("cellular interface");
    let cellular_binding = cellular.current().expect("cellular binding");
    let relay: Url = "https://relay.test".parse().unwrap();
    routes
        .measure(&relay, |mut route| {
            let fastest = route
                .current()
                .is_some_and(|binding| Arc::ptr_eq(&binding, &cellular_binding));
            std::future::ready(Some(Duration::from_millis(if fastest { 1 } else { 100 })))
        })
        .await;
    let mut selected = routes.selected(&relay);
    assert!(selected.current().is_some());
    assert_eq!(routes.selected_interface_id(&relay), Some(8));

    // Default-role changes must update discovery without invalidating an already
    // bound socket. This lets existing auxiliary streams drain after convergence.
    networks[0].default = false;
    networks[1].default = true;
    assert!(routes.replace(networks.clone()));
    assert_eq!(routes.default_interface_id(), Some(8));
    assert_eq!(routes.selected_interface_id(&relay), Some(8));
    assert!(
        cellular.changed().now_or_never().is_none(),
        "default-role metadata alone must not terminate a live pinned auxiliary carrier"
    );
    assert!(selected.changed().now_or_never().is_none());

    // Transport labels can also be refined without changing socket binding.
    networks[1].transport = NetworkTransport::Other;
    assert!(routes.replace(networks));
    assert!(cellular.changed().now_or_never().is_none());
    assert!(selected.changed().now_or_never().is_none());
    let current = routes.candidates().into_iter().find(|n| n.network.id == 8).unwrap();
    assert!(current.network.default);
    assert_eq!(current.network.transport, NetworkTransport::Other);
}

#[tokio::test]
async fn pinned_physical_carrier_observes_address_dns_and_removal_changes() {
    use futures_util::FutureExt;

    let mut network = Network {
        id: 8,
        addresses: vec!["192.0.2.8".parse().unwrap()],
        dns: vec![],
        transport: NetworkTransport::Cellular,
        default: false,
    };
    let routes = Routes::with_networks(vec![network.clone()]);
    let mut pinned = routes.watch_interface(8).expect("cellular interface");
    assert!(pinned.current().is_some());

    network.addresses = vec!["192.0.2.9".parse().unwrap()];
    routes.replace(vec![network.clone()]);
    assert!(pinned.changed().now_or_never().is_some());
    assert!(pinned.current().is_some());

    network.dns = vec!["192.0.2.53".parse().unwrap()];
    routes.replace(vec![network]);
    assert!(pinned.changed().now_or_never().is_some());
    assert!(pinned.current().is_some());

    routes.replace(vec![]);
    assert!(pinned.changed().now_or_never().is_some());
    assert!(pinned.current().is_none());
}

#[tokio::test]
async fn secondary_candidates_require_a_known_primary_without_bypass() {
    let mut networks = vec![
        Network {
            id: 7,
            addresses: vec!["192.0.2.7".parse().unwrap()],
            dns: vec![],
            transport: NetworkTransport::Wifi,
            default: false,
        },
        Network {
            id: 8,
            addresses: vec!["192.0.2.8".parse().unwrap()],
            dns: vec![],
            transport: NetworkTransport::Cellular,
            default: false,
        },
    ];
    let routes = Routes::with_networks(networks.clone());
    let ids = |primary, bypass| {
        routes
            .secondary_candidates(primary, bypass)
            .iter()
            .map(|interface| interface.network.id)
            .collect::<Vec<_>>()
    };
    // VPN as the system default leaves both physical interfaces unmarked. Neither is
    // safe to assume secondary until the connection identifies its primary interface.
    assert!(ids(None, false).is_empty());
    assert_eq!(ids(Some(7), false), vec![8]);
    assert_eq!(ids(None, true), vec![7, 8]);
    assert_eq!(ids(Some(7), true), vec![8]);

    networks[0].default = true;
    routes.replace(networks);
    assert_eq!(ids(None, false), vec![8]);
}

#[tokio::test]
async fn compares_each_destination_and_reverts_to_a_faster_system_route() {
    let routes = Routes { state: Some(Default::default()), ..Default::default() };
    let network = Network {
        id: 7,
        addresses: vec!["192.0.2.7".parse().unwrap()],
        dns: vec![],
        transport: Default::default(),
        default: false,
    };
    routes.replace(vec![network.clone()]);
    let relay: Url = "https://relay.test".parse().unwrap();
    let turn: Url = "turn:turn.test:3478".parse().unwrap();
    let compare = |url: Url, system: Option<u64>, direct: Option<u64>| {
        let routes = routes.clone();
        async move {
            routes
                .measure(&url, |mut route| {
                    let ms = if route.current().is_some() {
                        direct
                    } else {
                        system
                    };
                    std::future::ready(ms.map(Duration::from_millis))
                })
                .await
        }
    };
    compare(relay.clone(), Some(75), Some(28)).await;
    compare(turn.clone(), Some(20), Some(65)).await;
    let mut relay_route = routes
        .relay_watch()
        .for_relay(&iroh::RelayUrl::from(relay.clone()));
    assert!(relay_route.current().is_some());
    assert!(routes.selected(&turn).current().is_none());
    assert_eq!(
        compare(relay.clone(), Some(26), Some(28)).await,
        Some(Duration::from_millis(28))
    );
    assert!(relay_route.current().is_some());
    compare(relay.clone(), Some(18), Some(70)).await;
    relay_route.changed().await;
    assert!(relay_route.current().is_none());
    compare(relay.clone(), None, Some(45)).await;
    assert!(relay_route.current().is_some());
    routes.replace(vec![]);
    assert!(relay_route.current().is_none());
    assert_eq!(compare(relay, None, None).await, None);
}

#[tokio::test]
async fn steady_state_egress_ignores_small_jitter_but_switches_on_clear_gain() {
    let routes = Routes { state: Some(Default::default()), ..Default::default() };
    let network = Network {
        id: 9,
        addresses: vec!["192.0.2.9".parse().unwrap()],
        dns: vec![],
        transport: Default::default(),
        default: false,
    };
    routes.replace(vec![network]);
    let turn: Url = "turn:turn.test:443".parse().unwrap();
    let compare = |system: Option<u64>, direct: Option<u64>| {
        let routes = routes.clone();
        let turn = turn.clone();
        async move {
            routes
                .measure(&turn, |mut route| {
                    let ms = if route.current().is_some() {
                        direct
                    } else {
                        system
                    };
                    std::future::ready(ms.map(Duration::from_millis))
                })
                .await
        }
    };
    let mut watch = routes.selected(&turn);
    // Initial selection picks Bypass (40 ms vs 80 ms).
    compare(Some(80), Some(40)).await;
    watch.changed().await;
    assert!(watch.current().is_some());

    // Routine 15 ms jitter (< 20 ms steady-state floor) keeps Bypass without tearing down TURN.
    compare(Some(30), Some(45)).await;
    assert!(watch.current().is_some());
    assert!(
        tokio::time::timeout(Duration::from_millis(20), watch.changed())
            .await
            .is_err()
    );

    // Higher RTT 20 ms difference (<= 25% of 100 ms) also keeps Bypass.
    compare(Some(100), Some(120)).await;
    assert!(watch.current().is_some());

    // A clear advantage (35 ms faster, > max(20 ms, 25%)) switches to System.
    compare(Some(35), Some(70)).await;
    watch.changed().await;
    assert!(watch.current().is_none());
}

/// The two listeners represent the same destination reached via a dedicated proxy
/// or a locally bound socket. The child owns its proxy environment exclusively.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn tcp_proxy_and_bypass_switch_on_measured_round_trips() -> anyhow::Result<()> {
    use anyhow::{Context, ensure};
    use iroh_relay::client::connect_carrier;
    use paxri_core::connection::EgressRoute;
    use tokio::{
        io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
        net::TcpListener,
        time::timeout,
    };
    const CHILD: &str = "PAXRI_EGRESS_FIXTURE_TARGET";

    if let Ok(target) = std::env::var(CHILD) {
        let target: Url = target.parse()?;
        let routes = Routes::with_networks(vec![Network {
            id: std::fs::read_to_string("/sys/class/net/lo/ifindex")?
                .trim()
                .parse()?,
            addresses: vec!["127.0.0.1".parse()?],
            dns: vec![],
            transport: Default::default(),
            default: false,
        }]);
        let tls = iroh_relay::tls::CaTlsConfig::system()
            .client_config(iroh_relay::tls::default_provider())?;
        let dial = |route| connect_carrier(target.clone(), DnsResolver::new(), tls.clone(), route);
        for (step, (round, expected)) in [
            (0, EgressRoute::System),
            (1, EgressRoute::Bypass),
            (0, EgressRoute::System),
            (1, EgressRoute::Bypass),
        ]
        .into_iter()
        .enumerate()
        {
            if step == 3 {
                routes.replace(vec![]);
            }
            routes
                .measure(&target, |route| {
                    let connect = dial(route);
                    async move {
                        let (mut stream, _, _) = connect.await.ok()?;
                        let start = std::time::Instant::now();
                        stream.write_u8(round).await.ok()?;
                        stream.read_u8().await.ok()?;
                        Some(start.elapsed())
                    }
                })
                .await
                .context("no reachable route")?;
            let rtts = routes.rtts(&target).unwrap();
            eprintln!(
                "system={:?} ms bypass={:?} ms selected={:?}",
                rtts.system_ms, rtts.bypass_ms, rtts.selected
            );
            ensure!(rtts.selected == Some(expected));
            let (mut stream, _, _) = dial(routes.selected(&target)).await?;
            stream.write_u8(round).await?;
            ensure!(
                stream.read_u8().await? == u8::from(expected == EgressRoute::System),
                "actual data dial did not use the measured winner"
            );
        }
        return Ok(());
    }

    async fn serve(listener: TcpListener, proxy: bool) -> anyhow::Result<()> {
        loop {
            let (tcp, _) = listener.accept().await?;
            tokio::spawn(async move {
                let mut tcp = BufReader::new(tcp);
                if proxy {
                    let mut line = String::new();
                    tcp.read_line(&mut line).await?;
                    ensure!(line.starts_with("CONNECT 127.0.0.1:"));
                    loop {
                        line.clear();
                        ensure!(tcp.read_line(&mut line).await? > 0);
                        if line == "\r\n" {
                            break;
                        }
                    }
                    tcp.get_mut()
                        .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                        .await?;
                }
                let round = tcp.read_u8().await?;
                let delay = if (round == 0) == proxy { 12 } else { 85 };
                tokio::time::sleep(Duration::from_millis(delay)).await;
                tcp.get_mut().write_u8(u8::from(proxy)).await?;
                Ok::<_, anyhow::Error>(())
            });
        }
    }
    let target = TcpListener::bind("127.0.0.1:0").await?;
    let proxy = TcpListener::bind("127.0.0.1:0").await?;
    let mut child = tokio::process::Command::new(std::env::current_exe()?);
    child
        .arg("--exact")
        .arg("gateway::egress::tests::tcp_proxy_and_bypass_switch_on_measured_round_trips")
        .arg("--nocapture")
        .env(CHILD, format!("http://{}", target.local_addr()?))
        .env("HTTP_PROXY", format!("http://{}", proxy.local_addr()?))
        .env("NO_PROXY", "")
        .env_remove("no_proxy")
        .env_remove("REQUEST_METHOD")
        .kill_on_drop(true);
    let a = tokio::spawn(serve(target, false));
    let b = tokio::spawn(serve(proxy, true));
    let status = timeout(Duration::from_secs(15), child.status()).await??;
    a.abort();
    b.abort();
    ensure!(status.success(), "isolated route comparison failed");
    Ok(())
}
