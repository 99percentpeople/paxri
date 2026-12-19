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


def public_der(public_key):
    return bytes.fromhex("302a300506032b6570032100" + public_key.read_text().strip())


def verify_manifest(data, public_key=PUBLIC_KEY):
    envelope = json.loads(data)
    payload = envelope["payload"].encode()
    with tempfile.TemporaryDirectory() as temp:
        directory = Path(temp)
        (directory / "public.der").write_bytes(public_der(public_key))
        (directory / "signature").write_bytes(bytes.fromhex(envelope["signature"]))
        (directory / "payload").write_bytes(payload)
        result = subprocess.run(["openssl", "pkeyutl", "-verify", "-rawin", "-pubin", "-keyform", "DER",
                                 "-inkey", "public.der", "-sigfile", "signature", "-in", "payload"],
                                cwd=temp, capture_output=True)
        if result.returncode:
            raise ValueError("Invalid update manifest signature")
    return json.loads(payload)


def sign(dist, channel, build, hashes, private_key, public_key=PUBLIC_KEY, *, timestamp=None):
    if channel not in ("stable", "dev") or int(build) < 1:
        raise ValueError("Unknown channel or build")
    if channel == "dev" and (type(timestamp) is not int or not 0 < timestamp <= 253402300799):
        raise ValueError("Expected a dev build timestamp in Unix seconds")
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
    # Keep the run ID in `build` so installed clients can cross the transition.
    index = dict(schema=1, channel=channel, build=int(build), version=version, packages=packages)
    if channel == "dev":
        index["timestamp"] = timestamp
    payload = json.dumps(index, sort_keys=True, separators=(",", ":"))
    # Only the public payload is written to disk. Pass the PEM to OpenSSL on stdin.
    def openssl(*args):
        return subprocess.check_output(["openssl", *args], input=private_key.encode(),
                                       env={k: v for k, v in os.environ.items()
                                            if k != "PAXRI_UPDATE_SIGNING_KEY"})

    public = openssl("pkey", "-pubout", "-outform", "DER")
    if public != public_der(public_key):
        raise ValueError("Signing key does not match the embedded Ed25519 public key")
    with tempfile.TemporaryDirectory() as temp:
        source = Path(temp) / "payload"
        source.write_bytes(payload.encode())
        signature = openssl("pkeyutl", "-sign", "-rawin", "-inkey", "/dev/stdin", "-in", source)
    manifest = dist / "update.json"
    manifest.write_text(json.dumps(dict(payload=payload, signature=signature.hex())) + "\n")
    hashes[manifest.name] = "sha256:" + hashlib.sha256(manifest.read_bytes()).hexdigest()
