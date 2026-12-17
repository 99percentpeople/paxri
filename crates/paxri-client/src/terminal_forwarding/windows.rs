//! Use an explicitly configured X display, or start the user's VcXsrv for this attachment.
use super::{Display, authorize};
use anyhow::{Context, Result, bail, ensure};
use paxri_control::{shell_forwarding::write_xauthority, terminal::managed::Cookie};
use std::{
    fs::File,
    io::Write,
    net::Ipv4Addr,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    path::PathBuf,
    process::{Child, Command, Stdio},
    time::Duration,
};
use tempfile::TempDir;
use tokio::{
    net::TcpStream,
    time::{sleep, timeout},
};

const XKB_LAUNCHER: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/paxri-xkb.exe"));

pub(super) struct PrivateDisplay {
    child: Child,
    _job: OwnedHandle,
    _directory: TempDir,
}

impl Drop for PrivateDisplay {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn vcxsrv_dir() -> Option<PathBuf> {
    ["LOCALAPPDATA", "ProgramFiles"]
        .into_iter()
        .filter_map(std::env::var_os)
        .map(|base| PathBuf::from(base).join("VcXsrv"))
        .chain(std::env::split_paths(
            &std::env::var_os("PATH").unwrap_or_default(),
        ))
        .find(|dir| {
            dir.is_absolute() && dir.join("vcxsrv.exe").is_file() && dir.join("xauth.exe").is_file()
        })
}

fn private_directory() -> Result<TempDir> {
    let base =
        std::env::var_os("LOCALAPPDATA").context("Locate the user's local application data")?;
    Ok(tempfile::Builder::new()
        .prefix("paxri-x11-")
        .tempdir_in(base)?)
}

// Closing the last job handle also stops the private server if the CLI or desktop crashes.
fn display_job() -> Result<OwnedHandle> {
    use windows_sys::Win32::System::JobObjects::{
        CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JobObjectExtendedLimitInformation, SetInformationJobObject,
    };
    unsafe {
        let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
        if job.is_null() {
            return Err(std::io::Error::last_os_error().into());
        }
        let job = OwnedHandle::from_raw_handle(job);
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        if SetInformationJobObject(
            job.as_raw_handle(),
            JobObjectExtendedLimitInformation,
            (&raw const limits).cast(),
            size_of_val(&limits) as u32,
        ) == 0
        {
            return Err(std::io::Error::last_os_error().into());
        }
        Ok(job)
    }
}

pub(super) async fn display() -> Result<(Display, Option<PrivateDisplay>)> {
    let directory = private_directory()?;
    let restricted = directory.path().join("restricted");
    File::create_new(&restricted)?;
    let installed = vcxsrv_dir();
    if let Some(name) = std::env::var("DISPLAY").ok().filter(|s| !s.is_empty()) {
        let xauth = installed
            .as_ref()
            .map(|dir| dir.join("xauth.exe"))
            .unwrap_or_else(|| "xauth.exe".into());
        let display = authorize(&name, &xauth, &restricted, None).await?;
        return Ok((display, None));
    }
    let installed = installed.context(
        "Install VcXsrv or set DISPLAY to an authenticated local X server with xauth.exe",
    )?;
    let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let port = listener.local_addr()?.port();
    let number = port.checked_sub(6000).context("Invalid X11 display port")?;
    let name = format!("127.0.0.1:{number}.0");
    let bootstrap = directory.path().join("Xauthority");
    let mut cookie = Cookie([0; 16]);
    getrandom::fill(&mut cookie.0).context("Generate a private X server cookie")?;
    write_xauthority(File::create_new(&bootstrap)?, number, cookie)?;
    let job = display_job().context("Create the private X server job")?;
    // VcXsrv uses the C runtime's system() for xkbcomp. Only this private
    // server gets the launcher, with the same lifetime as its authority files.
    let launcher = directory.path().join("paxri-xkb.exe");
    File::create_new(&launcher)?
        .write_all(XKB_LAUNCHER)
        .context("Prepare the X11 keyboard launcher")?;
    drop(listener);
    let mut child = Command::new(installed.join("vcxsrv.exe"))
        .arg(format!(":{number}"))
        .args([
            "-multiwindow",
            "-noreset",
            "-noclipboard",
            "-nowgl",
            "-listen",
            "tcp",
            "-auth",
        ])
        .arg(&bootstrap)
        .arg("-logfile")
        .arg(directory.path().join("Xserver.log"))
        .env("XAUTHORITY", &bootstrap)
        .env("COMSPEC", &launcher)
        .env("PAXRI_VCXSRV_DIR", &installed)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("Start VcXsrv")?;
    use windows_sys::Win32::System::JobObjects::AssignProcessToJobObject;
    if unsafe { AssignProcessToJobObject(job.as_raw_handle(), child.as_raw_handle()) } == 0 {
        let error = std::io::Error::last_os_error();
        let _ = child.kill();
        let _ = child.wait();
        return Err(error).context("Attach VcXsrv to the terminal lifetime");
    }
    let mut server = PrivateDisplay {
        child,
        _job: job,
        _directory: directory,
    };
    timeout(Duration::from_secs(10), async {
        loop {
            if let Some(status) = server.child.try_wait()? {
                bail!("VcXsrv exited during startup ({status})");
            }
            if TcpStream::connect((Ipv4Addr::LOCALHOST, port))
                .await
                .is_ok()
            {
                return anyhow::Ok(());
            }
            sleep(Duration::from_millis(80)).await;
        }
    })
    .await
    .context("Timed out waiting for VcXsrv")??;
    let display = authorize(
        &name,
        &installed.join("xauth.exe"),
        &restricted,
        Some(&bootstrap),
    )
    .await?;
    ensure!(
        server.child.try_wait()?.is_none(),
        "VcXsrv exited during authorization"
    );
    Ok((display, Some(server)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xkb_launcher_uses_the_windows_gui_subsystem() {
        // The loader can allocate a console before main runs. Check the
        // subsystem in the embedded PE, even on hosts without VcXsrv.
        let pe = u32::from_le_bytes(XKB_LAUNCHER[0x3c..0x40].try_into().unwrap()) as usize;
        let optional_header = pe + 4 + 20; // PE signature and COFF header
        let subsystem = optional_header + 68;
        assert_eq!(&XKB_LAUNCHER[subsystem..subsystem + 2], &2u16.to_le_bytes());
    }

    #[tokio::test]
    #[ignore = "requires VcXsrv with DISPLAY unset"]
    async fn private_vcxsrv_authorizes_and_cleans_up() -> Result<()> {
        ensure!(
            std::env::var_os("DISPLAY").is_none_or(|s| s.is_empty()),
            "Unset DISPLAY first"
        );
        let (_, server) = display().await?;
        let server = server.context("Expected a private VcXsrv")?;
        let path = server._directory.path().to_owned();
        assert!(path.join("restricted").metadata()?.len() > 0);
        assert!(path.join("paxri-xkb.exe").is_file());
        drop(server);
        assert!(!path.exists());
        Ok(())
    }
}
