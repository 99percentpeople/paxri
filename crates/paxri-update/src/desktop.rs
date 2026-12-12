//! Stage a signed distribution on the installation volume. Only the shipped programs are replaced.
use super::{Download, package};
use anyhow::{Context, Result, ensure};
use std::{
    env,
    fs::{self, File},
    path::{Path, PathBuf},
    process::Command,
};
use tempfile::TempDir;

#[cfg(windows)]
const FILES: &[&str] = &[
    "conpty.dll",
    "OpenConsole.exe",
    "paxri.exe",
    "paxri-gateway.exe",
    "paxri-gui.exe",
];
#[cfg(target_os = "macos")]
const FILES: &[&str] = &["paxri.app"];
#[cfg(not(any(windows, target_os = "macos")))]
const FILES: &[&str] = &["paxri", "paxri-gateway", "paxri-gui"];

pub fn command(exe: &Path) -> Command {
    #[allow(unused_mut)]
    let mut child = Command::new(exe);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        child.creation_flags(0x08000000); // CREATE_NO_WINDOW
    }
    child
}

fn extract(archive: &Path, dir: &Path) -> Result<PathBuf> {
    #[cfg(windows)]
    let tar =
        PathBuf::from(env::var_os("SystemRoot").context("Missing SystemRoot")?).join("System32/tar.exe");
    #[cfg(unix)]
    let tar = if Path::new("/usr/bin/tar").exists() {
        PathBuf::from("/usr/bin/tar")
    } else {
        PathBuf::from("/bin/tar")
    };
    let mut unpack = command(&tar);
    unpack.env_remove("TAR_OPTIONS").env_remove("GZIP");
    #[cfg(unix)]
    unpack.env("PATH", "/usr/bin:/bin");
    let result = unpack
        .arg(if cfg!(windows) { "-xf" } else { "-xzf" })
        .arg(archive)
        .arg("-C")
        .arg(dir)
        .output()
        .context("Run the system tar utility")?;
    ensure!(result.status.success(), "Could not extract update");
    #[cfg(windows)]
    let root = dir.to_owned();
    #[cfg(unix)]
    let root = dir.join(package().unwrap().strip_suffix(".tar.gz").unwrap());
    #[cfg(not(any(windows, target_os = "macos")))]
    let root = root.join("bin");
    Ok(root)
}

fn programs(root: &Path) -> PathBuf {
    if cfg!(target_os = "macos") {
        root.join("paxri.app/Contents/MacOS")
    } else {
        root.to_owned()
    }
}

fn validate(root: &Path, version: &str) -> Result<()> {
    for name in FILES {
        let kind = root.join(name).symlink_metadata()?.file_type();
        ensure!(
            if *name == "paxri.app" {
                kind.is_dir()
            } else {
                kind.is_file()
            },
            "Invalid {name}"
        );
    }
    #[cfg(target_os = "macos")]
    ensure!(
        Command::new("/usr/bin/codesign")
            .args(["--verify", "--deep", "--strict"])
            .arg(root.join("paxri.app"))
            .status()?
            .success(),
        "Invalid application bundle signature"
    );
    for name in ["paxri", "paxri-gateway", "paxri-gui"] {
        let exe = programs(root).join(format!("{name}{}", env::consts::EXE_SUFFIX));
        let check = command(&exe)
            .arg("--version")
            .output()
            .with_context(|| format!("Check {name}"))?;
        ensure!(
            check.status.success()
                && String::from_utf8_lossy(&check.stdout).split_whitespace().last() == Some(version),
            "Unexpected {name} version"
        );
    }
    Ok(())
}

pub struct Prepared {
    live: PathBuf,
    staged: PathBuf,
    scratch: TempDir,
    _lock: File,
}

impl Prepared {
    pub fn new(download: &Download) -> Result<Self> {
        let exe = env::current_exe()?.canonicalize()?;
        let mut live = exe.parent().context("Missing installation directory")?.to_owned();
        if cfg!(target_os = "macos") {
            live = live
                .ancestors()
                .nth(3)
                .context("Expected a paxri.app bundle")?
                .to_owned();
        }
        ensure!(
            programs(&live).join(format!("paxri-gui{}", env::consts::EXE_SUFFIX)) == exe,
            "Update the complete Paxri installation manually"
        );
        Self::stage(live, download)
    }

    fn stage(live: PathBuf, download: &Download) -> Result<Self> {
        ensure!(
            Some(download.release.name) == package(),
            "Incorrect update platform"
        );
        let lock = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(live.join(".paxri-update.lock"))
            .context("This installation needs a manual update")?;
        lock.try_lock().context("Another update is in progress")?;
        let scratch = tempfile::Builder::new()
            .prefix(".paxri-update-")
            .tempdir_in(&live)?;
        let unpack = scratch.path().join("new");
        fs::create_dir(&unpack)?;
        download.verify()?;
        let staged = extract(download.path(), &unpack)?;
        validate(&staged, &download.release.version)?;
        for name in FILES {
            let metadata = live
                .join(name)
                .symlink_metadata()
                .with_context(|| format!("Missing {name}. Install the complete archive first."))?;
            ensure!(!metadata.is_symlink(), "Cannot replace linked programs");
        }
        Ok(Self {
            live,
            staged,
            scratch,
            _lock: lock,
        })
    }

    /// A failed move or launch restores the old files in reverse order.
    pub fn activate(self, launch: impl FnOnce(&Path) -> Result<()>) -> Result<()> {
        let mut moved = Vec::new();
        let result = (|| {
            for name in FILES {
                let target = self.live.join(name);
                let backup = self.scratch.path().join(name);
                let new = self.staged.join(name);
                fs::rename(&target, &backup).with_context(|| format!("Cannot replace {name}"))?;
                moved.push((target.clone(), backup, new.clone()));
                fs::rename(&new, &target).with_context(|| format!("Cannot install {name}"))?;
            }
            launch(&programs(&self.live))
        })();
        if result.is_err() {
            let mut failed = false;
            for (live, old, new) in moved.into_iter().rev() {
                if live.exists() && fs::rename(&live, new).is_err() || fs::rename(&old, &live).is_err() {
                    failed = true;
                }
            }
            if failed {
                let backup = self.scratch.keep();
                return result.context(format!("Restore the remaining files from {}", backup.display()));
            }
        }
        // A running Windows executable can be renamed, but cannot always be deleted
        // until its process exits. Never mark an incomplete rollback for cleanup.
        #[cfg(windows)]
        if result.is_ok() {
            let path = self.scratch.path().to_owned();
            if self.scratch.close().is_err() && path.is_dir() {
                let _ = File::create(path.join(".retired"));
            }
        }
        result
    }
}

#[cfg(windows)]
pub fn clean_retired() {
    let Ok(exe) = env::current_exe().and_then(|exe| exe.canonicalize()) else {
        return;
    };
    let Some(bin) = exe.parent() else { return };
    let Ok(entries) = bin.read_dir() else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        if !entry.file_name().to_string_lossy().starts_with(".paxri-update-")
            || !entry.file_type().is_ok_and(|kind| kind.is_dir())
            || !path.canonicalize().is_ok_and(|real| real == path)
            || !path.join(".retired").is_file()
        {
            continue;
        }
        // Only remove known retired program names. An old CLI may still be mapped.
        let mut busy = false;
        for name in FILES {
            if let Err(error) = fs::remove_file(path.join(name)) {
                busy |= error.kind() != std::io::ErrorKind::NotFound;
            }
        }
        if !busy {
            let _ = fs::remove_file(path.join(".retired"));
            let _ = fs::remove_dir(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_install(failure: &str) {
        let live = tempfile::tempdir().unwrap();
        let scratch = tempfile::tempdir_in(live.path()).unwrap();
        let staged = scratch.path().join("new");
        fs::create_dir(&staged).unwrap();
        for name in FILES {
            fs::write(live.path().join(name), "old").unwrap();
            fs::write(staged.join(name), "new").unwrap();
        }
        let profile = live.path().join("config.toml");
        fs::write(&profile, "untouched").unwrap();
        if failure == "move" {
            fs::remove_file(staged.join(FILES.last().unwrap())).unwrap();
        }
        let update = Prepared {
            live: live.path().into(),
            staged,
            scratch,
            _lock: tempfile::tempfile().unwrap(),
        };
        let result = update.activate(|_| {
            for name in FILES {
                assert_eq!(fs::read(live.path().join(name))?, b"new");
            }
            ensure!(failure != "start", "test restart failed");
            Ok(())
        });
        assert_eq!(result.is_err(), !failure.is_empty());
        for name in FILES {
            assert_eq!(
                fs::read(live.path().join(name)).unwrap(),
                if failure.is_empty() { b"new" } else { b"old" }
            );
        }
        assert_eq!(fs::read(profile).unwrap(), b"untouched");
    }

    #[test]
    fn installs_as_one_set_and_rolls_back_partial_moves_or_failed_launches() {
        for fault in ["", "move", "start"] {
            test_install(fault);
        }
    }
}
