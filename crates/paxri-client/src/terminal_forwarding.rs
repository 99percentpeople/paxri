//! Resolve the attachment's local SSH agent and authorize its X11 display.
use anyhow::{Context, Result, ensure};
use paxri_control::{
    ControlStream,
    shell_forwarding::{Display, DisplayAddress, LocalForwards},
    terminal::{
        Size,
        managed::{Cookie, Key},
    },
};
use std::{path::Path, process::Stdio, time::Duration};

#[cfg(windows)]
mod windows;

/// Own the private Windows X server for exactly the lifetime of this attachment.
pub struct ForwardingLease {
    #[cfg(windows)]
    _display: Option<windows::PrivateDisplay>,
}

pub async fn connect(
    ipc: &paxri_control::Endpoint,
    peer: String,
    key: Key,
    size: Size,
    attach: bool,
    agent: bool,
    x11: bool,
) -> Result<(ControlStream, ForwardingLease)> {
    let agent = if agent {
        Some(paxri_ipc::ssh_agent::local_path().await?)
    } else {
        None
    };
    #[cfg(unix)]
    let (x11, lease) = (
        if x11 {
            Some(unix_display().await?)
        } else {
            None
        },
        ForwardingLease {},
    );
    #[cfg(windows)]
    let (x11, lease) = if x11 {
        let (display, server) = windows::display().await?;
        (Some(display), ForwardingLease { _display: server })
    } else {
        (None, ForwardingLease { _display: None })
    };
    let stream = paxri_control::shell_forwarding::open(
        ipc,
        peer,
        key,
        size,
        attach,
        LocalForwards { agent, x11 },
    )
    .await?;
    Ok((stream, lease))
}

fn address(display: &str) -> Result<(DisplayAddress, u16)> {
    let (host, tail) = display
        .rsplit_once(':')
        .context("Invalid DISPLAY (expected host:display.screen)")?;
    let (number, screen) = tail.split_once('.').unwrap_or((tail, "0"));
    let number: u16 = number.parse().context("Invalid X11 display number")?;
    let screen: u16 = screen.parse().context("Invalid X11 screen")?;
    #[cfg(windows)]
    {
        let host = host.strip_prefix("tcp/").unwrap_or(host);
        let host = match host {
            "" | "localhost" => std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
            host => host
                .trim_start_matches('[')
                .trim_end_matches(']')
                .parse()
                .context("Use a loopback address for the Windows X server")?,
        };
        ensure!(
            host.is_loopback(),
            "Use a loopback address for the Windows X server"
        );
        let port = number
            .checked_add(6000)
            .context("X11 display port is out of range")?;
        return Ok((
            DisplayAddress::Tcp {
                host: host.to_string(),
                port,
            },
            screen,
        ));
    }
    #[cfg(unix)]
    let address = if display.starts_with('/') {
        // XQuartz launchd exports an absolute Unix socket path ending in :N.
        DisplayAddress::Unix(format!("{host}:{number}").into())
    } else if matches!(host, "" | "unix" | "unix/") || host.ends_with("/unix") {
        DisplayAddress::Unix(format!("/tmp/.X11-unix/X{number}").into())
    } else {
        let host = host
            .strip_prefix("tcp/")
            .unwrap_or(host)
            .trim_start_matches('[')
            .trim_end_matches(']');
        ensure!(!host.contains('/'), "Unsupported X11 display transport");
        let port = number
            .checked_add(6000)
            .context("X11 display port is out of range")?;
        DisplayAddress::Tcp {
            host: host.to_owned(),
            port,
        }
    };
    #[cfg(unix)]
    Ok((address, screen))
}

#[cfg(unix)]
async fn unix_display() -> Result<Display> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let name =
        std::env::var("DISPLAY").context("Set DISPLAY to a running X11 display before using -X")?;
    let directory = tempfile::Builder::new()
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir()?;
    let authority = directory.path().join("authority");
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&authority)?;
    authorize(&name, Path::new("xauth"), &authority, None).await
}

async fn authorize(
    name: &str,
    xauth: &Path,
    authority: &Path,
    source: Option<&Path>,
) -> Result<Display> {
    ensure!(
        !name.starts_with('-') && !name.chars().any(char::is_whitespace),
        "Invalid DISPLAY"
    );
    let (address, screen) = address(name)?;
    let run = |operation: &str, args: &[&str]| {
        let mut command = tokio::process::Command::new(xauth);
        if let Some(source) = source {
            command.env("XAUTHORITY", source);
        }
        #[cfg(windows)]
        command.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
        command
            .kill_on_drop(true)
            .arg("-f")
            .arg(authority)
            .arg(operation)
            .arg(name)
            .args(args)
            .stdin(Stdio::null());
        async move {
            let output = tokio::time::timeout(Duration::from_secs(8), command.output())
                .await
                .context("xauth timed out")?
                .context("run xauth to authorize the local X11 display")?;
            ensure!(
                output.status.success(),
                "xauth failed. The display must support untrusted X11 authorization."
            );
            Ok::<_, anyhow::Error>(output.stdout)
        }
    };
    run(
        "generate",
        &[
            "MIT-MAGIC-COOKIE-1",
            "untrusted",
            "timeout",
            &paxri_control::shell_forwarding::X11_AUTHORIZATION_SECONDS.to_string(),
        ],
    )
    .await?;
    let data = run("list", &[]).await?;
    let fields: Vec<_> = std::str::from_utf8(&data)?.split_whitespace().collect();
    ensure!(
        fields.len() == 3
            && fields[1] == "MIT-MAGIC-COOKIE-1"
            && fields[2].len() == 32
            && fields[2].is_ascii(),
        "The display did not issue an untrusted X11 cookie"
    );
    let mut cookie = Cookie([0; 16]);
    for (byte, hex) in cookie
        .0
        .iter_mut()
        .zip(fields[2].as_bytes().chunks_exact(2))
    {
        *byte =
            u8::from_str_radix(std::str::from_utf8(hex)?, 16).context("Invalid xauth cookie")?;
    }
    Ok(Display {
        address,
        screen,
        cookie,
    })
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn windows_displays_use_only_loopback_tcp() {
        for (name, expected, expected_screen) in [
            (":0", "127.0.0.1:6000", 0),
            ("localhost:2.1", "127.0.0.1:6002", 1),
            ("tcp/[::1]:10", "[::1]:6010", 0),
        ] {
            let (DisplayAddress::Tcp { host, port }, screen) = address(name).unwrap() else {
                panic!("expected a TCP display");
            };
            let addr = std::net::SocketAddr::new(host.parse().unwrap(), port);
            assert_eq!(addr.to_string(), expected);
            assert_eq!(screen, expected_screen);
        }
        for name in ["192.0.2.1:0", "example.com:0", "/tmp/X0:0", ":65535"] {
            assert!(address(name).is_err(), "{name}");
        }
    }
}
