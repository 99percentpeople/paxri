use super::Process;
use std::time::Duration;
use tokio::time::sleep;

// An orphaned descendant's exit doesn't send SIGCHLD to the gateway.
const GROUP_RECHECK: Duration = Duration::from_millis(100);

#[cfg(any(target_os = "linux", target_os = "android", target_os = "macos"))]
pub(super) async fn wait_for_exit(process: &Process) {
    use rustix::process::{Pid, WaitId, WaitIdOptions, waitid};
    use tokio::signal::unix::{SignalKind, signal};

    let Some(leader) = process.child.id().and_then(|id| Pid::from_raw(id as i32)) else {
        return;
    };
    // Subscribe before checking so an exit between the check and recv wakes us.
    // NOWAIT pins the group ID until Drop: a later kill must never hit a reused ID.
    let mut changes = signal(SignalKind::child()).ok();
    let options = WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT;
    loop {
        match waitid(WaitId::Pid(leader), options) {
            Ok(Some(_)) => break,
            Ok(None) => {}
            Err(rustix::io::Errno::INTR) => continue,
            Err(_) => return std::future::pending().await,
        }
        match &mut changes {
            Some(signal) => {
                if signal.recv().await.is_none() {
                    changes = None;
                }
            }
            None => sleep(GROUP_RECHECK).await,
        }
    }
    while !group_empty(leader).await {
        sleep(GROUP_RECHECK).await;
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
async fn group_empty(leader: rustix::process::Pid) -> bool {
    let leader = leader.as_raw_pid();
    // The leader has exited. Inspect the group only on this disconnect path,
    // off the async executor since reading procfs can block.
    tokio::task::spawn_blocking(move || -> std::io::Result<bool> {
        // Containers may mount procfs from a different PID namespace.
        if std::fs::read_link("/proc/self")?
            != std::path::Path::new(&std::process::id().to_string())
        {
            return Ok(false);
        }
        #[cfg(target_os = "android")]
        let uid = rustix::process::getuid().as_raw();
        for entry in std::fs::read_dir("/proc")? {
            let entry = entry?;
            let Some(pid) = entry
                .file_name()
                .to_str()
                .and_then(|s| s.parse::<i32>().ok())
            else {
                continue;
            };
            if pid == leader {
                continue;
            }
            #[cfg(target_os = "linux")]
            {
                // Kernel threads may legitimately have process group zero.
                let group = unsafe { libc::getpgid(pid) };
                if group < 0 {
                    let error = std::io::Error::last_os_error();
                    if error.raw_os_error() != Some(libc::ESRCH) {
                        return Err(error);
                    }
                }
                if group != leader {
                    continue;
                }
            }
            // Android can deny getpgid on unrelated processes even with the same
            // UID. Read the group from field 5 of the app's visible process stats.
            #[cfg(target_os = "android")]
            {
                use std::os::unix::fs::MetadataExt;
                match entry.metadata() {
                    Ok(meta) if meta.uid() != uid => continue,
                    Ok(_) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(e) => return Err(e),
                }
            }
            let stat = match std::fs::read(entry.path().join("stat")) {
                Ok(stat) => stat,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
            };
            // Field 3 follows the final ')' of the variable-length comm.
            let Some(fields) = stat
                .iter()
                .rposition(|&b| b == b')')
                .and_then(|end| stat.get(end + 2..))
            else {
                return Ok(false);
            };
            #[cfg(target_os = "android")]
            match fields
                .split(|&b| b == b' ')
                .nth(2)
                .and_then(|pgid| std::str::from_utf8(pgid).ok()?.parse::<i32>().ok())
            {
                Some(group) if group != leader => continue,
                Some(_) => {}
                None => return Ok(false),
            }
            if !matches!(fields.first(), Some(b'Z' | b'X')) {
                return Ok(false);
            }
        }
        Ok(true)
    })
    .await
    .is_ok_and(|result| matches!(result, Ok(true)))
}

#[cfg(target_os = "macos")]
async fn group_empty(leader: rustix::process::Pid) -> bool {
    let mut members = [0; 2];
    // The unreaped leader is included in the kernel's group list. Two slots
    // suffice to distinguish it from a group with any remaining descendant.
    let count = unsafe {
        libc::proc_listpgrppids(
            leader.as_raw_pid(),
            members.as_mut_ptr().cast(),
            std::mem::size_of_val(&members) as i32,
        )
    };
    count == 1 && members[0] == leader.as_raw_pid()
}

#[cfg(windows)]
pub(super) async fn wait_for_exit(process: &Process) {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::JobObjects::{
        JOBOBJECT_BASIC_ACCOUNTING_INFORMATION, JobObjectBasicAccountingInformation,
        QueryInformationJobObject,
    };
    loop {
        let mut accounting = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
        let ok = unsafe {
            QueryInformationJobObject(
                process.job.as_raw_handle(),
                JobObjectBasicAccountingInformation,
                (&raw mut accounting).cast(),
                std::mem::size_of_val(&accounting) as u32,
                std::ptr::null_mut(),
            )
        };
        if ok != 0 && accounting.ActiveProcesses == 0 {
            return;
        }
        sleep(GROUP_RECHECK).await;
    }
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    windows
)))]
pub(super) async fn wait_for_exit(_: &Process) {
    std::future::pending().await
}
