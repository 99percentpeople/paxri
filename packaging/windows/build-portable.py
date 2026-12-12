"""Build the self-contained Windows x64 release ZIP on a Windows build machine."""

import os
from pathlib import Path
import subprocess
import sys
import tempfile
import zipfile


ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "scripts"))
from release_docs import release_files
from windows_conpty import runtime_files
TARGET = "x86_64-pc-windows-msvc"


def main():
    subprocess.run([sys.executable, ROOT / "compat/prepare.py"], check=True)
    build_dir = ROOT / (os.environ.get("CARGO_TARGET_DIR") or "target/windows-user-release")
    # With an explicit target, these flags apply to the Windows binaries only.
    env = dict(os.environ, CARGO_ENCODED_RUSTFLAGS="-C\x1ftarget-feature=+crt-static")
    subprocess.run(
        ["cargo", "--config", "packaging/distribution.toml", "build", "--locked",
         "--profile", "distribution", "--target", TARGET,
         "--target-dir", str(build_dir), "-p", "paxri-gateway", "-p", "paxri-cli",
         "-p", "paxri-gui"],
        cwd=ROOT, env=env, check=True,
    )
    binaries = build_dir / TARGET / "distribution"
    for name in ("paxri.exe", "paxri-gateway.exe", "paxri-gui.exe"):
        subprocess.run([str(binaries / name), "--version"], check=True)
    dist = ROOT / "dist/native"
    dist.mkdir(parents=True, exist_ok=True)
    archive = dist / "paxri-windows-x64.zip"
    # The ZIP must inherit dist's Windows ACL, including when the builder is elevated.
    temp = tempfile.NamedTemporaryFile(dir=dist, suffix=".zip", delete=False)
    staged = Path(temp.name)
    try:
        with temp, zipfile.ZipFile(temp, "w", compression=zipfile.ZIP_DEFLATED, compresslevel=9) as bundle:
            for name in ("paxri.exe", "paxri-gateway.exe", "paxri-gui.exe"):
                bundle.write(binaries / name, name)
            for name, data in runtime_files(binaries / "paxri-gateway.exe", ROOT / "target/conpty").items():
                bundle.writestr(name, data)
            bundle.write(ROOT / "packaging/windows/ConPTY-LICENSE.txt", "licenses/conpty.txt")
            bundle.write(ROOT / "crates/paxri-ui/fonts/OFL.txt", "licenses/terminal-symbols-ofl.txt")
            for name, data in release_files():
                bundle.writestr(name, data)
        staged.replace(archive)
    finally:
        staged.unlink(missing_ok=True)
    print(archive)


if __name__ == "__main__":
    main()
