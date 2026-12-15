//! Select a credential store without changing the process-wide keyring default.
use anyhow::Result;
#[cfg(any(target_os = "linux", target_os = "android"))]
use anyhow::ensure;
use keyring_core::{CredentialStore, Entry};
use std::sync::Arc;

const SERVICE: &str = "org.paxri.device";

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Access {
    Create,
    Open,
}

pub(super) fn entry(id: &str, access: Access) -> Result<Option<Entry>> {
    let Some(store) = platform_store(id, access)? else {
        return Ok(None);
    };
    // Credential Manager otherwise defaults to roaming with the user's account.
    #[cfg(windows)]
    let entry = Entry::new_in_store_with_modifiers(
        &store,
        SERVICE,
        id,
        &[("persistence", "Local")].into(),
    )?;
    #[cfg(not(windows))]
    let entry = Entry::new_in_store(&store, SERVICE, id)?;
    Ok(Some(entry))
}

#[cfg(windows)]
fn platform_store(_: &str, _: Access) -> Result<Option<Arc<CredentialStore>>> {
    Ok(Some(windows_native_keyring_store::Store::new()?))
}

#[cfg(target_os = "android")]
fn platform_store(_: &str, access: Access) -> Result<Option<Arc<CredentialStore>>> {
    use android_native_keyring_store::Store;
    // android-activity initializes ndk-context before starting the embedded gateway.
    let config = [("name", SERVICE)].into();
    if access == Access::Open {
        ensure!(
            Store::exists(&config)?,
            "Android credential store is missing"
        );
    }
    Ok(Some(Store::new_with_configuration(&config)?))
}

#[cfg(target_os = "macos")]
fn platform_store(_: &str, access: Access) -> Result<Option<Arc<CredentialStore>>> {
    use security_framework::os::macos::keychain::{SecKeychain, SecPreferencesDomain};
    if access == Access::Create {
        if rustix::process::geteuid().is_root() {
            return Ok(None);
        }
        match SecKeychain::default_for_domain(SecPreferencesDomain::User) {
            Ok(_) => {}
            Err(e) if e.code() == -25307 => return Ok(None), // errSecNoDefaultKeychain
            Err(e) => return Err(e.into()),
        }
    }
    Ok(Some(apple_native_keyring_store::keychain::Store::new()?))
}

#[cfg(target_os = "linux")]
fn platform_store(id: &str, access: Access) -> Result<Option<Arc<CredentialStore>>> {
    use anyhow::Context;
    use secret_service::{EncryptionType, Error, blocking::SecretService};
    if access == Access::Create
        && (rustix::process::geteuid().is_root()
            || std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_none_or(|s| s.is_empty()))
    {
        return Ok(None);
    }
    // The generic backend can prompt to unlock or create collections. Check
    // availability first so a background gateway never waits for UI at login.
    let service = match SecretService::connect(EncryptionType::Dh) {
        Ok(service) => service,
        Err(Error::Unavailable) => return Ok(None),
        Err(Error::Zbus(zbus::Error::MethodError(name, ..)))
            if name.as_str() == "org.freedesktop.DBus.Error.ServiceUnknown" =>
        {
            return Ok(None);
        }
        Err(e) => return Err(e).context("connect to Secret Service"),
    };
    if access == Access::Create {
        let collection = service
            .get_default_collection()
            .context("open default Secret Service collection")?;
        match service.get_collection_by_alias("session") {
            Ok(session) => ensure!(
                session.collection_path != collection.collection_path,
                "the default Secret Service collection is temporary"
            ),
            Err(Error::NoResult) => {}
            Err(e) => return Err(e).context("check Secret Service session collection"),
        }
        ensure!(
            !collection.is_locked()?,
            "unlock the default Secret Service collection"
        );
    } else {
        let items = service.search_items([("service", SERVICE), ("username", id)].into())?;
        ensure!(
            items.locked.is_empty(),
            "unlock the Paxri device key in Secret Service"
        );
    }
    Ok(Some(zbus_secret_service_keyring_store::Store::new()?))
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "android",
    windows
)))]
fn platform_store(_: &str, _: Access) -> Result<Option<Arc<CredentialStore>>> {
    Ok(None)
}
