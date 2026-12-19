use paxri_config::{ListenPorts, TargetPorts, parse, resolve_forward_ports};
use std::net::SocketAddr;

#[test]
fn lists_preserve_mapping_order_and_single_port_wire_format() -> anyhow::Result<()> {
    let listen: ListenPorts = "[::1]:9000， 8000 - 8002,65535".parse()?;
    let target: TargetPorts = "dev-box:50-51,80,443,443".parse()?;
    assert!(listen.check_target(&target).is_ok());
    assert_eq!(
        listen.iter().map(SocketAddr::port).collect::<Vec<_>>(),
        [9000, 8000, 8001, 8002, 65535]
    );
    assert_eq!(
        target.iter().map(String::as_str).collect::<Vec<_>>(),
        [
            "dev-box:50",
            "dev-box:51",
            "dev-box:80",
            "dev-box:443",
            "dev-box:443"
        ]
    );
    assert_eq!(listen.to_string(), "[::1]:9000,8000-8002,65535");
    assert_eq!(
        serde_json::from_str::<ListenPorts>(&serde_json::to_string(&listen)?)?,
        listen
    );
    assert_eq!(
        serde_json::from_str::<TargetPorts>(&serde_json::to_string(&target)?)?,
        target
    );
    assert_eq!(
        serde_json::to_string(&"8080".parse::<ListenPorts>()?)?,
        r#""127.0.0.1:8080""#
    );
    assert_eq!(
        "3000-3001".parse::<TargetPorts>()?.to_string(),
        "127.0.0.1:3000-3001"
    );
    assert_eq!("0".parse::<ListenPorts>()?.to_string(), "127.0.0.1:0");
    assert_eq!(
        "[::1]:80,443".parse::<TargetPorts>()?.to_string(),
        "[::1]:80,443"
    );
    assert_eq!("0.0.0.0:1-256".parse::<ListenPorts>()?.port_count(), 256);
    Ok(())
}

#[test]
fn omitted_side_only_inherits_ports_on_loopback() -> anyhow::Result<()> {
    let resolve =
        |listen, target| resolve_forward_ports(listen, target).map_err(anyhow::Error::msg);
    let (listen, target) = resolve(Some("0.0.0.0:9000，8000-8002".parse()?), None)?;
    assert_eq!(listen.to_string(), "0.0.0.0:9000,8000-8002");
    assert_eq!(target.to_string(), "127.0.0.1:9000,8000-8002");
    for host in ["dev-box", "[::1]", "192.0.2.10"] {
        let explicit = format!("{host}:443,9000-9002");
        let (listen, target) = resolve(None, Some(explicit.parse()?))?;
        assert_eq!(listen.to_string(), "127.0.0.1:443,9000-9002");
        assert_eq!(target.to_string(), explicit);
    }
    let (listen, target) = resolve(Some("8080".parse()?), None)?;
    assert_eq!(listen.to_string(), target.to_string());
    let (listen, target) = resolve(Some("8000-8002".parse()?), Some("3000-3002".parse()?))?;
    assert_eq!(listen.to_string(), "127.0.0.1:8000-8002");
    assert_eq!(target.to_string(), "127.0.0.1:3000-3002");
    assert!(resolve(None, None).is_err());
    assert!(resolve(Some("0".parse()?), None).is_err());
    assert!(resolve(Some("0".parse()?), Some("80".parse()?)).is_ok());
    assert!(resolve(None, Some("80,80".parse()?)).is_err());
    assert!(resolve(Some("80-81".parse()?), Some("80,80".parse()?)).is_ok());
    assert!(resolve(Some("80-81".parse()?), Some("80".parse()?)).is_err());
    Ok(())
}

#[test]
fn invalid_or_ambiguous_groups_are_rejected_before_binding() {
    for bad in [
        "",
        "1,",
        ",2",
        "1,,2",
        "1-",
        "-2",
        "3-1",
        "1-2-3",
        "x",
        "1-65536",
        "1-65535",
        "0,1",
        "0-3",
        "localhost:80,localhost:81",
        "127.0.0.1:1,127.0.0.1:2",
    ] {
        assert!(bad.parse::<ListenPorts>().is_err(), "listen {bad}");
        assert!(bad.parse::<TargetPorts>().is_err(), "target {bad}");
    }
    for bad in ["80,80", "80-83,82", "80-83,83-84", "host:80-81"] {
        assert!(bad.parse::<ListenPorts>().is_err(), "{bad}");
    }
    assert!("0".parse::<TargetPorts>().is_err());
    assert!(paxri_config::forward_target("localhost:80-81").is_err());
    assert!(paxri_config::tcp_target("80,443").is_err());
}

#[test]
fn config_checks_counts_and_all_listening_ports_per_host_and_protocol() {
    let id = "ab".repeat(32);
    let source = format!(
        r#"version = 1
[peers.lab]
endpoint_id = "{id}"
[peers.alias]
endpoint_id = "{id}"
[forwards.group]
peer = "lab"
listen = "127.0.0.1:9000,8000-8002"
target = "3000-3003"
direction = "remote"
[forwards.other]
peer = "alias"
listen = "0.0.0.0:8001"
target = "3001"
direction = "remote"
protocol = "udp"
"#
    );
    assert_eq!(parse(&source).unwrap().forwards.len(), 2);
    let mismatch = parse(&source.replace("3000-3003", "3000-3002")).unwrap_err();
    assert!(mismatch.contains("4 vs 3"), "{mismatch}");
    let both = source.replace("udp", "both");
    let conflict = parse(&both).unwrap_err();
    assert!(conflict.contains("port 8001"), "{conflict}");
    assert!(parse(&both.replacen("remote", "local", 1)).is_ok());
}
