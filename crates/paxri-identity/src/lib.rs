//! Persistent iroh identities. Only managed profiles upgrade legacy seed files.
use std::{
    fs::{self, File},
    io::{ErrorKind, Read, Write},
    path::Path,
};

use anyhow::{Context, Result, ensure};
use iroh_base::SecretKey;
use tempfile::NamedTempFile;
use zeroize::Zeroizing;

mod keyring;
#[cfg(windows)]
mod windows;

use keyring::Access;
use keyring_core::Entry;

const PREFIX: &str = "paxri-keyring-v1:";
type Lookup<'a> = dyn Fn(&str, Access) -> Result<Option<Entry>> + Sync + 'a;

fn decode(bytes: &[u8], lookup: &Lookup<'_>) -> Result<SecretKey> {
    // A truncated reference must never be interpreted as a fresh 32-byte seed.
    if !bytes.starts_with(PREFIX.as_bytes()) {
        return Ok(SecretKey::from_bytes(
            bytes.try_into().context("invalid device key length")?,
        ));
    }
    let reference = std::str::from_utf8(&bytes[PREFIX.len()..])?;
    let (id, public) = reference
        .split_once(':')
        .context("invalid device key reference")?;
    ensure!(
        id.len() == 32
            && public.len() == 64
            && id
                .bytes()
                .chain(public.bytes())
                .all(|b| b.is_ascii_hexdigit()),
        "invalid device key reference"
    );
    let entry = lookup(id, Access::Open)?.context("device credential store unavailable")?;
    let seed = Zeroizing::new(
        entry
            .get_secret()
            .context("read device key from system store")?,
    );
    let key = SecretKey::from_bytes(seed.as_slice().try_into().context("invalid device seed")?);
    ensure!(
        key.public().to_string() == public,
        "device key identity mismatch"
    );
    Ok(key)
}

fn read_key(path: &Path) -> Result<Zeroizing<Vec<u8>>> {
    // The Windows gateway locks the byte at EOF. A read-to-end operation can
    // overlap that byte even when all the key data is readable.
    let mut file = File::open(path)?;
    let len = file.metadata()?.len();
    ensure!(
        len == 32 || len == (PREFIX.len() + 32 + 1 + 64) as u64,
        "invalid device key length"
    );
    let mut bytes = Zeroizing::new(vec![0; len as usize]);
    file.read_exact(&mut bytes)?;
    ensure!(
        file.metadata()?.len() == len,
        "device key changed while reading"
    );
    Ok(bytes)
}

pub fn load(path: &Path) -> Result<SecretKey> {
    let bytes = read_key(path).with_context(|| format!("read device key {}", path.display()))?;
    decode(&bytes, &keyring::entry).with_context(|| format!("load device key {}", path.display()))
}

pub fn init(path: &Path) -> Result<SecretKey> {
    initialize(path, &keyring::entry)
        .with_context(|| format!("initialize device key {}", path.display()))
}

// Every writer uses its own random account. A failed migration or a lost
// persist_noclobber race can safely remove only that writer's new credential.
struct PendingEntry(Option<Entry>);

impl Drop for PendingEntry {
    fn drop(&mut self) {
        if let Some(entry) = self.0.take() {
            let _ = entry.delete_credential();
        }
    }
}

fn initialize(path: &Path, lookup: &Lookup<'_>) -> Result<SecretKey> {
    let (key, existing) = match fs::symlink_metadata(path) {
        Ok(meta) => {
            let bytes = read_key(path)?;
            let key = decode(&bytes, lookup)?;
            if bytes.starts_with(PREFIX.as_bytes())
                || !meta.is_file()
                || meta.permissions().readonly()
            {
                return Ok(key);
            }
            // Do not break hard links or replace another account's identity.
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                if meta.nlink() != 1 {
                    return Ok(key);
                }
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                if meta.uid() != rustix::process::geteuid().as_raw() {
                    return Ok(key);
                }
            }
            // A running gateway holds this lock. Defer migration until next start.
            let file = File::open(path)?;
            #[cfg(windows)]
            if windows::file_info(&file)?.nNumberOfLinks != 1 {
                return Ok(key);
            }
            match file.try_lock() {
                Ok(()) => {}
                Err(fs::TryLockError::WouldBlock) => return Ok(key),
                Err(e) => return Err(e).context("lock device key for migration"),
            }
            (key, Some(file))
        }
        Err(err) if err.kind() == ErrorKind::NotFound => (SecretKey::generate(), None),
        Err(err) => return Err(err).context("inspect device key"),
    };
    let mut nonce = [0; 16];
    getrandom::fill(&mut nonce).map_err(|e| anyhow::anyhow!("{e}"))?;
    let id = hex::encode(nonce);
    let entry = lookup(&id, Access::Create).context("open device credential store")?;
    if existing.is_some() && entry.is_none() {
        return Ok(key);
    }
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut file = NamedTempFile::new_in(parent).context("create private key file")?;
    let seed = Zeroizing::new(key.to_bytes());
    let mut pending = PendingEntry(None);
    if let Some(entry) = entry {
        entry
            .set_secret(&seed[..])
            .context("save device key to system store")?;
        pending.0 = Some(entry);
        write!(file, "{PREFIX}{id}:{}", key.public())?;
    } else {
        file.write_all(&seed[..])?;
    }
    file.as_file().sync_all()?;
    let staged = read_key(file.path())?;
    ensure!(
        decode(&staged, lookup)?.public() == key.public(),
        "device key verification failed"
    );
    if let Some(mut original) = existing {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let locked = original.metadata()?;
            let current = fs::symlink_metadata(path)?;
            ensure!(
                current.nlink() == 1
                    && (current.dev(), current.ino()) == (locked.dev(), locked.ino()),
                "device key replaced during migration"
            );
        }
        #[cfg(windows)]
        {
            let locked = windows::file_info(&original)?;
            let current = windows::file_info(&File::open(path)?)?;
            ensure!(
                current.nNumberOfLinks == 1
                    && current.dwVolumeSerialNumber == locked.dwVolumeSerialNumber
                    && current.nFileIndexHigh == locked.nFileIndexHigh
                    && current.nFileIndexLow == locked.nFileIndexLow,
                "device key replaced during migration"
            );
        }
        let mut current = Zeroizing::new(Vec::new());
        original.read_to_end(&mut current)?;
        ensure!(
            current.as_slice() == &seed[..],
            "device key changed during migration"
        );
        #[cfg(windows)]
        windows::replace_locked(file, path).context("replace device key")?;
        #[cfg(not(windows))]
        file.persist(path)
            .map_err(|e| e.error)
            .context("replace device key")?;
    } else {
        match file.persist_noclobber(path) {
            Ok(_) => {}
            Err(err) if err.error.kind() == ErrorKind::AlreadyExists => {
                return decode(&read_key(path)?, lookup);
            }
            Err(err) => return Err(err.error).context("save device key"),
        }
    }
    // The reference is visible now, even if the directory sync fails.
    pending.0.take();
    #[cfg(unix)]
    File::open(parent)?.sync_all()?;
    Ok(key)
}

#[cfg(test)]
mod tests;
