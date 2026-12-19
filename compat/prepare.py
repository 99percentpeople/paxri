#!/usr/bin/env python3
"""Prepare the workspace's patched crates from verified crates.io releases."""
import argparse
import hashlib
import io
import os
from pathlib import Path
import re
import subprocess
import tarfile
import tempfile
import urllib.request

COMPAT = Path(__file__).resolve().parent
SOURCES = COMPAT / ".sources"


def crate_archive(name, version, checksum, offline):
    filename = f"{name}-{version}.crate"
    cargo = Path(os.environ.get("CARGO_HOME", Path.home() / ".cargo"))
    cached = SOURCES / "archives" / filename
    for path in [cached, *(cargo / "registry/cache").glob(f"*/{filename}")]:
        if path.is_file():
            data = path.read_bytes()
            if hashlib.sha256(data).hexdigest() == checksum:
                return data
    if offline:
        raise SystemExit(f"Offline: missing verified archive {filename} in {cargo / 'registry/cache'} or {cached.parent}")
    url = f"https://static.crates.io/crates/{name}/{filename}"
    with urllib.request.urlopen(url, timeout=60) as response:
        data = response.read()
    if hashlib.sha256(data).hexdigest() != checksum:
        raise SystemExit(f"Unexpected SHA-256 for {url}")
    cached.parent.mkdir(exist_ok=True)
    with tempfile.TemporaryDirectory(dir=cached.parent) as tmp:
        staged = Path(tmp) / filename
        staged.write_bytes(data)
        staged.replace(cached)
    return data


def prepare(patch, configured_path, offline):
    data = patch.read_bytes()
    header = re.fullmatch(rb"Base: ([a-z0-9_-]+) ([0-9.]+) ([0-9a-f]{64})", data.splitlines()[0])
    if not header:
        raise SystemExit(f"Invalid crate version or SHA-256 in {patch}")
    name, version, checksum = (value.decode() for value in header.groups())
    if name != patch.parent.name:
        raise SystemExit(f"Crate name does not match {patch.parent.name}")
    dest = SOURCES / f"{name}-{hashlib.sha256(data).hexdigest()[:16]}"
    expected = f"compat/.sources/{dest.name}"
    if configured_path != expected:
        raise SystemExit(f'Update [patch.crates-io] in Cargo.toml:\n{name} = {{ path = "{expected}" }}')
    if (dest / "Cargo.toml").is_file():
        return

    archive = crate_archive(name, version, checksum, offline)
    with tempfile.TemporaryDirectory(dir=SOURCES) as tmp:
        crate = Path(tmp) / f"{name}-{version}"
        with tarfile.open(fileobj=io.BytesIO(archive), mode="r:gz") as tar:
            for member in tar.getmembers():
                parts = member.name.split("/")
                if (parts[0] != crate.name or ".." in parts or "\\" in member.name
                        or ":" in member.name or not (member.isfile() or member.isdir())):
                    raise SystemExit(f"Invalid path in {crate.name}: {member.name}")
            tar.extractall(tmp, **({"filter": "data"} if hasattr(tarfile, "data_filter") else {}))
        subprocess.run(["git", "-c", "core.autocrlf=false", "apply", "--no-index", str(patch)],
                       cwd=crate, env={**os.environ, "GIT_CEILING_DIRECTORIES": tmp}, check=True)
        # Publish complete, immutable trees. Concurrent builds can prepare the same revision.
        try:
            crate.rename(dest)
        except OSError:
            if not (dest / "Cargo.toml").is_file():
                raise
        print(f"Prepared {name} {version}", flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--offline", action="store_true", help="use cached crate archives only")
    args = parser.parse_args()
    SOURCES.mkdir(exist_ok=True)
    manifest = (COMPAT.parent / "Cargo.toml").read_text(encoding="utf-8")
    paths = dict(re.findall(r'^([\w-]+)\s*=\s*\{\s*path\s*=\s*"(compat/\.sources/[^"]+)"', manifest, re.M))
    patches = {p.parent.name: p for p in COMPAT.glob("*/changes.patch")}
    missing = paths.keys() - patches.keys()
    if missing:
        raise SystemExit("Missing dependency patches for: " + ", ".join(sorted(missing)))
    offline = args.offline or os.environ.get("CARGO_NET_OFFLINE", "").lower() == "true"
    for name, patch in sorted(patches.items()):
        prepare(patch, paths.get(name), offline)


if __name__ == "__main__":
    main()
