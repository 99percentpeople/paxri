"""Verify an existing main build. Only --publish may change releases or image tags."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import tomllib

from update_manifest import sign


ROOT = Path(__file__).resolve().parents[1]
DIST = ROOT / "dist/release"


def output(*args):
    return subprocess.check_output(args, text=True).strip()


def digest(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def verify(dist, sha):
    names = (ROOT / "packaging/packages.txt").read_text().splitlines()
    names.extend(["compose.yaml", "build.env"])
    if {p.name for p in dist.iterdir()} != {*names, "SHA256SUMS"}:
        raise ValueError("Unexpected release inventory")
    image = re.fullmatch(
        rf"PAXRI_VERSION=sha-{re.escape(sha)}\nPAXRI_IMAGE_DIGEST=(sha256:[0-9a-f]{{64}})\n",
        (dist / "build.env").read_text(),
    )
    if not image:
        raise ValueError("Docker image does not match the selected commit")
    if (dist / "compose.yaml").read_bytes() != (ROOT / "compose.yaml").read_bytes():
        raise ValueError("Compose file does not match this checkout")
    hashes = {name: digest(dist / name) for name in names}
    manifest = "".join(f"{value}  {name}\n" for name, value in hashes.items())
    if (dist / "SHA256SUMS").read_bytes() != manifest.encode():
        raise ValueError("Package checksums do not match the build")
    hashes["SHA256SUMS"] = digest(dist / "SHA256SUMS")
    return image[1], {name: "sha256:" + value for name, value in hashes.items()}


def notes(version, repo, run):
    changelog = (ROOT / "CHANGELOG.md").read_text(encoding="utf-8")
    section = changelog.partition(f"\n## {version}\n")[2].split("\n## ", 1)[0].strip()
    if not section or not re.fullmatch(r"\d+\.\d+\.\d+", version):
        raise ValueError("Expected a stable workspace version with matching release notes")
    base = f"https://github.com/{repo}"
    downloads = []
    for name in (ROOT / "packaging/packages.txt").read_text().splitlines():
        url = f"{base}/releases/download/v{version}/{name}"
        downloads.append(f"- [{name}]({url})")
    return (f"{section}\n\n### Downloads\n\n" + "\n".join(downloads)
            + f"\n\n[Installation and checksums]({base}/blob/v{version}/docs/installation.md)"
            f" · [Build log]({base}/actions/runs/{run})\n")


def publish(version, repo, sha, body, image_digest, hashes):
    tag = f"v{version}"
    releases = f"repos/{repo}/releases"
    pages = json.loads(output("gh", "api", "--paginate", "--slurp", releases + "?per_page=100"))
    existing = next((r for page in pages for r in page if r["tag_name"] == tag), None)
    if existing and (not existing["draft"] or existing["target_commitish"] != sha):
        raise ValueError(f"Refusing to replace {tag}")
    if output("git", "ls-remote", "--refs", "origin", f"refs/tags/{tag}"):
        raise ValueError(f"Tag {tag} already exists")
    if output("git", "rev-parse", "HEAD") != sha or output(
        "git", "ls-remote", "--refs", "origin", "refs/heads/main"
    ).split()[:1] != [sha]:
        raise ValueError("Checkout has changed")
    image = f"ghcr.io/{repo.lower()}"
    source = f"{image}@{image_digest}"
    output("docker", "buildx", "imagetools", "inspect", source)
    release = existing or json.loads(output(
        "gh", "api", releases, "-f", f"tag_name={tag}", "-f", f"target_commitish={sha}",
        "-f", f"name=paxri {version}", "-F", "draft=true", "-f", f"body={body}",
    ))
    path = f"{releases}/{release['id']}"

    def assets():
        return {a["name"]: a["digest"] for a in json.loads(output("gh", "api", path + "/assets?per_page=100"))}

    uploaded = assets()
    if any(name not in hashes or hashes[name] != value for name, value in uploaded.items()):
        raise ValueError("Draft contains different files")
    missing = [DIST / name for name in hashes if name not in uploaded]
    if missing:
        output("gh", "release", "upload", tag, *missing)
    if assets() != hashes:
        raise ValueError("Uploaded files do not match the signed build")
    output("docker", "buildx", "imagetools", "create", "-t", f"{image}:{version}", source)
    output("gh", "api", path, "-X", "PATCH", "-F", "draft=false", "-f", "make_latest=true",
           "-f", f"body={body}")
    output("docker", "buildx", "imagetools", "create", "-t", f"{image}:latest", source)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--publish", action="store_true")
    args = parser.parse_args()
    sha = os.environ["GITHUB_SHA"]
    repo = os.environ["GITHUB_REPOSITORY"]
    version = tomllib.loads((ROOT / "Cargo.toml").read_text())["workspace"]["package"]["version"]
    image_digest, hashes = verify(DIST, sha)
    body = notes(version, repo, os.environ["BUILD_ID"])
    print(f"## paxri {version} · {sha[:12]}\n\n{body}")
    if args.publish:
        sign(DIST, "stable", os.environ["BUILD_ID"], hashes, os.environ.pop("PAXRI_UPDATE_SIGNING_KEY"))
        publish(version, repo, sha, body, image_digest, hashes)


if __name__ == "__main__":
    main()
