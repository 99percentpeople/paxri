"""Keep the same offline README, installation guide and artwork in each desktop archive."""
import os
from pathlib import Path
import re
import sys


ROOT = Path(__file__).resolve().parents[1]
FILES = {
    "README.md": "README.md",
    "docs/installation.md": "installation.md",
    "CHANGELOG.md": "CHANGELOG.md",
    "assets/paxri.svg": "assets/paxri.svg",
    "assets/desktop.png": "assets/desktop.png",
}


def rewrite(source, text):
    server = os.environ.get("GITHUB_SERVER_URL") or "https://github.com"
    repo = os.environ.get("GITHUB_REPOSITORY") or "99percentpeople/paxri"
    ref = os.environ.get("GITHUB_SHA") or "main"
    base = f"{server}/{repo}"

    def link(match):
        target = match[1]
        if target.startswith(("https:", "http:", "mailto:", "#")):
            return match[0]
        if source.startswith("docs/"):
            target = target[3:] if target.startswith("../") else "docs/" + target
        path, marker, anchor = target.partition("#")
        if path.startswith("../../"):
            url = f"{base}/{path[6:]}"
        else:
            url = FILES.get(path, f"{base}/blob/{ref}/{path}")
        return f"]({url}{marker}{anchor})"

    lines = []
    code = False
    for line in text.splitlines(keepends=True):
        if line.startswith("```"):
            code = not code
        lines.append(line if code else re.sub(r"\]\(([^)]+)\)", link, line))
    return "".join(lines)


def release_files():
    for source, dest in FILES.items():
        path = ROOT / source
        if source.endswith(".md"):
            yield dest, rewrite(source, path.read_text(encoding="utf-8")).encode("utf-8")
        else:
            yield dest, path.read_bytes()


if __name__ == "__main__":
    for name, contents in release_files():
        path = Path(sys.argv[1]) / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(contents)
        path.chmod(0o644)
