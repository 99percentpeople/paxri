//! A root service can keep its own key and listeners. Only a fresh, single-threaded
//! child changes credentials, before looking up or executing a requested program.
use anyhow::{Context, Result, ensure};
use paxri_terminal::{exec::Invocation, pty::CommandBuilder};
use std::{
    env,
    ffi::{CStr, OsStr},
    os::unix::{ffi::OsStrExt, fs::MetadataExt, process::CommandExt},
    path::Path,
    process::Command,
    sync::OnceLock,
};

const LAUNCH: &str = "--launch-user-command";
static SHELL_UID: OnceLock<u32> = OnceLock::new();

pub(crate) fn configure(profile: &Path, requested: Option<u32>) -> Result<()> {
    if super::is_standard_user()? {
        ensure!(
            requested.is_none(),
            "--shell-uid is only valid for a root gateway"
        );
        return Ok(());
    }
    let owner = std::fs::metadata(profile).ok().map(|s| s.uid());
    let caller = rustix::process::getuid().as_raw();
    let sudo = env::var("SUDO_UID").ok().and_then(|v| v.parse().ok());
    let uid = requested.or_else(|| {
        [Some(caller), owner, sudo]
            .into_iter()
            .flatten()
            .find(|id| *id != 0)
    });
    if let Some(uid) = uid {
        ensure!(uid != 0 && uid != u32::MAX, "Choose a non-root shell UID");
        let _ = SHELL_UID.set(uid);
    } else {
        log::warn!(
            "No regular user for remote commands. Set --shell-uid to an existing non-root account."
        );
    }
    Ok(())
}

pub(crate) fn can_launch() -> bool {
    SHELL_UID.get().is_some()
}

pub(crate) fn command(
    invocation: Option<Invocation>,
    selected: Option<&Path>,
    caller_id: &str,
) -> Result<CommandBuilder> {
    let uid = SHELL_UID
        .get()
        .context("Set --shell-uid to a regular account on the gateway")?;
    #[cfg(target_os = "linux")]
    let mut cmd = CommandBuilder::new("/proc/self/exe");
    #[cfg(not(target_os = "linux"))]
    let mut cmd = CommandBuilder::new(env::current_exe()?);
    cmd.env_clear();
    cmd.env("PAXRI_CALLER_ID", caller_id);
    cmd.env("SHELL", "/bin/sh");
    cmd.cwd("/");
    cmd.arg(LAUNCH);
    cmd.arg(uid.to_string());
    match invocation {
        None => {
            cmd.arg("login");
            if let Some(path) = selected {
                cmd.arg(path);
            }
        }
        Some(Invocation::Shell { script }) => {
            cmd.arg("shell");
            cmd.arg(script);
        }
        Some(Invocation::Program { program, args }) => {
            cmd.arg("program");
            cmd.arg(program);
            cmd.args(args);
        }
    }
    Ok(cmd)
}

pub(crate) fn launch_if_requested() -> Result<()> {
    let mut args = env::args_os().skip(1);
    if args.next().as_deref() != Some(OsStr::new(LAUNCH)) {
        return Ok(());
    }
    let uid = args
        .next()
        .and_then(|v| v.to_str()?.parse::<u32>().ok())
        .context("Missing shell UID")?;
    ensure!(
        uid != 0 && uid != u32::MAX && !super::is_standard_user()?,
        "Invalid shell account"
    );
    // No other threads or password database lookups exist in this launcher.
    let (name, home, shell, gid) = unsafe {
        let entry = libc::getpwuid(uid)
            .as_ref()
            .context("Unknown shell account")?;
        let field = |s| OsStr::from_bytes(CStr::from_ptr(s).to_bytes()).to_owned();
        (
            field(entry.pw_name),
            field(entry.pw_dir),
            field(entry.pw_shell),
            entry.pw_gid,
        )
    };
    ensure!(gid != 0 && gid != u32::MAX, "Choose a non-root shell group");
    // Drop all supplementary groups first, then permanently discard root. Never
    // continue after a partial failure or allow an inherited privileged environment.
    unsafe {
        if libc::setgroups(0, std::ptr::null()) != 0
            || libc::setgid(gid) != 0
            || libc::setuid(uid) != 0
        {
            return Err(std::io::Error::last_os_error()).context("Drop gateway privileges");
        }
        ensure!(
            libc::getuid() == uid
                && libc::geteuid() == uid
                && libc::getgid() == gid
                && libc::getegid() == gid,
            "Shell account mismatch"
        );
        #[cfg(target_os = "linux")]
        if libc::prctl(
            libc::PR_SET_NO_NEW_PRIVS,
            1 as libc::c_ulong,
            0 as libc::c_ulong,
            0 as libc::c_ulong,
            0 as libc::c_ulong,
        ) != 0
        {
            return Err(std::io::Error::last_os_error()).context("Prevent shell privilege changes");
        }
    }
    let shell = if shell.is_empty() {
        OsStr::new("/bin/sh")
    } else {
        &shell
    };
    let mode = args.next();
    let selected = if mode.as_deref() == Some(OsStr::new("login")) { args.next() } else { None };
    let shell = selected.as_deref().unwrap_or(shell);
    let mut command = match mode.as_deref().and_then(OsStr::to_str) {
        Some("login") => {
            let mut login = Command::new(shell);
            let mut argv0 = std::ffi::OsString::from("-");
            argv0.push(
                Path::new(shell)
                    .file_name()
                    .context("Missing login shell")?,
            );
            login.arg0(argv0);
            login
        }
        Some("shell") => {
            let mut command = Command::new(shell);
            command
                .arg("-c")
                .arg(args.next().context("Missing script")?);
            command
        }
        Some("program") => {
            let mut command = Command::new(args.next().context("Missing program")?);
            command.args(args);
            command
        }
        _ => anyhow::bail!("Invalid shell invocation"),
    };
    command
        .env_clear()
        .env("USER", &name)
        .env("LOGNAME", &name)
        .env("HOME", &home)
        .env("SHELL", shell)
        .env("PATH", "/usr/local/bin:/usr/bin:/bin")
        .current_dir(home);
    for key in ["TERM", "COLORTERM", "PAXRI_CALLER_ID"] {
        if let Some(value) = env::var_os(key) {
            command.env(key, value);
        }
    }
    Err(command.exec()).context("Start user command")
}
