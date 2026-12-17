//! VcXsrv invokes system() to compile its X11 keymaps. A GUI process has no
//! console to inherit, so cmd.exe would open a new terminal for each call.
#![windows_subsystem = "windows"]

use std::{
    env,
    os::windows::process::CommandExt,
    path::Path,
    process::{Command, ExitCode},
};

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetCommandLineW() -> *const u16;
    fn lstrlenW(text: *const u16) -> i32;
}

fn run() -> Option<i32> {
    // The C runtime supplies /c ""...\xkbcomp" ... "output.xkm"".
    // args_os would split the double-quoted executable at the first space.
    let line = unsafe {
        let ptr = GetCommandLineW();
        // The system owns this NUL-terminated string for the life of the process.
        String::from_utf16(std::slice::from_raw_parts(ptr, lstrlenW(ptr) as usize)).ok()?
    };
    let (_, command) = line.split_once(" /c \"\"")?;
    let (program, args) = command.strip_suffix('"')?.split_once("\" ")?;
    let name = Path::new(program).file_name()?;
    if !(name.eq_ignore_ascii_case("xkbcomp") || name.eq_ignore_ascii_case("xkbcomp.exe"))
        || !args.contains(" -xkm ")
    {
        return None;
    }
    // Run only the compiler beside the selected VcXsrv, never a shell or a
    // program selected by the command line. Preserve VcXsrv's argument quoting.
    let directory = env::var_os("PAXRI_VCXSRV_DIR")?;
    let directory = Path::new(&directory);
    if !directory.is_absolute() {
        return None;
    }
    Command::new(directory.join("xkbcomp.exe"))
        .raw_arg(args)
        .creation_flags(0x08000000) // CREATE_NO_WINDOW
        .status()
        .ok()?
        .code()
}

fn main() -> ExitCode {
    if run() == Some(0) {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}
