"""Build and sign paxri's application update index from verified release assets."""
import hashlib
import json
import os
from pathlib import Path
import subprocess
import tempfile
import tomllib

ROOT = Path(__file__).resolve().parents[1]
PUBLIC_KEY = ROOT / "crates/paxri-update/public-key.hex"


def sign(dist, channel, build, hashes, private_key, public_key=PUBLIC_KEY):
    if channel not in ("stable", "rolling") or int(build) < 1:
        raise ValueError("Unknown channel or build")
    version = tomllib.loads((ROOT / "Cargo.toml").read_text())["workspace"]["package"]["version"]
    packages = {}
    for name in (ROOT / "packaging/packages.txt").read_text().splitlines():
        if name.startswith("paxri-docker-"):
            continue
        path = dist / name
        with path.open("rb") as stream:
            digest = hashlib.file_digest(stream, "sha256").hexdigest()
        if hashes[name] != "sha256:" + digest:
            raise ValueError(f"Unexpected build digest for {name}")
        packages[name] = {"size": path.stat().st_size, "sha256": digest}
    payload = json.dumps(dict(schema=1, channel=channel, build=int(build), version=version,
                              packages=packages), sort_keys=True, separators=(",", ":"))
    # Only the public payload is written to disk. Pass the PEM to OpenSSL on stdin.
    def openssl(*args):
        return subprocess.check_output(["openssl", *args], input=private_key.encode(),
                                       env={k: v for k, v in os.environ.items()
                                            if k != "PAXRI_UPDATE_SIGNING_KEY"})

    public = openssl("pkey", "-pubout", "-outform", "DER")
    if public.hex() != "302a300506032b6570032100" + public_key.read_text().strip():
        raise ValueError("Signing key does not match the embedded Ed25519 public key")
    with tempfile.TemporaryDirectory() as temp:
        source = Path(temp) / "payload"
        source.write_bytes(payload.encode())
        signature = openssl("pkeyutl", "-sign", "-rawin", "-inkey", "/dev/stdin", "-in", source)
    manifest = dist / "update.json"
    manifest.write_text(json.dumps(dict(payload=payload, signature=signature.hex())) + "\n")
    hashes[manifest.name] = "sha256:" + hashlib.sha256(manifest.read_bytes()).hexdigest()
