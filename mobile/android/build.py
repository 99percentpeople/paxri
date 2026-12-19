#!/usr/bin/env python3
"""Build the ARM64 paxri APK using the Android SDK."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import urllib.error
import urllib.request
import zipfile

APP = Path(__file__).resolve().parent
OUT = APP.parents[1] / "target/android"
DIST = APP.parents[1] / "dist/android"
APK_BASENAME = "paxri-android-arm64"
TARGET = "aarch64-linux-android"
JVM_DEPENDENCIES = APP / "jvm-dependencies.json"

# Entries are applied in order to the package pinned in Cargo.lock.
PATCH_SERIES = {
    "gpui-mobile": ("hardware-shortcuts.patch", "frame-pacing.patch", "ime-composition.patch",
                    "activity-recreation.patch", "system-appearance.patch", "pointer-input.patch",
                    "volume-keys.patch", "system-emoji.patch"),
    "gpui_renderer_wgpu": ("font-fallback.patch", "batch-glyph-uploads.patch"),
}


def run(*args):
    subprocess.run(args, cwd=APP, check=True)


def download(url, checksum):
    directory = OUT / "dependencies"
    directory.mkdir(parents=True, exist_ok=True)
    path = directory / url.rsplit("/", 1)[1]
    if not path.exists() or hashlib.sha256(path.read_bytes()).hexdigest() != checksum:
        print(f"Downloading {url}", flush=True)
        try:
            with urllib.request.urlopen(url, timeout=60) as src:
                data = src.read()
        except urllib.error.URLError as error:
            raise SystemExit(f"Could not download {url}: {error}") from error
        if hashlib.sha256(data).hexdigest() != checksum:
            raise SystemExit(f"Unexpected SHA-256 for {path.name}")
        path.write_bytes(data)
    return path


def fetch_dependencies(specs):
    return {name: download(spec["url"], spec["sha256"]) for name, spec in specs.items()}


def patched_source(package):
    name = package["name"]
    directory = APP / "patches" / name
    patches = [directory / filename for filename in PATCH_SERIES[name]]
    # The locked source distinguishes Git revisions even when their versions match.
    identity = f"{package['id']}\0{package['source']}".encode()
    inputs = [identity, *(patch.read_bytes() for patch in patches)]
    digest = hashlib.sha256(b"\0".join(inputs)).hexdigest()[:16]
    cache = OUT / "patched-sources"
    cache.mkdir(exist_ok=True)
    source = cache / f"{name}-{package['version']}-{digest}"
    if not source.is_dir():
        with tempfile.TemporaryDirectory(dir=cache) as tmp:
            staged = Path(tmp) / "gpui"
            shutil.copytree(Path(package["manifest_path"]).parent, staged)
            subprocess.run(["git", "apply", "--no-index", *patches], cwd=staged, check=True,
                           env={**os.environ, "GIT_CEILING_DIRECTORIES": tmp})
            try:
                staged.rename(source)
            except OSError:
                if not source.is_dir():
                    raise
    return str(source)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--unsigned-release", action="store_true",
                      help="build an aligned, non-debuggable APK for release signing")
    mode.add_argument("--fetch-dependencies", action="store_true",
                      help="download and verify JVM dependencies without building the APK")
    args = parser.parse_args()
    specs = json.loads(JVM_DEPENDENCIES.read_text(encoding="utf-8"))
    if args.fetch_dependencies:
        fetch_dependencies(specs)
        return
    sdk_path = os.environ.get("ANDROID_HOME") or os.environ.get("ANDROID_SDK_ROOT")
    if not sdk_path:
        raise SystemExit("Set ANDROID_HOME to the Android SDK directory.")
    sdk = Path(sdk_path)
    tools = sdk / "build-tools/35.0.0"
    platform = sdk / "platforms/android-35/android.jar"
    OUT.mkdir(parents=True, exist_ok=True)
    os.environ.setdefault("CARGO_TARGET_DIR", str(OUT / "cargo"))
    run(sys.executable, APP.parents[1] / "compat/prepare.py")
    metadata = json.loads(subprocess.check_output(
        ["cargo", "metadata", "--locked", "--format-version=1", "--filter-platform", TARGET], cwd=APP))
    crates = {p["name"]: p for p in metadata["packages"]}
    app_version = crates["paxri-android"]["version"]
    verifier_version = crates["rustls-platform-verifier-android"]["version"]
    if not specs["verifier"]["url"].endswith(f"/rustls-platform-verifier-{verifier_version}.aar"):
        raise SystemExit(f"Update {JVM_DEPENDENCIES.name} for rustls-platform-verifier-android {verifier_version}")
    deps = fetch_dependencies(specs)
    sources = {name: patched_source(crates[name]) for name in PATCH_SERIES}
    # Cargo rejects a paths override for a package already in [patch.crates-io].
    # Apply the Android renderer changes on top of the verified shared patch.
    overrides = ["--config", "paths = " + json.dumps([sources["gpui-mobile"]]),
                 "--config", "patch.crates-io.gpui_renderer_wgpu.path = " + json.dumps(sources["gpui_renderer_wgpu"])]
    # Align the extracted native library for both 4 KB and 16 KB page devices.
    linker_flags = ["--", "-C", "link-arg=-Wl,-z,max-page-size=16384"]
    profile = "android-release" if args.unsigned_release else "android-dev"
    for target in (["-p", "paxri-android", "--lib"], ["-p", "paxri-cli", "--bin", "paxri"]):
        rustc_args = [*target, "--locked", "--profile", profile, *linker_flags]
        if os.environ.get("CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER"):
            run("cargo", *overrides, "rustc", "--target", TARGET, *rustc_args)
        else:
            run("cargo", "ndk", "-t", "arm64-v8a", "-P", "29", "rustc", *overrides, *rustc_args)
    binaries = Path(metadata["target_directory"]) / TARGET / profile
    host = Path(sources["gpui-mobile"]) / "src"
    with tempfile.TemporaryDirectory(dir=OUT) as tmp:
        tmp = Path(tmp)
        classes = tmp / "classes"
        classes.mkdir()
        dex = tmp / "dex"
        dex.mkdir()
        with zipfile.ZipFile(deps["verifier"]) as bundle:
            bundle.extract("classes.jar", tmp)
            # The verifier needs the CA-specific CRL network policy as well as its JVM classes.
            bundle.extract("res/xml/network_security_config.xml", tmp)
        with zipfile.ZipFile(deps["scanner"]) as bundle:
            scanner_classes = bundle.extract("classes.jar", tmp / "scanner")
            for entry in bundle.namelist():
                if entry.startswith("res/"):
                    bundle.extract(entry, tmp)
        shutil.copytree(APP / "res", tmp / "res", dirs_exist_ok=True)
        generated = tmp / "generated"
        generated.mkdir()
        compiled = tmp / "compiled"
        compiled.mkdir()
        run(tools / "aapt2", "compile", "--dir", tmp / "res", "-o", compiled)
        package = tmp / "base.apk"
        debug_flags = [] if args.unsigned_release else ["--debug-mode"]
        run(tools / "aapt2", "link", *debug_flags, "-I", platform, "--manifest", APP / "AndroidManifest.xml",
            "--version-name", app_version, "--java", generated, "--extra-packages", "com.google.zxing.client.android",
            "-o", package, *sorted(compiled.glob("*.flat")))
        java = Path("java/dev/gpui/mobile")
        support = [host / "android" / java / name for name in ("GpuiInputActivity.java", "GpuiPlatformView.java")]
        support.extend(host / "packages" / package / java / name for package, name in (
            ("camera", "GpuiCamera.java"), ("video_player", "GpuiVideoPlayer.java"),
            ("clipboard", "GpuiClipboard.java"),
        ))
        classpath = os.pathsep.join(map(str, (platform, scanner_classes, deps["zxing"])))
        run("javac", "-proc:none", "-source", "8", "-target", "8", "-cp", classpath, "-d", classes,
            *support, *sorted(generated.rglob("*.java")), *sorted((APP / "java").rglob("*.java")))
        run("java", "-cp", tools / "lib/d8.jar", "com.android.tools.r8.D8", "--min-api", "29",
            "--lib", platform, "--output", dex, *sorted(classes.rglob("*.class")), tmp / "classes.jar",
            deps["kotlin"], scanner_classes, deps["zxing"])
        with zipfile.ZipFile(package, "a", zipfile.ZIP_DEFLATED) as apk:
            for file in sorted(dex.glob("*.dex")):
                apk.write(file, file.name)
            apk.write(binaries / "libpaxri_android.so", "lib/arm64-v8a/libpaxri_android.so")
            # Package the PIE in the read-only native library directory alongside the UI.
            apk.write(binaries / "paxri", "lib/arm64-v8a/libpaxri_cli.so")
            apk.write(APP.parents[1] / "crates/paxri-ui/fonts/OFL.txt", "assets/licenses/terminal-symbols-ofl.txt")
        aligned = tmp / "aligned.apk"
        run(tools / "zipalign", "-f", "4", package, aligned)
        badging = subprocess.check_output([tools / "aapt2", "dump", "badging", aligned], text=True)
        expected = crates["paxri-android"]["version"]
        if f"versionName='{expected}'" not in badging.splitlines()[0]:
            raise SystemExit(f"APK version does not match paxri-android {expected}")
        if args.unsigned_release:
            output = OUT / f"{APK_BASENAME}-unsigned.apk"
            aligned.replace(output)
        else:
            key = OUT / "debug.p12"
            if not key.exists():
                run("keytool", "-genkeypair", "-keystore", key, "-storepass", "android", "-keypass", "android",
                    "-alias", "paxri-debug", "-keyalg", "RSA", "-validity", "10000", "-dname", "CN=paxri Debug")
            DIST.mkdir(parents=True, exist_ok=True)
            output = DIST / f"{APK_BASENAME}.apk"
            with tempfile.TemporaryDirectory(prefix=".sign-", dir=DIST) as staging:
                signed = Path(staging) / output.name
                run(tools / "apksigner", "sign", "--ks", key, "--ks-pass", "pass:android", "--out", signed, aligned)
                run(tools / "apksigner", "verify", signed)
                signed.replace(output)
    print(output)


if __name__ == "__main__":
    main()
