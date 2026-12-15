use super::*;
use keyring_core::{CredentialStore, mock};
use std::sync::Arc;
use tempfile::tempdir;

fn unavailable(_: &str, _: Access) -> Result<Option<Entry>> {
    Ok(None)
}

fn mock_lookup(store: &Arc<CredentialStore>) -> impl Fn(&str, Access) -> Result<Option<Entry>> {
    move |id, _| Ok(Some(Entry::new_in_store(store, "test", id)?))
}

fn count_keys(store: &Arc<CredentialStore>) -> usize {
    store
        .search(&Default::default())
        .unwrap()
        .iter()
        .filter(|entry| entry.get_secret().is_ok())
        .count()
}

#[test]
fn migrate_once_preserving_the_full_public_key() -> Result<()> {
    let dir = tempdir()?;
    let path = dir.path().join("device.key");
    let store: Arc<CredentialStore> = mock::Store::new()?;
    let lookup = mock_lookup(&store);
    let key = initialize(&path, &unavailable)?;
    assert_eq!(fs::read(&path)?, key.to_bytes());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(fs::metadata(&path)?.permissions().mode() & 0o777, 0o600);
    }
    assert_eq!(initialize(&path, &lookup)?.public(), key.public());
    let reference = fs::read_to_string(&path)?;
    let id = reference
        .strip_prefix(PREFIX)
        .unwrap()
        .split_once(':')
        .unwrap()
        .0;
    assert_eq!(reference, format!("{PREFIX}{id}:{}", key.public()));
    assert_eq!(
        lookup(id, Access::Open)?.unwrap().get_secret()?,
        key.to_bytes()
    );
    assert_eq!(initialize(&path, &lookup)?.public(), key.public());
    assert_eq!(fs::read_to_string(&path)?, reference);
    let other = initialize(&dir.path().join("other.key"), &lookup)?;
    assert_ne!(other.public(), key.public());
    assert_eq!(count_keys(&store), 2);
    Ok(())
}

#[test]
fn failed_writes_and_readback_preserve_original_and_cleanup() -> Result<()> {
    let dir = tempdir()?;
    let path = dir.path().join("device.key");
    let store: Arc<CredentialStore> = mock::Store::new()?;
    for failure in [Access::Create, Access::Open] {
        let lookup = |id: &str, access| {
            ensure!(access != failure, "locked");
            mock_lookup(&store)(id, access)
        };
        assert!(initialize(&path, &lookup).is_err());
        assert!(!path.exists());
        let seed = SecretKey::generate().to_bytes();
        fs::write(&path, seed)?;
        assert!(initialize(&path, &lookup).is_err());
        assert_eq!(fs::read(&path)?, seed);
        fs::remove_file(&path)?;
        assert_eq!(fs::read_dir(dir.path())?.count(), 0);
        assert_eq!(count_keys(&store), 0);
    }
    Ok(())
}

#[test]
fn missing_locked_or_wrong_credentials_never_rotate_the_identity() -> Result<()> {
    let dir = tempdir()?;
    let path = dir.path().join("device.key");
    let store: Arc<CredentialStore> = mock::Store::new()?;
    let lookup = mock_lookup(&store);
    initialize(&path, &lookup)?;
    let original = fs::read(&path)?;
    assert!(initialize(&path, &unavailable).is_err());
    assert!(initialize(&path, &|_, _| anyhow::bail!("locked")).is_err());
    let entry = store.search(&Default::default())?.pop().unwrap();
    for seed in [vec![0; 32], vec![0; 31]] {
        entry.set_secret(&seed)?;
        assert!(initialize(&path, &lookup).is_err());
    }
    entry.delete_credential()?;
    assert!(initialize(&path, &lookup).is_err());
    assert_eq!(fs::read(&path)?, original);
    assert_eq!(count_keys(&store), 0);
    Ok(())
}

#[test]
fn damaged_references_never_become_legacy_seeds() -> Result<()> {
    let dir = tempdir()?;
    let path = dir.path().join("device.key");
    let store: Arc<CredentialStore> = mock::Store::new()?;
    let lookup = mock_lookup(&store);
    initialize(&path, &lookup)?;
    let original = fs::read(&path)?;
    for length in 0..original.len() {
        fs::write(&path, &original[..length])?;
        assert!(initialize(&path, &lookup).is_err());
        assert_eq!(fs::read(&path)?, &original[..length]);
    }
    for index in [0, PREFIX.len(), original.len() - 1] {
        let mut bad = original.clone();
        bad[index] ^= 1;
        fs::write(&path, &bad)?;
        assert!(initialize(&path, &lookup).is_err());
        assert_eq!(fs::read(&path)?, bad);
    }
    assert_eq!(count_keys(&store), 1);
    Ok(())
}

#[cfg(unix)]
#[test]
fn migration_respects_gateway_locks_and_linked_files() -> Result<()> {
    let dir = tempdir()?;
    let path = dir.path().join("device.key");
    let key = initialize(&path, &unavailable)?;
    let locked = |_: &str, _| anyhow::bail!("should not access the keyring");
    let lock = File::open(&path)?;
    lock.try_lock()?;
    assert_eq!(initialize(&path, &locked)?.public(), key.public());
    drop(lock);
    let link = dir.path().join("other");
    std::os::unix::fs::symlink(&path, &link)?;
    initialize(&link, &locked)?;
    assert!(link.is_symlink());
    fs::remove_file(&link)?;
    fs::hard_link(&path, &link)?;
    initialize(&path, &locked)?;
    assert_eq!(fs::read(&path)?, key.to_bytes());
    Ok(())
}

#[test]
fn concurrent_creators_leave_one_live_credential() -> Result<()> {
    let dir = tempdir()?;
    let path = dir.path().join("device.key");
    let store: Arc<CredentialStore> = mock::Store::new()?;
    let start = std::sync::Barrier::new(4);
    let lookup = |id: &str, access| {
        if access == Access::Create {
            start.wait();
        }
        mock_lookup(&store)(id, access)
    };
    std::thread::scope(|scope| {
        let jobs = (0..4)
            .map(|_| scope.spawn(|| initialize(&path, &lookup).map(|k| k.public())))
            .collect::<Vec<_>>();
        let keys = jobs
            .into_iter()
            .map(|job| job.join().unwrap())
            .collect::<Result<Vec<_>>>()?;
        assert!(keys.iter().all(|id| *id == keys[0]));
        Ok::<_, anyhow::Error>(())
    })?;
    assert_eq!(count_keys(&store), 1);
    assert_eq!(fs::read_dir(dir.path())?.count(), 1);
    Ok(())
}

#[cfg(windows)]
#[test]
fn running_gateway_allows_identity_reads_but_defers_migration() -> Result<()> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::LockFile;

    fn gateway_lock(path: &Path) -> Result<File> {
        let file = File::open(path)?;
        let eof = file.metadata()?.len().try_into()?;
        // Same exclusive byte as the gateway. The file owns the handle and lock.
        if unsafe { LockFile(file.as_raw_handle(), eof, 0, 1, 0) } == 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        Ok(file)
    }

    let dir = tempdir()?;
    let path = dir.path().join("device.key");
    let store: Arc<CredentialStore> = mock::Store::new()?;
    let lookup = mock_lookup(&store);
    let id = initialize(&path, &unavailable)?.public();
    let lock = gateway_lock(&path)?;
    assert_eq!(load(&path)?.public(), id);
    assert_eq!(initialize(&path, &lookup)?.public(), id);
    assert_eq!(count_keys(&store), 0);
    drop(lock);

    assert_eq!(initialize(&path, &lookup)?.public(), id);
    let _lock = gateway_lock(&path)?;
    assert_eq!(initialize(&path, &lookup)?.public(), id);
    assert_eq!(count_keys(&store), 1);
    Ok(())
}

#[cfg(windows)]
#[test]
fn blocked_replacement_preserves_seed_and_cleans_up_staged_credential() -> Result<()> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;

    let dir = tempdir()?;
    let path = dir.path().join("device.key");
    let key = SecretKey::generate();
    fs::write(&path, key.to_bytes())?;
    let store: Arc<CredentialStore> = mock::Store::new()?;
    let lookup = mock_lookup(&store);
    // Simulate a reader that disallows deletion, unlike the gateway's own lock.
    let reader = File::options()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .open(&path)?;
    let error = initialize(&path, &lookup)
        .err()
        .expect("replacement should fail");
    assert_eq!(error.to_string(), "replace device key");
    assert_eq!(fs::read(&path)?, key.to_bytes());
    assert_eq!(fs::read_dir(dir.path())?.count(), 1);
    assert_eq!(count_keys(&store), 0);
    drop(reader);
    assert_eq!(initialize(&path, &lookup)?.public(), key.public());
    Ok(())
}

#[cfg(windows)]
#[test]
fn credential_manager_round_trip_is_local_to_this_machine() -> Result<()> {
    let dir = tempdir()?;
    let path = dir.path().join("device.key");
    let key = SecretKey::generate();
    fs::write(&path, key.to_bytes())?;
    assert_eq!(init(&path)?.public(), key.public());
    let reference = fs::read_to_string(&path)?;
    let id = reference
        .strip_prefix(PREFIX)
        .unwrap()
        .split_once(':')
        .unwrap()
        .0;
    let entry = keyring::entry(id, Access::Open)?.unwrap();
    assert_eq!(entry.get_attributes()?["persistence"], "Local");
    assert_eq!(load(&path)?.public(), key.public());
    entry.delete_credential()?;
    assert!(init(&path).is_err());
    Ok(())
}
