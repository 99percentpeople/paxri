use super::*;
use paxri_terminal::{Frame, Size, pty::CommandBuilder};
use std::{fs, os::unix::fs::{PermissionsExt, symlink}};
use tokio::sync::mpsc;

#[test]
fn installed_tools_follow_apk_updates() -> Result<()> {
    let files = tempfile::tempdir()?;
    for version in ["v1", "v2"] {
        let native = files.path().join(version);
        fs::create_dir(&native)?;
        let executable = native.join("libpaxri_cli.so");
        fs::write(&executable, version)?;
        let tools = ShellTools::install(files.path(), &native)?;
        assert_eq!(fs::read_link(tools.bin.join("paxri"))?, executable);
        assert_eq!(fs::metadata(&tools.bin)?.permissions().mode() & 0o077, 0);
        let mut command = CommandBuilder::new("/bin/sh");
        command.env("PATH", "/system/bin");
        tools.configure(&mut command);
        assert_eq!(command.get_env("PAXRI_IPC"), Some(tools.socket.as_os_str()));
        assert_eq!(command.get_env("PATH").unwrap().to_str().unwrap(),
            format!("{}:/system/bin", tools.bin.display()));
    }
    Ok(())
}

#[test]
fn selectors_never_guess_between_two_devices() {
    let first = format!("abcd{}", "1".repeat(60));
    let other = format!("abcd{}", "2".repeat(60));
    let config = paxri_config::parse(&format!(r#"version=1
[peers.{first}]
endpoint_id="{first}"
device_name="desk"
[peers.{other}]
endpoint_id="{other}"
device_name="desk"
"#)).unwrap();
    let resolve = |selector: &str| config.resolve_peer(selector).map(|(id, _)| id.as_str());
    assert!(resolve("desk").is_err());
    assert!(resolve("abcd").is_err());
    assert!(resolve("unknown").is_err());
    assert_eq!(resolve("ABCD1").unwrap(), first);
    assert_eq!(resolve(&other).unwrap(), other);

    let live = [(first.clone(), paxri_config::DeviceInfo {
        device_name: Some("New phone".into()),
        platform: paxri_config::DevicePlatform::Android,
        capabilities: Default::default(),
    })].into();
    assert_eq!(config.resolve_peer_with_info("New phone", &live).unwrap().0, &first);
    assert_eq!(config.resolve_peer_with_info("desk", &live).unwrap().0, &other);
}

#[tokio::test]
async fn private_socket_shares_identity_and_terminal_registry() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let files = dir.path();
    let key = paxri_native::identity::init(&files.join("device.key"))?;
    let id = key.public().to_string();
    let profile = files.join("config.toml");
    fs::write(&profile, "version=1\n")?;
    let config = Arc::new(paxri_config::file::read_config(&profile)?);
    let (transport, router, _) = paxri_native::gateway::start(
        key, &profile, config, true, Default::default(),
        mpsc::channel(1).0, mpsc::channel(1).0, mpsc::channel(1).0,
    ).await?;
    let transport = Arc::new(transport);
    let cli = std::env::var_os("PAXRI_TEST_CLI");
    symlink(cli.as_deref().unwrap_or("/bin/true".as_ref()), files.join("libpaxri_cli.so"))?;
    let tools = ShellTools::install(files, files)?;
    let socket = tools.socket.clone();
    let registry = Arc::new(Registry::new(
        transport.clone(), Arc::new(Semaphore::new(2)), Config::allows_android_shell,
        move |_, _, _| {
            let mut cmd = CommandBuilder::new("/bin/sh");
            tools.configure(&mut cmd);
            async move { Ok(cmd) }
        },
    ));
    let server = listen(&socket, transport.clone(), registry.clone(), || "phone".into()).await?;
    let ipc = paxri_ipc::shared_endpoint(&socket);
    let status = paxri_control::request(&ipc, Command::Status).await?;
    assert_eq!(status.device_id, id);
    assert_eq!(status.display_name(), "phone");
    assert!(status.local_shell);
    // A Termux connection shares the phone identity, but cannot enumerate,
    // open or attach to processes running under the private Android UID.
    let gateway = Gateway {
        transport: transport.clone(), terminals: registry.clone(),
        name: || "phone".into(), slots: Arc::new(Semaphore::new(2)),
    };
    let (mut client, host) = tokio::io::duplex(1024);
    let (reply, result) = tokio::join!(
        paxri_control::handshake::<Status>(&mut client, Command::Status),
        gateway.serve(Box::new(host), Access::Termux),
    );
    result?;
    let reply = reply?;
    assert_eq!(reply.device_id, id);
    assert!(!reply.local_shell);
    let (mut client, host) = tokio::io::duplex(1024);
    let (reply, result) = tokio::join!(
        paxri_control::handshake::<Vec<Key>>(&mut client, Command::LocalTerminal { action: Request::List }),
        gateway.serve(Box::new(host), Access::Termux),
    );
    result?;
    assert!(reply.unwrap_err().to_string().contains("paxri shell DEVICE"));
    assert!(paxri_control::shutdown(&ipc).await.is_err());
    assert!(paxri_control::peer_status(&ipc, "unpaired", false).await.is_err());
    assert!(paxri_control::request(&ipc, Command::ListForwards).await?.peer_forwards.is_some());
    let key = Key::new(1)?;
    let size = Size { rows: 24, cols: 80 };
    let inventory = paxri_control::list_shells(&ipc, None).await?;
    assert!(inventory.iter().any(|s| s.selector == "default" && s.selected));
    let action = Request::CreateShell(key, size, "/bin/sh".into(), Default::default());
    let (mut stream, _) = paxri_control::local_terminal(&ipc, action).await?;
    managed::read_history(&mut stream).await?;
    let (_, keys) = registry.local(Request::List).await?;
    assert_eq!(keys, [key]);
    let command = if cli.is_some() { "paxri status --json" } else { "command -v paxri" };
    let output = execute(&mut stream, command).await?;
    assert!(output.contains(if cli.is_some() { &id } else { "/cli/bin/paxri" }), "{output}");
    server.abort();
    let _ = server.await;
    let restarted = listen(&socket, transport, registry.clone(), || "phone".into()).await?;
    assert_eq!(paxri_control::request(&ipc, Command::Status).await?.device_id, id);
    restarted.abort();
    registry.shutdown();
    router.shutdown().await?;
    Ok(())
}

// Exercise the actual CLI, a separately running desktop gateway and the embedded
// listener over direct authenticated sessions. Requires the two native binaries.
#[tokio::test]
#[ignore = "set PAXRI_TEST_CLI to the absolute path of the built paxri binary"]
async fn paired_cli() -> Result<()> {
    use anyhow::Context;
    use tokio::process::Command as Process;
    use paxri_core::StreamKind;
    let cli = std::path::PathBuf::from(std::env::var_os("PAXRI_TEST_CLI").context("PAXRI_TEST_CLI")?);
    let dir = tempfile::tempdir()?;
    let files = dir.path();
    let phone_key = paxri_native::identity::init(&files.join("phone.key"))?;
    let phone_id = phone_key.public().to_string();
    let desktop_key = files.join("desktop.key");
    let desktop_id = paxri_native::identity::init(&desktop_key)?.public().to_string();
    let desktop_cfg = files.join("desktop.toml");
    let desktop_sock = files.join("desktop/gateway.sock");
    fs::write(&desktop_cfg, format!("version=1\ndevice_name='desk'\n[peers.phone]\nendpoint_id='{phone_id}'\n"))?;
    let mut desktop = Process::new(cli.with_file_name("paxri-gateway"))
        .arg("--no-relay").arg("--config").arg(&desktop_cfg).arg("--key").arg(&desktop_key)
        .arg("--ipc").arg(&desktop_sock).kill_on_drop(true).spawn()?;
    let desktop_ipc = paxri_ipc::shared_endpoint(&desktop_sock);
    let status = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            if let Ok(status) = paxri_control::request(&desktop_ipc, Command::Status).await { break status; }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }).await?;
    let profile = files.join("phone.toml");
    fs::write(&profile, format!("version=1\n[peers.{desktop_id}]\nendpoint_id='{desktop_id}'\ndevice_name='desk'\nticket='{}'\n", status.ticket))?;
    let config = Arc::new(paxri_config::file::read_config(&profile)?);
    let (incoming, mut requests) = mpsc::channel(16);
    let (transport, router, _) = paxri_native::gateway::start(
        phone_key, &profile, config, true,
        paxri_config::DeviceCapabilities { shell: true, exec: true, managed_terminals: true, ..Default::default() },
        mpsc::channel(1).0, incoming, mpsc::channel(1).0,
    ).await?;
    let transport = Arc::new(transport);
    transport.set_device_name("Test phone".into());
    symlink(&cli, files.join("libpaxri_cli.so"))?;
    let tools = ShellTools::install(files, files)?;
    let socket = tools.socket.clone();
    let terminal_slots = Arc::new(Semaphore::new(4));
    let registry = Arc::new(Registry::new(
        transport.clone(), terminal_slots.clone(), Config::allows_android_shell,
        move |_, _, _| {
            let mut cmd = CommandBuilder::new("/bin/sh");
            tools.configure(&mut cmd);
            async move { Ok(cmd) }
        },
    ));
    let server = listen(&socket, transport.clone(), registry.clone(), || "phone".into()).await?;
    let config = transport.subscribe_config();
    let host = registry.clone();
    let inbound = tokio::spawn(async move {
        let slots = Arc::new(Semaphore::new(8));
        while let Some(r) = requests.recv().await {
            let registry = host.clone();
            let slots = slots.clone();
            let cfg = config.clone();
            let terminal_slots = terminal_slots.clone();
            tokio::spawn(async move {
                let id = r.session.peer_id();
                match r.kind {
                    StreamKind::Services => { let _ = paxri_core::serve(cfg, &id, r.stream).await; }
                    StreamKind::ManagedTerminal => { let _ = registry.remote(r.session, slots, r.stream).await; }
                    StreamKind::Command | StreamKind::Pipe => {
                        use paxri_terminal_host::command::{Host, Target};
                        let host = Host {
                            config: cfg, slots: &terminal_slots,
                            permission: Config::allows_android_shell, can_launch: || true,
                        };
                        let _ = host.serve(&id, r.kind, r.stream, |request| async move {
                            let mut builder = CommandBuilder::new("/bin/sh");
                            request.apply(&mut builder);
                            Ok(Target::Local { builder, clear_env: false })
                        }).await;
                    }
                    _ => {}
                }
            });
        }
    });
    let run = async |args: &[&str]| -> Result<Vec<u8>> {
        let output = tokio::time::timeout(Duration::from_secs(40), Process::new(&cli)
            .args(args).current_dir(files).env("PAXRI_IPC", &socket).kill_on_drop(true).output()).await??;
        ensure!(output.status.success(), "{args:?}: {}", String::from_utf8_lossy(&output.stderr));
        Ok(output.stdout)
    };
    run(&["status", "desk", "--check"]).await?;
    run(&["forward", "list"]).await?;
    run(&["shell", "--list", "desk"]).await?;
    let inventory = run(&["shell", "desk", "--list-shells"]).await?;
    assert!(String::from_utf8(inventory)?.contains("default"));
    assert_eq!(run(&["exec", "--pipe", "desk", "--", "printf", "ok"]).await?, b"ok");
    assert_eq!(run(&["exec", &desktop_id[..8], "--", "printf", "pty-ok"]).await?, b"pty-ok");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?.to_string();
    let responder = tokio::spawn(async move {
        use tokio::io::AsyncWriteExt;
        let (mut connection, _) = listener.accept().await?;
        connection.write_all(b"connected").await?;
        connection.shutdown().await
    });
    assert_eq!(run(&["connect", "desk", &address]).await?, b"connected");
    responder.await??;
    let bytes = [0u8, 255, 1, 2, 3, 0].repeat(30000);
    fs::write(files.join("upload"), &bytes)?;
    let remote = format!("desk:{}/remote", files.display());
    run(&["cp", "upload", &remote]).await?;
    run(&["cp", &remote, "download"]).await?;
    assert_eq!(fs::read(files.join("download"))?, bytes);
    let size = Size { rows: 24, cols: 80 };
    let ipc = paxri_ipc::shared_endpoint(&socket);
    let action = Request::CreateShell(Key::new(1)?, size, "sh".into(), Default::default());
    let (mut shell, _) = paxri_control::managed_terminal(&ipc, desktop_id.clone(), action).await?;
    managed::read_history(&mut shell).await?;
    let (_, sessions) = paxri_control::managed_terminal(&ipc, "desk".into(), Request::List).await?;
    assert_eq!(sessions.len(), 1);
    drop(shell);
    let (mut shell, _) = paxri_control::managed_terminal(
        &ipc, "desk".into(), Request::Attach(sessions[0], size),
    ).await?;
    managed::read_history(&mut shell).await?;
    assert!(execute(&mut shell, "printf 'hello-%s' world").await?.contains("hello-world"));
    assert!(paxri_control::open_terminal(&desktop_ipc, "phone".into(), size).await.is_err());
    let detail = paxri_control::peer_status(&desktop_ipc, "Test phone", false).await?;
    assert_eq!(detail.peer, "phone");
    assert_eq!(detail.device_name.as_deref(), Some("Test phone"));
    assert_eq!(detail.device_id, phone_id);
    // Exercise the inbound command path through the paired desktop gateway.
    let phone_exec = async |args: &[&str]| -> Result<std::process::Output> {
        Ok(tokio::time::timeout(Duration::from_secs(10), Process::new(&cli)
            .arg("--ipc").arg(&desktop_sock).arg("exec").args(args)
            .kill_on_drop(true).output()).await??)
    };
    assert!(!phone_exec(&["--pipe", "phone", "--", "true"]).await?.status.success());
    let mut allowed = paxri_config::file::read_config(&profile)?;
    allowed.permissions.android_shell = true;
    transport.update_config(Arc::new(allowed));
    let pty = phone_exec(&["phone", "--", "printf", "%s", "a b"]).await?;
    assert!(pty.status.success(), "{}", String::from_utf8_lossy(&pty.stderr));
    assert_eq!(pty.stdout, b"a b");
    let pipe = phone_exec(&["--pipe", "Test phone", "-c", "printf ok; printf err >&2; exit 17"]).await?;
    assert_eq!(pipe.status.code(), Some(17));
    assert_eq!(pipe.stdout, b"ok");
    assert_eq!(pipe.stderr, b"err");
    // This peer advertises ordinary managed shells but no per-session selection.
    assert!(paxri_control::list_shells(&desktop_ipc, Some("phone".into())).await.is_err());
    let action = Request::CreateShell(Key::new(1)?, size, "sh".into(), Default::default());
    assert!(paxri_control::managed_terminal(&desktop_ipc, "phone".into(), action).await.is_err());
    let mut shell = paxri_control::open_terminal(&desktop_ipc, "phone".into(), size).await?;
    assert!(execute(&mut shell, "paxri status --json").await?.contains(&phone_id));
    server.abort();
    inbound.abort();
    registry.shutdown();
    desktop.kill().await?;
    router.shutdown().await?;
    Ok(())
}

async fn execute(stream: &mut ControlStream, command: &str) -> Result<String> {
    Frame::Data(format!("{command}; exit $?\n").into_bytes()).write(stream).await?;
    tokio::time::timeout(Duration::from_secs(15), async {
        let mut output = Vec::new();
        loop {
            match Frame::read(stream).await? {
                Frame::Data(bytes) => output.extend(bytes),
                Frame::Exit(code) => {
                    ensure!(code == 0, "Shell returned {code}: {}", String::from_utf8_lossy(&output));
                    break Ok(String::from_utf8_lossy(&output).into_owned());
                }
                _ => {}
            }
        }
    }).await?
}
