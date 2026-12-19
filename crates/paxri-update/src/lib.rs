//! Verify a channel-specific release before offering it. Never follow a URL from a manifest.
use anyhow::{Context, Result, bail, ensure};
use chrono::{DateTime, Datelike, Utc};
use ed25519_dalek::{Signature, VerifyingKey};
use paxri_config::gui::UpdateChannel;
use reqwest::{Client, StatusCode};
use semver::Version;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs::File,
    io::{Read, Write},
    path::Path,
    time::Duration,
};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
const BUILD_TIMESTAMP: Option<&str> = option_env!("PAXRI_BUILD_TIMESTAMP");
const RELEASES: &str = "https://github.com/99percentpeople/paxri/releases";
const PUBLIC_KEY: &str = include_str!("../public-key.hex");
const MAX_MANIFEST: usize = 32 * 1024;
const MAX_PACKAGE: u64 = 512 * 1024 * 1024;
const DOWNLOAD_PREFIX: &str = ".paxri-download-";

fn build_time(seconds: i64) -> Result<DateTime<Utc>> {
    DateTime::from_timestamp_secs(seconds)
        .filter(|time| seconds > 0 && time.year() <= 9999)
        .context("Invalid build timestamp")
}

pub fn installed_build_time() -> Option<DateTime<Utc>> {
    build_time(BUILD_TIMESTAMP?.parse().ok()?).ok()
}

pub fn package() -> Option<&'static str> {
    match (
        std::env::consts::OS,
        std::env::consts::ARCH,
        cfg!(target_env = "musl"),
    ) {
        ("windows", "x86_64", _) => Some("paxri-windows-x64.zip"),
        ("macos", "x86_64", _) => Some("paxri-macos-amd64.tar.gz"),
        ("macos", "aarch64", _) => Some("paxri-macos-arm64.tar.gz"),
        ("linux", "x86_64", false) => Some("paxri-linux-amd64-glibc.tar.gz"),
        ("linux", "aarch64", false) => Some("paxri-linux-arm64-glibc.tar.gz"),
        ("linux", "aarch64", true) => Some("paxri-linux-arm64-musl.tar.gz"),
        ("android", "aarch64", _) => Some("paxri-android-arm64.apk"),
        _ => None,
    }
}

#[derive(Deserialize)]
struct Envelope {
    signature: String,
    payload: String,
}

#[derive(Deserialize)]
struct Manifest {
    schema: u32,
    channel: UpdateChannel,
    version: String,
    build: u64,
    timestamp: Option<i64>,
    packages: BTreeMap<String, Package>,
}

#[derive(Clone, Debug, Deserialize)]
struct Package {
    sha256: String,
    size: u64,
}

#[derive(Clone, Debug)]
pub struct Release {
    pub version: String,
    pub build: u64,
    pub channel: UpdateChannel,
    timestamp: Option<DateTime<Utc>>,
    asset: Package,
    name: &'static str,
}

impl Release {
    pub fn label(&self) -> String {
        match self.timestamp {
            Some(time) => format!("dev {time}"),
            None => self.version.clone(),
        }
    }

    fn url(&self) -> String {
        let tag = if self.channel == UpdateChannel::Dev {
            "dev".to_owned()
        } else {
            format!("v{}", self.version)
        };
        format!("{RELEASES}/download/{tag}/{}", self.name)
    }
}

fn parse(
    data: &[u8],
    channel: UpdateChannel,
    key: &str,
    installed: &str,
    installed_timestamp: Option<&str>,
) -> Result<Option<Release>> {
    ensure!(data.len() <= MAX_MANIFEST, "Oversized update manifest");
    let envelope: Envelope = serde_json::from_slice(data).context("Invalid update manifest")?;
    let key = VerifyingKey::from_bytes(
        &hex::decode(key.trim())?
            .try_into()
            .ok()
            .context("Bad update key")?,
    )?;
    let signature = Signature::from_slice(&hex::decode(envelope.signature)?)?;
    key.verify_strict(envelope.payload.as_bytes(), &signature)
        .map_err(|_| anyhow::anyhow!("Invalid update signature"))?;
    let manifest: Manifest = serde_json::from_str(&envelope.payload)?;
    ensure!(
        manifest.schema == 1 && manifest.channel == channel,
        "Unexpected update channel or format"
    );
    let version = Version::parse(&manifest.version)?;
    let installed = Version::parse(installed)?;
    ensure!(
        version.pre.is_empty() && version.build.is_empty() && manifest.build > 0,
        "Invalid release version"
    );
    let timestamp = match channel {
        UpdateChannel::Stable if version > installed => None,
        UpdateChannel::Dev if version >= installed => {
            // Legacy manifests have only a run ID, which is not a timestamp.
            let Some(seconds) = manifest.timestamp else { return Ok(None) };
            let candidate = build_time(seconds)?;
            let newer = match installed_timestamp {
                Some(value) => candidate > build_time(value.parse()?)?,
                // A source build has no known position within its version.
                None => version > installed,
            };
            if !newer {
                return Ok(None);
            }
            Some(candidate)
        }
        _ => return Ok(None),
    };
    let name = package().context("No package for this platform")?;
    let asset = manifest
        .packages
        .get(name)
        .context("Missing platform package")?
        .clone();
    ensure!(
        (1..=MAX_PACKAGE).contains(&asset.size) && hex::decode(&asset.sha256)?.len() == 32,
        "Invalid update metadata"
    );
    Ok(Some(Release {
        version: manifest.version,
        build: manifest.build,
        channel,
        timestamp,
        asset,
        name,
    }))
}

fn client() -> Result<Client> {
    let _ = rustls::crypto::ring::default_provider().install_default();
    Ok(Client::builder()
        .https_only(true)
        .user_agent(concat!("paxri/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(10))
        .read_timeout(Duration::from_secs(30))
        .build()?)
}

pub async fn check(channel: UpdateChannel) -> Result<Option<Release>> {
    let path = match channel {
        UpdateChannel::Stable => "latest/download",
        UpdateChannel::Dev => "download/dev",
    };
    let mut response = client()?
        .get(format!("{RELEASES}/{path}/update.json"))
        .timeout(Duration::from_secs(25))
        .send()
        .await?;
    if response.status() == StatusCode::NOT_FOUND {
        bail!("No signed updates published for this channel yet.");
    }
    response.error_for_status_ref()?;
    let mut data = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        ensure!(
            data.len() + chunk.len() <= MAX_MANIFEST,
            "Oversized update manifest"
        );
        data.extend_from_slice(&chunk);
    }
    parse(&data, channel, PUBLIC_KEY, VERSION, BUILD_TIMESTAMP)
}

/// Keep the download private and remove it when the user changes channels or exits.
#[derive(Debug)]
pub struct Download {
    pub release: Release,
    file: tempfile::TempPath,
}

impl Download {
    pub fn path(&self) -> &Path {
        &self.file
    }

    pub fn verify(&self) -> Result<()> {
        let mut file = File::open(self.path()).context("Open downloaded update")?;
        let asset = &self.release.asset;
        if file.metadata()?.len() == asset.size {
            let mut hash = Sha256::new();
            let mut buf = [0; 65536];
            loop {
                let n = file.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                hash.update(&buf[..n]);
            }
            if hash_matches(asset, hash) {
                return Ok(());
            }
        }
        // Never offer a corrupt package for a second installation attempt.
        drop(file);
        let _ = std::fs::remove_file(self.path());
        bail!("The downloaded update is damaged. Download it again.");
    }
}

fn hash_matches(asset: &Package, hash: Sha256) -> bool {
    hex::encode(hash.finalize()) == asset.sha256
}

pub async fn download(
    release: Release,
    dir: Option<&Path>,
    mut progress: impl FnMut(u8),
) -> Result<Download> {
    let mut response = client()?
        .get(release.url())
        .timeout(Duration::from_secs(600))
        .send()
        .await?
        .error_for_status()?;
    let mut builder = tempfile::Builder::new();
    builder
        .prefix(DOWNLOAD_PREFIX)
        .suffix(if cfg!(target_os = "android") {
            ".apk"
        } else {
            ".pkg"
        });
    let mut file = match dir {
        Some(dir) => builder.tempfile_in(dir)?,
        None => builder.tempfile()?,
    };
    let mut hash = Sha256::new();
    let mut size = 0;
    let mut last = 0;
    while let Some(chunk) = response.chunk().await? {
        size += chunk.len() as u64;
        ensure!(size <= release.asset.size, "Update larger than expected");
        file.write_all(&chunk)?;
        hash.update(&chunk);
        let percent = (100 * size / release.asset.size) as u8;
        if percent != last {
            progress(percent);
            last = percent;
        }
    }
    ensure!(size == release.asset.size, "Incomplete update");
    ensure!(hash_matches(&release.asset, hash), "Update checksum mismatch");
    file.as_file().sync_all()?;
    Ok(Download { release, file: file.into_temp_path() })
}

/// Android can end the process during installation without dropping the TempPath.
/// Run once per process, before the first activity can start a download.
#[cfg(any(target_os = "android", test))]
pub fn clean_android_downloads(dir: &Path) {
    let Ok(entries) = dir.read_dir() else { return };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if let Some(id) = name.to_str().and_then(|s| s.strip_prefix(DOWNLOAD_PREFIX))
            .and_then(|s| s.strip_suffix(".apk"))
            && id.len() == 6 && id.bytes().all(|b| b.is_ascii_alphanumeric())
            && entry.file_type().is_ok_and(|kind| kind.is_file())
        {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

#[cfg(not(target_os = "android"))]
pub mod desktop;

#[cfg(test)]
mod tests {
    use super::*;
    use UpdateChannel::{Dev, Stable};
    use ed25519_dalek::{Signer, SigningKey};
    use serde_json::json;

    fn fixture(channel: &str, version: &str, run_id: u64, timestamp: Option<i64>) -> (Vec<u8>, String) {
        // Deliberately unrelated to the production key.
        let key = SigningKey::from_bytes(&[7; 32]);
        let mut payload = json!({
            "schema": 1, "channel": channel, "build": run_id, "version": version,
            "packages": { (package().unwrap()): { "size": 3, "sha256": hex::encode(Sha256::digest(b"abc")) } }
        });
        if let Some(seconds) = timestamp {
            payload["timestamp"] = json!(seconds);
        }
        let payload = payload.to_string();
        let sig: Signature = key.sign(payload.as_bytes());
        (
            json!({"payload": payload, "signature": hex::encode(sig.to_bytes())})
                .to_string()
                .into_bytes(),
            hex::encode(key.verifying_key().to_bytes()),
        )
    }

    #[test]
    fn verifies_before_trusting_metadata_and_pins_the_download() {
        let (data, key) = fixture("stable", "0.10.0", 5, None);
        let item = parse(&data, Stable, &key, "0.9.0", Some("6")).unwrap().unwrap();
        assert_eq!(
            item.url(),
            format!("{RELEASES}/download/v0.10.0/{}", package().unwrap())
        );
        assert!(parse(&data, Dev, &key, "0.9.0", None).is_err());
        assert!(parse(&data, Stable, PUBLIC_KEY, "0.9.0", None).is_err());
        let changed = String::from_utf8(data).unwrap().replace("0.10.0", "0.11.0");
        assert!(parse(changed.as_bytes(), Stable, &key, "0.9.0", None).is_err());
        assert!(parse(&vec![0; MAX_MANIFEST + 1], Stable, &key, "0.9.0", None).is_err());
    }

    #[test]
    fn stable_requires_a_higher_release_version() {
        let (stable, key) = fixture("stable", "0.1.0", 3, None);
        assert!(parse(&stable, Stable, &key, "0.1.0", Some("2")).unwrap().is_none());
        assert!(parse(&stable, Stable, &key, "0.2.0", None).unwrap().is_none());
        let (beta, _) = fixture("stable", "0.2.0-beta", 4, None);
        assert!(parse(&beta, Stable, &key, "0.1.0", None).is_err());
    }

    #[test]
    fn dev_orders_by_signed_timestamp_not_run_id() {
        let (dev, key) = fixture("dev", "0.1.0", 50_000_000_000, Some(1_797_661_800));
        assert!(parse(&dev, Stable, &key, "0.0.1", None).is_err());
        let item = parse(&dev, Dev, &key, "0.1.0", Some("1797661799")).unwrap().unwrap();
        assert_eq!(item.label(), "dev 2026-12-19 06:30:00 UTC");
        assert_eq!(
            item.url(),
            format!("{RELEASES}/download/dev/{}", package().unwrap())
        );
        for (version, time) in [
            ("0.1.0", "1797661800"), ("0.1.0", "1797661801"),
            ("0.0.1", "1797661801"), ("0.2.0", "1797661799"),
        ] {
            assert!(parse(&dev, Dev, &key, version, Some(time)).unwrap().is_none());
        }
        let (next, _) = fixture("dev", "0.1.0", 1, Some(1_797_661_801));
        assert!(parse(&next, Dev, &key, "0.1.0", Some("1797661800")).unwrap().is_some());
        let changed = String::from_utf8(dev).unwrap().replace("1797661800", "1797661802");
        assert!(parse(changed.as_bytes(), Dev, &key, "0.1.0", Some("1797661801")).is_err());
    }

    #[test]
    fn dev_does_not_guess_missing_or_invalid_build_times() {
        let (legacy, key) = fixture("dev", "0.1.0", 50_000_000_000, None);
        assert!(parse(&legacy, Dev, &key, "0.1.0", Some("1797661800")).unwrap().is_none());
        for bad in [0, -1, 1_797_661_800_000, i64::MAX] {
            let (invalid, _) = fixture("dev", "0.1.0", 123, Some(bad));
            assert!(parse(&invalid, Dev, &key, "0.1.0", None).is_err());
        }
        let (dev, _) = fixture("dev", "0.1.0", 123, Some(1_797_661_800));
        assert!(parse(&dev, Dev, &key, "0.1.0", Some("0")).is_err());
        assert!(parse(&dev, Dev, &key, "0.1.0", None).unwrap().is_none());
        assert!(parse(&dev, Dev, &key, "0.0.1", None).unwrap().is_some());
    }

    #[test]
    fn rechecks_the_private_file_before_installing() {
        let (data, key) = fixture("stable", "0.2.0", 3, None);
        let release = parse(&data, Stable, &key, "0.1.0", None).unwrap().unwrap();
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(b"abc").unwrap();
        let item = Download { release, file: file.into_temp_path() };
        item.verify().unwrap();
        std::fs::write(item.path(), b"bad").unwrap();
        assert!(item.verify().is_err());
        assert!(!item.path().exists());
        std::fs::write(item.path(), b"ab").unwrap();
        assert!(item.verify().is_err());
        assert!(!item.path().exists());
    }

    #[test]
    fn removes_only_abandoned_android_update_packages() {
        let dir = tempfile::tempdir().unwrap();
        let old = tempfile::Builder::new().prefix(DOWNLOAD_PREFIX).suffix(".apk")
            .tempfile_in(dir.path()).unwrap().into_temp_path();
        let keep = ["app.apk", ".paxri-download-abc123.pkg", ".paxri-download-backup1.apk"];
        for name in keep {
            std::fs::write(dir.path().join(name), b"keep").unwrap();
        }
        clean_android_downloads(dir.path());
        assert!(!old.exists());
        for name in keep {
            assert!(dir.path().join(name).is_file());
        }
    }
}
