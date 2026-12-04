//! Local gateway lifecycle and terminal forwarding for the desktop clients.
use anyhow::{Context, Result};
use std::{path::PathBuf, process::Command};

pub mod gateway;
pub mod terminal_forwarding;

fn sibling_exe(name: &str) -> Result<PathBuf> {
    Ok(std::env::current_exe()?
        .with_file_name(format!("{name}{}", std::env::consts::EXE_SUFFIX)))
}

/// Give the sibling the caller's terminal, pipes, arguments and exit status.
pub fn run_sibling(name: &str) -> Result<()> {
    let path = sibling_exe(name)?;
    let mut command = Command::new(&path);
    command.args(std::env::args_os().skip(1));
    let context = || format!("run {} (keep the paxri executables together)", path.display());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        Err(command.exec()).with_context(context)
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::{
            Foundation::{CloseHandle, INVALID_HANDLE_VALUE},
            System::Console::{
                CTRL_BREAK_EVENT, CTRL_C_EVENT, GetStdHandle, SetConsoleCtrlHandler, SetStdHandle,
                STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
            },
        };
        unsafe extern "system" fn wait_for_child(event: u32) -> i32 {
            i32::from(matches!(event, CTRL_C_EVENT | CTRL_BREAK_EVENT))
        }
        // A custom handler only affects this process. The child handles its own Ctrl-C.
        unsafe { SetConsoleCtrlHandler(Some(wait_for_child), 1); }
        let mut child = command.spawn().with_context(context)?;
        // The proxy must release its duplicate pipe ends so a remote FIN can deliver EOF.
        let stdio = [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE];
        unsafe {
            let handles = stdio.map(|stream| GetStdHandle(stream));
            for stream in stdio { SetStdHandle(stream, std::ptr::null_mut()); }
            for (i, handle) in handles.iter().copied().enumerate() {
                if !handle.is_null() && handle != INVALID_HANDLE_VALUE && !handles[..i].contains(&handle) {
                    CloseHandle(handle);
                }
            }
        }
        std::process::exit(child.wait()?.code().context("missing child exit status")?);
    }
}
