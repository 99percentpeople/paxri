"""Check the dependency boundaries for the desktop binaries and control protocol."""
from pathlib import Path
import subprocess
import sys

TRANSPORT = {"paxri-native", "iroh", "iroh-relay", "noq", "turn"}
FORBIDDEN = {
    "paxri-control": TRANSPORT | {"paxri-ipc", "interprocess", "yamux"},
    "paxri-cli": TRANSPORT | {"gpui-pre"},
    "paxri-gui": TRANSPORT | {"paxri-cli"},
    "paxri-gateway": {"paxri-cli", "paxri-client", "gpui-pre"},
}

subprocess.run([sys.executable, Path(__file__).resolve().parents[1] / "compat/prepare.py"], check=True)
for target in ("x86_64-unknown-linux-gnu", "aarch64-apple-darwin", "x86_64-pc-windows-msvc"):
    for package, forbidden in FORBIDDEN.items():
        tree = subprocess.check_output([
            "cargo", "tree", "--locked", "-p", package, "--target", target,
            "--edges", "normal", "--prefix", "none", "--format", "{p}",
        ], text=True)
        names = {line.split()[0] for line in tree.splitlines()}
        if extra := sorted(names & forbidden):
            raise SystemExit(f"{package} on {target} includes {', '.join(extra)}")
