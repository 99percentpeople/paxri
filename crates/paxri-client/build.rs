use std::{env, path::PathBuf, process::Command};

fn main() {
    // Keep the portable archive and in-place update file set unchanged. The
    // launcher must be a GUI executable even on Windows before 11 24H2.
    let source = "src/terminal_forwarding/xkb_launcher.rs";
    println!("cargo:rerun-if-changed={source}");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let mut rustc = Command::new(env::var_os("RUSTC").unwrap());
    if let Some(linker) = env::var_os("RUSTC_LINKER") {
        let mut flag = std::ffi::OsString::from("linker=");
        flag.push(linker);
        rustc.arg("-C").arg(flag);
    }
    let status = rustc
        .args(["--edition=2024", "--target"])
        .arg(env::var_os("TARGET").unwrap())
        .args([
            "-Copt-level=s",
            "-Cpanic=abort",
            "-Cstrip=symbols",
            "-Ctarget-feature=+crt-static",
        ])
        .arg(source)
        .arg("-o")
        .arg(out.join("paxri-xkb.exe"))
        .status()
        .expect("build the Windows X11 keyboard launcher");
    assert!(
        status.success(),
        "could not build the Windows X11 keyboard launcher"
    );
}
