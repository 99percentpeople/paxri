fn main() {
    let source = "src/diagnostics/macos.c";
    println!("cargo:rerun-if-changed={source}");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        cc::Build::new().file(source).compile("paxri_os_log");
    }
}
