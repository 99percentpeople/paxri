use super::*;

#[tokio::test]
async fn compares_each_destination_and_reverts_to_a_faster_system_route() {
    let routes = Routes(Some(Default::default()));
    let network = Network {
        id: 7,
        addresses: vec!["192.0.2.7".parse().unwrap()],
        dns: vec![],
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
    let routes = Routes(Some(Default::default()));
    let network = Network {
        id: 9,
        addresses: vec!["192.0.2.9".parse().unwrap()],
        dns: vec![],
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
