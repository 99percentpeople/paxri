//! Elect one GUI before initializing GPUI. The gateway and CLI have independent lifetimes.
use anyhow::{Context, Result, ensure};
use paxri_config::startup::IpcTransport;
use paxri_control::StreamAcceptor;
use std::{
    io,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::oneshot,
    time::{sleep, timeout},
};
#[cfg(windows)]
use windows_sys::Win32::Foundation::ERROR_PIPE_BUSY;

const MAX_TOKEN: usize = 4096;
const STARTUP: Duration = Duration::from_secs(20);

#[cfg(unix)]
fn address() -> Result<PathBuf> {
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    let runtime = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute());
    #[cfg(not(any(target_os = "linux", target_os = "freebsd")))]
    let runtime: Option<PathBuf> = None;
    let base = runtime
        .or_else(|| std::env::home_dir().map(|home| home.join(".paxri")))
        .context("locate the desktop user's IPC directory")?;
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    let name = {
        // XWayland applications also have DISPLAY. Prefer the backend that GPUI will use.
        let display = match std::env::var_os("WAYLAND_DISPLAY").filter(|v| !v.is_empty()) {
            Some(name) => base.join(name).into_os_string(),
            None => {
                let display = std::env::var("DISPLAY").unwrap_or_default();
                // X screens of the same server belong to the same desktop.
                let server = display
                    .rsplit_once(':')
                    .map(|(host, rest)| {
                        let number = rest.split('.').next().unwrap_or(rest);
                        let host = if matches!(host, "unix" | "unix/") {
                            ""
                        } else {
                            host
                        };
                        format!("{host}:{number}")
                    })
                    .unwrap_or(display);
                server.into()
            }
        };
        let hash = blake3::hash(display.as_encoded_bytes()).to_hex();
        format!("gui-{}.sock", &hash[..20])
    };
    #[cfg(not(any(target_os = "linux", target_os = "freebsd")))]
    let name = "gui.sock";
    Ok(base.join("paxri-desktop").join(name))
}

#[cfg(windows)]
fn address() -> Result<PathBuf> {
    use windows_sys::Win32::System::RemoteDesktop::ProcessIdToSessionId;
    let mut session = 0;
    // The current process exists and the output points to a writable DWORD.
    if unsafe { ProcessIdToSessionId(std::process::id(), &mut session) } == 0 {
        return Err(io::Error::last_os_error().into());
    }
    Ok(format!("paxri-desktop-{session}").into())
}

pub(super) struct Activation {
    token: String,
    complete: oneshot::Sender<bool>,
}

pub(super) async fn start(after_update: bool) -> Result<Option<Box<dyn StreamAcceptor>>> {
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    let token = match gpui::guess_compositor() {
        "Wayland" => std::env::var("XDG_ACTIVATION_TOKEN").unwrap_or_default(),
        "X11" => std::env::var("DESKTOP_STARTUP_ID").unwrap_or_default(),
        _ => String::new(),
    };
    #[cfg(not(any(target_os = "linux", target_os = "freebsd")))]
    let token = String::new();
    let path = address()?;
    if after_update {
        // The previous GUI holds its listener until the new gateway has started.
        return timeout(Duration::from_secs(90), async {
            loop {
                match paxri_ipc::bind_shared(&path, IpcTransport::Socket).await {
                    Ok(listener) => return Ok(Some(listener)),
                    Err(e) if contested(&e) => sleep(Duration::from_millis(100)).await,
                    Err(e) => return Err(e),
                }
            }
        }).await.context("Previous desktop did not exit")?;
    }
    acquire(&path, &token).await
}

fn contested(error: &anyhow::Error) -> bool {
    #[cfg(unix)]
    return matches!(
        error.downcast_ref::<std::fs::TryLockError>(),
        Some(std::fs::TryLockError::WouldBlock)
    );
    #[cfg(windows)]
    return error.downcast_ref::<io::Error>().is_some_and(|e| {
        matches!(
            e.kind(),
            io::ErrorKind::PermissionDenied | io::ErrorKind::AddrInUse
        ) || e.raw_os_error() == Some(ERROR_PIPE_BUSY as i32)
    });
}

fn interrupted_handoff(error: &anyhow::Error) -> bool {
    let Some(error) = error.downcast_ref::<io::Error>() else {
        return false;
    };
    #[cfg(windows)]
    if error.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) {
        return true;
    }
    matches!(
        error.kind(),
        io::ErrorKind::NotFound
            | io::ErrorKind::ConnectionRefused
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::BrokenPipe
            | io::ErrorKind::UnexpectedEof
    )
}

async fn acquire(path: &Path, token: &str) -> Result<Option<Box<dyn StreamAcceptor>>> {
    timeout(STARTUP, async {
        loop {
            let bound = paxri_ipc::bind_shared(path, IpcTransport::Socket).await;
            // Some desktop sandboxes allow connecting to the display but forbid
            // binding AF_UNIX. Keep single-instance activation available there.
            #[cfg(unix)]
            let bound = match bound {
                Err(e) if e.downcast_ref::<io::Error>().is_some_and(|e| matches!(
                    e.kind(), io::ErrorKind::PermissionDenied | io::ErrorKind::Unsupported
                )) => paxri_ipc::bind_shared(path, IpcTransport::Fifo).await,
                other => other,
            };
            match bound {
                Ok(listener) => return Ok(Some(listener)),
                Err(e) if contested(&e) => {}
                Err(e) => return Err(e).context("claim desktop instance"),
            }
            match notify(path, token).await {
                Ok(true) => return Ok(None),
                Ok(false) => {} // The old GUI is closing its last window.
                Err(e) if interrupted_handoff(&e) => {}
                Err(e) => return Err(e).context("contact the running desktop"),
            }
            // The owner may have acquired the file lock before binding, or exited during handoff.
            sleep(Duration::from_millis(35)).await;
        }
    })
    .await
    .context("the running Paxri desktop did not respond")?
}

async fn notify(path: &Path, token: &str) -> Result<bool> {
    let mut socket = paxri_ipc::connect_shared(path).await?;
    let _owner_pid = socket.read_u32().await?;
    #[cfg(windows)]
    unsafe {
        // Transfer the launcher's foreground permission before asking the GUI to activate.
        windows_sys::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow(_owner_pid);
    }
    let token = if token.len() <= MAX_TOKEN {
        token.as_bytes()
    } else {
        &[]
    };
    socket.write_u16(token.len() as u16).await?;
    socket.write_all(token).await?;
    socket.flush().await?;
    Ok(socket.read_u8().await? == 1)
}

async fn receive(socket: &mut (impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin)) -> Result<String> {
    socket.write_u32(std::process::id()).await?;
    socket.flush().await?;
    let len = usize::from(socket.read_u16().await?);
    ensure!(len <= MAX_TOKEN, "desktop activation token is too long");
    let mut bytes = vec![0; len];
    socket.read_exact(&mut bytes).await?;
    Ok(String::from_utf8(bytes)?)
}

pub(super) async fn serve(mut listener: Box<dyn StreamAcceptor>, requests: async_channel::Sender<Activation>) {
    loop {
        let mut socket = match listener.accept_stream().await {
            Ok(Some(socket)) => socket,
            Ok(None) => return,
            Err(error) => {
                eprintln!("accept desktop activation: {error}");
                sleep(Duration::from_millis(250)).await;
                continue;
            }
        };
        let Ok(Ok(token)) = timeout(Duration::from_secs(2), receive(&mut socket)).await else {
            continue;
        };
        let (complete, result) = oneshot::channel();
        if requests.send(Activation { token, complete }).await.is_err() {
            return;
        }
        let activated = result.await.unwrap_or(false);
        let _ = socket.write_u8(u8::from(activated)).await;
        let _ = socket.flush().await;
    }
}

#[derive(Default)]
struct RecentWindows(Vec<gpui::AnyWindowHandle>);
impl gpui::Global for RecentWindows {}

pub(super) fn remember(window: gpui::AnyWindowHandle, cx: &mut gpui::App) {
    let recent = &mut cx.default_global::<RecentWindows>().0;
    recent.retain(|w| *w != window);
    recent.push(window);
}

pub(super) fn activate(token: &str, cx: &mut gpui::App) -> bool {
    let target = cx
        .active_window()
        .or_else(|| cx.try_global::<RecentWindows>()?.0.last().copied())
        .or_else(|| cx.window_stack()?.first().copied())
        .or_else(|| cx.windows().into_iter().next());
    let Some(target) = target else { return false };
    let target = crate::components::Dialog::modal_child(target, cx)
        .map(Into::into)
        .unwrap_or(target);
    cx.activate(true);
    target
        .update(cx, |_, window, _| {
            #[cfg(target_os = "macos")]
            crate::chrome::restore_minimized(window);
            window.activate_window_from_launcher(token);
        })
        .is_ok()
}

pub(super) fn listen(requests: async_channel::Receiver<Activation>, cx: &mut gpui::App) {
    cx.on_window_closed(|cx, closed| {
        cx.default_global::<RecentWindows>()
            .0
            .retain(|w| w.window_id() != closed);
    })
    .detach();
    cx.spawn(async move |cx| {
        while let Ok(request) = requests.recv().await {
            let activated = cx.update(|cx| activate(&request.token, cx));
            let _ = request.complete.send(activated);
        }
    })
    .detach();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn simultaneous_launches_activate_one_owner_and_wait_for_its_window() {
        let dir = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        let path = dir.path().join("desktop/gui.sock");
        #[cfg(windows)]
        let path = PathBuf::from(format!(
            "paxri-gui-test-{}",
            dir.path().file_name().unwrap().to_string_lossy()
        ));

        let mut launches = tokio::task::JoinSet::new();
        for i in 0..4 {
            let path = path.clone();
            launches.spawn(async move { acquire(&path, &format!("token-{i}")).await.unwrap() });
        }
        let owner = launches.join_next().await.unwrap().unwrap().unwrap();
        let (tx, rx) = async_channel::bounded(1);
        let server = tokio::spawn(serve(owner, tx));
        let mut tokens = std::collections::HashSet::new();
        for _ in 0..3 {
            let request = timeout(Duration::from_secs(5), rx.recv())
                .await
                .unwrap()
                .unwrap();
            assert!(request.token.starts_with("token-") && tokens.insert(request.token));
            assert!(launches.try_join_next().is_none());
            request.complete.send(true).unwrap();
            assert!(launches.join_next().await.unwrap().unwrap().is_none());
        }

        let relaunch = tokio::spawn({
            let path = path.clone();
            async move { acquire(&path, "").await.unwrap() }
        });
        // The last window closed while the launcher was waiting for its acknowledgement.
        let request = timeout(Duration::from_secs(5), rx.recv())
            .await
            .unwrap()
            .unwrap();
        request.complete.send(false).unwrap();
        server.abort();
        let _ = server.await;
        assert!(relaunch.await.unwrap().is_some());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn relaunch_recovers_a_socket_left_by_a_crashed_gui() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("desktop/gui.sock");
        drop(acquire(&path, "").await.unwrap().unwrap());
        drop(std::os::unix::net::UnixListener::bind(&path).unwrap());
        assert!(path.exists());
        assert!(acquire(&path, "").await.unwrap().is_some());
    }
}
