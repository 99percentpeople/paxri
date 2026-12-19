# Build and distribute Paxri

Each build is identified by its Git commit. The workspace version in `Cargo.toml` supplies the CLI, gateway, desktop, macOS bundle and Android version name. Native archives and Docker images use the `distribution` Cargo profile. It optimizes for size, uses full link-time optimization with one codegen unit per crate, and strips symbols. [Profile settings](../packaging/distribution.toml)

## Build from source

CI builds use Rust 1.98.1. The default workspace build produces the headless CLI and gateway. The desktop and Android apps are separate packages that share one pinned GPUI core.

```sh
python3 compat/prepare.py
cargo build --locked
cargo build --locked -p paxri-gui
target/debug/paxri --help
target/debug/paxri config check examples/home.toml
```

After checkout or a dependency patch update, run the preparation command with Python 3 and Git. Release and Android build scripts run it automatically. [Dependency patches](#dependency-patches)

Linux desktop builds require development libraries for Fontconfig, FreeType, XKB (including X11), Wayland, X11 and Vulkan. A graphical session and a working Vulkan driver are required to open the GUI. For the Windows desktop use MSVC Build Tools and the Windows SDK. macOS desktop builds use Xcode and its Metal tools. The CI workflow lists the Linux packages.

Run the checks that cover the change, for example `cargo test --locked -p paxri-files` or `python3 scripts/check-gateway.py --file-copy` after building the headless binaries. On Linux, `python3 scripts/check-bulk-paths.py passive` keeps a real primary transfer running while checking auxiliary routing for files, port forwards and `exec --pipe`, terminal continuity, return to primary after load subsides, and idle retirement in isolated network namespaces. The `download`, `slower`, `asymmetric`, `simultaneous`, `revoke`, `disabled`, and `shared` modes cover direction, link rate, arbitration, revocation, and single-interface cases without preclassifying auxiliary bandwidth. It uses `ip`, `tc`, `ethtool` and `unshare`. To keep a Windows checkout in sync from Linux, use `python3 scripts/sync-windows.py --host WINDOWS_SSH_HOST --watch --dev`. [Development and architecture](architecture.md)

On Linux, `python3 scripts/check-gateway.py --update` checks that uploads and downloads block an update while read-only subscriptions stay open.

Run `cargo test --locked -p paxri-identity --lib` to check device key migration, concurrent creation and recovery from storage errors. The Windows build also runs the suite with a local Windows Credential Manager round trip.

CI runs the shared terminal host tests with `cargo test --locked -p paxri-terminal-host --lib`. On Linux, `python3 scripts/check-gateway.py --native-terminal` covers local and remote shells, reattachment and owner isolation.

On Linux, `python3 scripts/check-gateway.py --terminal-forwarding` tests CLI reattachment, X11 windows and SSH agent signing between two temporary gateways. It uses the debug CLI and gateway, Xvfb, xauth, xdpyinfo, xmessage, xwininfo, xdotool and the OpenSSH client tools. Run `cargo test --locked -p paxri-ipc --lib x11_only_login -- --ignored` to check the Termux helper with a local shell and `xdpyinfo`. This test checks the X11 handshake before and after cookie rotation. It runs without an Android device.

On Windows, `paxri-client` builds and embeds a windowless launcher for VcXsrv’s keyboard compiler. With VcXsrv installed and `DISPLAY` unset, run `cargo test --locked -p paxri-client --lib private_vcxsrv -- --ignored` to check startup, authorization and cleanup.

## Dependency patches

Each shared dependency under `compat/` has a `changes.patch` against a specific crates.io release and a `LOCAL_CHANGES.md`. The patch header pins the release version and archive SHA-256. Before running Cargo directly in a fresh checkout, run `python3 compat/prepare.py` (on Windows, `python compat/prepare.py`). Rerun it after pulling changes to the patches. Packaging, Android and CI do this automatically.

Preparation verifies the archive from the Cargo cache or downloads it from crates.io, then runs `git apply` in a private copy. Offline builds can use `python3 compat/prepare.py --offline` with cached archives. The generated sources in `compat/.sources/` have paths keyed by the patch contents. Cargo reads them through the workspace’s `[patch.crates-io]`. When editing a patch, run preparation and update its path in `Cargo.toml` to the value printed by the script.

## Build outputs

| Directory | Contents | Build entry point |
| --- | --- | --- |
| `dist/native/` | Linux and macOS tarballs, Windows ZIP | `bash packaging/build-unix-release.sh` on Linux or macOS, `python packaging/windows/build-portable.py` on Windows |
| `dist/android/` | Signed ARM64 `paxri-android-arm64.apk` | `python3 mobile/android/build.py` for a development build, **Build** on main for release signing |
| `dist/docker/` | Offline image tarballs for Linux AMD64 and ARM64 | **Build** workflow |
| `dist/release/` | All nine packages alongside `SHA256SUMS`, `compose.yaml`, and `build.env` | **Build** workflow after all platform jobs succeed |

Native tests check the runtime dependency trees of all three desktop executables. The CLI and GUI use the local gateway client. The gateway owns the native transport.

Desktop and Android share the workspace-pinned `gpui` core. Linux desktop builds use the wgpu renderer with the X11 and Wayland backends. Windows uses DirectX and macOS uses Metal. Android keeps its `gpui-mobile` backend. [Shared GPUI patches](../compat/gpui/LOCAL_CHANGES.md)

Native CI jobs use `target/ci-native/` on every platform, with separate caches per matrix target. **Native tests** uses a separate cache for Cargo downloads and compiled dependencies. It keeps the test and gateway binaries under the default `target/` directory. Local native packaging accepts `CARGO_TARGET_DIR`. Cargo output and Android build intermediates live under `target/` by default. The Android builder keeps its development keystore and the output of `--unsigned-release` in `target/android/`.

## Run the workflow

Every push to `main` runs the native tests and builds the desktop archives, Android APK, and Docker images in one workflow. After all jobs succeed, the `dev` prerelease publishes the packages, their checksums, and the Compose files for the same commit. Pull requests run the native tests and build the Android APK. [Dev build](../../../releases/tag/dev)

Different commits can build concurrently. Rebuilds of the same commit on the same ref queue together because they share image tags. Each successful main build publishes a multi-platform image tagged with its commit. Updates to the dev prerelease and its Docker tag run one at a time. A build that finishes after a newer commit or a later build has been published keeps its commit image and skips those updates.

The workflow manages all attachments on the `dev` prerelease. It verifies every current file against its SHA-256 digest, updates the release, then deletes attachments absent from the new build. Retrying a run resumes an interrupted cleanup.

Pushes to `ci/android-jvm-cache` run all platform builds and upload the packages and checksums as Actions artifacts without updating `dev` or pushing images to GHCR. You can also start **Build** manually on another branch to produce the same preview artifacts. [Build runs](../../../actions/workflows/builds.yml)

Both paths collect the platform artifacts once. Collection checks the filenames before generating checksums. When adding a target, update the build matrix and the sorted [package list](../packaging/packages.txt) together. [Package collection](../.github/actions/collect-build/action.yml)

```sh
gh workflow run builds.yml --ref main
gh run list --workflow builds.yml --branch main
```

## Stable release

A push to `main` updates only the [dev prerelease](../../../releases/tag/dev) and the development images. The [dev publisher](../packaging/publish-dev.py) leaves GitHub’s **Latest** marker and the Docker `latest` tag untouched. A stable version uses the [Release workflow](../.github/workflows/release.yml) and the signed files from one successful **Build** run. Pushing a tag alone does not publish packages.

1. Set the workspace version in `Cargo.toml`, update `Cargo.lock`, increment Android’s `versionCode` and add a matching heading such as `## 0.1.0` to [CHANGELOG.md](../CHANGELOG.md). Use a new version for each release.
2. Let **Build** finish on `main`. Copy its numeric run ID. Check the signed APK and desktop archives before publishing.
3. Run **Release** on `main` with that ID. Leave **Publish** unchecked to preview the notes and verify the packages without creating a release.
4. Run **Release** with the same ID and **Publish** checked. The selected commit must still be the tip of `main`. Verify the new [latest release](../../../releases/latest), checksums and both Docker architectures.

The workflow checks the nine packages, Compose file, commit and manifest. It uploads a draft and checks every uploaded digest before publishing `vVERSION` as Latest. It promotes the GHCR image by the digest recorded in `build.env` to `VERSION` and `latest`. Promotion signs a fresh stable update manifest for the existing packages. The APK is unchanged. A retry can complete a matching draft. An existing public release or tag stops publication.

## Signed application updates

The `dev` and stable publication jobs sign `update.json` with the Ed25519 private key in the `update-signing` environment secret `PAXRI_UPDATE_SIGNING_KEY`. Limit that environment to the `main` branch. Store a separate secure backup of the PEM file. Only the [public key](../crates/paxri-update/public-key.hex) belongs in Git. Keep the same key across versions so installed apps can verify subsequent updates.

The [signing script](../packaging/update_manifest.py) checks each application package against the build checksums. Its signature covers the channel, workspace version, Build run ID and each filename, length and digest. The client verifies the exact UTF-8 payload before parsing it. The app reads `latest/download/update.json` for **Stable** and `download/dev/update.json` for **Dev**. It rejects a signed manifest from the other channel. Stable downloads use a versioned tag and must increase the app version.

**Dev** uses the **Build** run’s `created_at` time, not the commit date or the time a job finishes. CI converts it to Unix seconds once, embeds it as `PAXRI_BUILD_TIMESTAMP` in desktop and Android builds and signs it as `timestamp` in the dev manifest. All platforms and retries of the same run use the same time. The `build` field still carries the original run ID for older clients. New clients ignore dev manifests without `timestamp`.

A dev update must have a later timestamp and must not lower the app version. A source build without `PAXRI_BUILD_TIMESTAMP` requires a higher app version. The dev publisher verifies the previous manifest’s signature before comparing timestamps. At the same timestamp, only a retry of the original run can finish publication.

Build previews and tests have no access to the production key. The packaging tests use an ephemeral Ed25519 key. Run `python3 -m unittest discover -s packaging -p 'test_*.py'` on Linux with OpenSSL 3 and `cargo test --locked -p paxri-update --lib` to check signing, verification and rollback.

## Application icon

Edit [assets/paxri.svg](../assets/paxri.svg). Keep the 64 × 64 view box, background rectangle and solid filled paths. Android uses the same paths for the launcher and renders them in white for notifications.

Run `python3 scripts/generate-icons.py` with `rsvg-convert` and ImageMagick’s `convert` installed. Commit both SVGs, the Windows ICO, macOS ICNS and Android resources together. Normal builds use the checked-in files.

The desktop title bar, Android drawer and **About Paxri** page use [the transparent logo](../assets/paxri-light.svg) in light mode. The generator reuses the original paths with darker fills. Dark mode and the Linux launcher use the original SVG. The app renders each logo at its on-screen pixel size and caches it by theme and size.

Desktop and Android share the device icons in `crates/paxri-ui/src/components/platform/`. The app embeds these SVGs as monochrome masks and uses the surrounding text color. Check new designs at 14, 18 and 25 pixels in both themes.

## Android APK

To build the development APK, install JDK 17, Python 3, Android SDK Platform 35, Build Tools 35.0.0 and the NDK (tested with r26b). Set `ANDROID_HOME` to the SDK directory and `ANDROID_NDK_HOME` to the NDK directory. From the repository root run:

```sh
rustup target add aarch64-linux-android
cargo install cargo-ndk --locked
python3 mobile/android/build.py
adb install -r dist/android/paxri-android-arm64.apk
```

After building the native CLI and gateway, run `PAXRI_TEST_CLI="$PWD/target/debug/paxri" cargo test --locked -p paxri-embedded --lib -- --include-ignored` on Linux to test the embedded listener with a paired desktop gateway.

The build compiles both `paxri-android` and `paxri-cli` for ARM64 with 16 KB segment alignment. The APK contains `libpaxri_android.so` and the position-independent executable `libpaxri_cli.so` in `lib/arm64-v8a/`. The installer extracts both into the app’s native library directory.

On ARM64 Linux, the SDK tools must also run on the build host. If you already have an NDK cross toolchain, set `CC_aarch64_linux_android`, `CXX_aarch64_linux_android`, and `CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER` to its compiler drivers. With an explicit linker the packaging script invokes Cargo directly.

Android shares the root `Cargo.lock` with the desktop and headless packages. The APK builder selects `paxri-android` and uses the `android-dev` Cargo profile by default. Published APKs use `android-release`, a size-optimized profile for the ARM64 native library.

Before setting up the toolchain, Android CI restores the AAR and JAR cache, checks the files against the SHA-256 digests in [jvm-dependencies.json](../mobile/android/jvm-dependencies.json), and downloads any missing or invalid files. On a cache miss, CI saves the verified files before building the APK. The cache key uses the manifest, so unrelated code or Cargo dependency changes do not invalidate it. The cache does not include build outputs or signing keys.

Run `python3 mobile/android/build.py --fetch-dependencies` to prepare these files locally without the Android SDK or Rust. Update the verifier AAR in the manifest if `rustls-platform-verifier-android` changes in `Cargo.lock`.

Android CI uses SDK Platform 35, Build Tools 35.0.0 and NDK r27d (`27.3.13750724`). It uses the copies on the runner when available and runs `sdkmanager` only for missing packages.

The Android Rust cache stores Cargo registry and Git downloads, patched sources under `target/android/patched-sources/`, and compiled dependencies under `target/android/cargo/`. The Android development profile optimizes text shaping and glyph rasterization used when opening a terminal or settings page for the first time. The `android-dev` and `android-release` profiles have separate cache keys. The keys also separate toolchains and NDK versions. Cargo still checks what needs rebuilding. Local workspace crates and the final native library can rebuild on a fresh checkout, and CI always packages the APK again. The Rust cache does not include APKs or signing keys.

The desktop and Android terminals embed the same Cascadia Mono PL subset. Ordinary text uses the selected or system monospace font. Box drawing, blocks, Braille and common prompt symbols use the bundled face. The renderer fits box drawing, block elements and the four basic Powerline separators to the terminal grid at the selected line height and zoom. Other scripts and emoji use the installed system fonts. The [wgpu renderer](../compat/gpui_renderer_wgpu/LOCAL_CHANGES.md) uses Skrifa and tiny-skia for COLR v1 glyphs. Swash handles bitmap and COLR v0 emoji. Android also checks for a separate font for flags.

To regenerate the subset, run `python3 crates/paxri-ui/fonts/subset.py /path/to/CascadiaMonoPL-Regular.ttf` with fontTools and the static Regular face from Cascadia Code v2407.24. The APK and desktop packages include the SIL Open Font License. [Upstream font release](https://github.com/microsoft/cascadia-code/releases/tag/v2407.24)

The `android-signing` GitHub Actions environment allows only the `main` branch. It stores `ANDROID_KEYSTORE_BASE64` (the base64-encoded PKCS#12 keystore with alias `paxri-release`) and `ANDROID_KEYSTORE_PASSWORD`. Main builds sign the APK and check its certificate SHA-256 against the public fingerprint in the workflow before uploading it. Pull requests and builds on other branches use a development key. To restore release signing in another repository, configure the same secrets from the original keystore and password. [Build workflow](../.github/workflows/builds.yml)

## Download a build

For a stable build use the [latest release](../../../releases/latest). For a development build use the `dev` prerelease or an Actions run. Actions serves the original `.zip`, `.tar.gz`, or `.apk` file directly. The `paxri-build-info` artifact groups `SHA256SUMS`, `compose.yaml`, and the `build.env` file that pins the gateway image to the same commit. Main builds also record the multi-platform image digest there.

For example, to download and verify the current ARM64 musl package from the repository checkout:

```sh
gh release download dev --pattern paxri-linux-arm64-musl.tar.gz --pattern SHA256SUMS --dir download
(cd download && sha256sum -c --ignore-missing SHA256SUMS)
```

## Docker images

Full builds upload offline Docker images for Linux AMD64 and ARM64. The Docker jobs wait for the native jobs and package `paxri` and `paxri-gateway` from the matching Linux glibc archive in the same run. They do not download Cargo dependencies or compile Rust again. A local `docker build .` still compiles from source and reuses Cargo downloads and compiled artifacts on the same BuildKit builder.

A successful run on `main` also publishes a multi-platform image to GHCR. Use `ghcr.io/99percentpeople/paxri:dev` for the most recently packaged main build. Use `sha-<full Git commit>` or the run's `build.env` to select a particular build. [Installation and offline loading](installation.md)
