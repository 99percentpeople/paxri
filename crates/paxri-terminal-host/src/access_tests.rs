//! Exercise the Android grant policy with a real Unix PTY and an in-process peer stream.
use super::*;
use paxri_core::StreamRequest;
use paxri_native::{gateway, identity};
use tokio::io::{DuplexStream, duplex};

#[derive(Clone)]
struct Peer(String);

impl PeerSession for Peer {
    type Stream = DuplexStream;

    fn peer_id(&self) -> String { self.0.clone() }

    async fn open(&self, _: impl Into<StreamRequest> + Send) -> Result<Self::Stream> {
        bail!("Unexpected reverse stream")
    }
}

async fn remote(host: &Arc<Registry>, peer: &Peer, action: Request) -> Result<(DuplexStream, Vec<Key>)> {
    let (client, server) = duplex(8192);
    let host = host.clone();
    let peer = peer.clone();
    tokio::spawn(async move {
        let _ = host.remote(peer, Arc::new(Semaphore::new(1)), server).await;
    });
    protocol::exchange(client, action).await
}

#[tokio::test]
async fn revoking_android_access_ends_only_the_remote_shell() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let profile = dir.path().join("config.toml");
    let peer = Peer(identity::init(&dir.path().join("peer.key"))?.public().to_string());
    let key = identity::init(&dir.path().join("device.key"))?;
    let text = format!("version=1\n[peers.laptop]\nendpoint_id='{}'\n", peer.0);
    std::fs::write(&profile, text)?;
    let config = || paxri_config::file::read_config(&profile);
    let (transport, router, _) = gateway::start(
        key, &profile, Arc::new(config()?), true, Default::default(),
        mpsc::channel(1).0, mpsc::channel(1).0, mpsc::channel(1).0,
    ).await?;
    let transport = Arc::new(transport);
    let slots = Arc::new(Semaphore::new(2));
    let launches = Arc::new(Mutex::new(Vec::new()));
    let seen = launches.clone();
    let host = Arc::new(Registry::new(
        transport.clone(), slots.clone(), Config::allows_android_shell,
        move |_, _, shell| {
            seen.lock().unwrap().push(shell);
            async { Ok(CommandBuilder::new("/bin/sh")) }
        },
    ));
    let key = Key::new(1)?;
    let create = Request::Create(key, Size { rows: 24, cols: 80 });
    let (local, _) = host.local(create.clone()).await?;
    assert!(remote(&host, &peer, create.clone()).await.unwrap_err().is::<protocol::Rejected>());
    let selected = Request::CreateShell(key, Size { rows: 24, cols: 80 }, "Work".into(), Forwards::default());
    for action in [Request::ListShells, selected.clone()] {
        assert!(remote(&host, &peer, action).await.unwrap_err().is::<protocol::Rejected>());
    }
    host.shells.send_modify(|s| {
        s.0 = Shell::Bash;
        s.1.insert("Work".into(), "/bin/sh".into());
    });
    let size = Size { rows: 24, cols: 80 };
    let forwards = Forwards {
        x11: Some(protocol::X11Forward {
            listener: [1; 16], cookie: protocol::Cookie([2; 16]), screen: 0,
        }),
        agent: Some([3; 16]),
    };
    let forwarded = Request::CreateShell(key, size, "Work".into(), forwards);
    assert!(remote(&host, &peer, forwarded.clone()).await.is_err());
    assert!(host.local(forwarded.clone()).await.is_err());
    let allow_shell = |forwarding| -> Result<()> {
        let mut allowed = config()?;
        allowed.permissions.android_shell = true;
        allowed.permissions.port_forwarding = forwarding;
        transport.update_config(Arc::new(allowed));
        Ok(())
    };
    allow_shell(false)?;
    let denied = remote(&host, &peer, forwarded.clone()).await.unwrap_err();
    assert!(denied.to_string().contains("Port forwarding denied"));
    assert_eq!(*launches.lock().unwrap(), [Shell::Default]);
    allow_shell(true)?;
    let (mut stream, _) = remote(&host, &peer, forwarded).await?;
    protocol::read_history(&mut stream).await?;
    drop(stream);
    let (mut resumed, _) = remote(&host, &peer, Request::AttachForwarded(key, size, forwards)).await?;
    protocol::read_history(&mut resumed).await?;
    allow_shell(false)?;
    let slot = timeout(Duration::from_secs(3), slots.acquire()).await??;
    assert!(remote(&host, &peer, Request::List).await?.1.is_empty());
    assert_eq!(host.local(Request::List).await?.1, [key]);
    drop(slot);
    let (mut stream, _) = remote(&host, &peer, selected).await?;
    protocol::read_history(&mut stream).await?;
    assert_eq!(remote(&host, &peer, Request::List).await?.1, [key]);
    drop(stream);
    assert_eq!(host.shells.borrow().0, Shell::Bash);
    host.shells.send_modify(|s| s.1.clear());
    let (reattached, _) = remote(&host, &peer, Request::Attach(key, Size { rows: 25, cols: 80 })).await?;
    assert_eq!(*launches.lock().unwrap(), [Shell::Default, Shell::Custom("/bin/sh".into()), Shell::Custom("/bin/sh".into())]);
    drop(reattached);
    assert_eq!(slots.available_permits(), 0);
    transport.update_config(Arc::new(config()?));
    let slot = timeout(Duration::from_secs(3), slots.acquire()).await??;
    assert_eq!(host.local(Request::List).await?.1, [key]);
    assert!(remote(&host, &peer, Request::List).await.unwrap_err().is::<protocol::Rejected>());
    drop(slot);
    host.shutdown();
    let _all = timeout(Duration::from_secs(3), slots.acquire_many(2)).await??;
    drop(local);
    router.shutdown().await?;
    Ok(())
}
