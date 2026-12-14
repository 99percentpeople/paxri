//! Host-local interactive shells. An absolute path always identifies one executable.
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, env, path::{Path, PathBuf}};

/// The profile name is for display. Sessions always use the selected executable path.
pub type ShellProfiles = BTreeMap<String, String>;

pub const ANDROID_DEFAULT_SHELL: &str = "/system/bin/sh";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ShellProfile {
    pub name: String,
    pub path: String,
}

impl ShellProfile {
    pub fn validate(&self, profiles: &ShellProfiles, previous: Option<&Self>) -> Result<(), &'static str> {
        if self.name.is_empty() || self.name.trim() != self.name || self.name.chars().any(char::is_control) {
            return Err("Enter a profile name.");
        }
        Shell::custom(self.path.clone())?;
        for (name, path) in profiles {
            if previous.is_some_and(|old| &old.name == name) {
                continue;
            }
            if name == &self.name {
                return Err("A profile with this name already exists.");
            }
            if path == &self.path {
                return Err("A profile with this path already exists.");
            }
        }
        Ok(())
    }
}

pub(crate) fn read_profiles<'de, D: serde::Deserializer<'de>>(d: D) -> Result<ShellProfiles, D::Error> {
    let mut checked = ShellProfiles::new();
    for (name, path) in ShellProfiles::deserialize(d)? {
        let profile = ShellProfile { name, path };
        profile.validate(&checked, None).map_err(serde::de::Error::custom)?;
        checked.insert(profile.name, profile.path);
    }
    Ok(checked)
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub enum Shell {
    #[default]
    Default,
    #[cfg(target_os = "android")]
    Termux,
    Sh,
    Bash,
    Zsh,
    Fish,
    Dash,
    Mksh,
    BusyBox,
    Pwsh,
    PowerShell,
    Cmd,
    Custom(String),
}

const PRESETS: &[(Shell, &str)] = &[
    #[cfg(target_os = "android")]
    (Shell::Termux, "termux"),
    (Shell::Default, "default"), (Shell::Sh, "sh"), (Shell::Bash, "bash"),
    (Shell::Zsh, "zsh"), (Shell::Fish, "fish"), (Shell::Dash, "dash"),
    (Shell::Mksh, "mksh"), (Shell::BusyBox, "busybox"), (Shell::Pwsh, "pwsh"),
    (Shell::PowerShell, "powershell"), (Shell::Cmd, "cmd"),
];

impl TryFrom<String> for Shell {
    type Error = &'static str;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        if let Some((shell, _)) = PRESETS.iter().find(|(_, name)| *name == value) {
            return Ok(shell.clone());
        }
        Self::custom(value)
    }
}

impl From<Shell> for String {
    fn from(shell: Shell) -> Self {
        if let Shell::Custom(path) = shell {
            return path;
        }
        PRESETS.iter().find(|(item, _)| *item == shell).expect("named shell").1.to_owned()
    }
}

fn executable(path: &Path) -> bool {
    if !path.is_absolute() || !path.is_file() {
        return false;
    }
    #[cfg(unix)]
    return rustix::fs::access(path, rustix::fs::Access::EXEC_OK).is_ok();
    #[cfg(windows)]
    return path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("exe"));
}

// The Android host supplies package discovery. The CLI and desktop do not use JNI.
#[cfg(target_os = "android")]
pub static TERMUX_INSTALLED: std::sync::OnceLock<fn() -> bool> = std::sync::OnceLock::new();

impl Shell {
    pub fn custom(value: String) -> Result<Self, &'static str> {
        if !Path::new(&value).is_absolute() || value.chars().any(char::is_control) {
            return Err("Enter an absolute path to a shell executable.");
        }
        #[cfg(windows)]
        if !Path::new(&value).extension().is_some_and(|ext| ext.eq_ignore_ascii_case("exe")) {
            return Err("Choose an .exe file.");
        }
        Ok(Self::Custom(value))
    }

    pub fn label(&self) -> &str {
        match self {
            Self::Default if cfg!(target_os = "android") => "Default (sh)",
            Self::Default if cfg!(windows) => "Default (PowerShell)",
            Self::Default => "System default",
            #[cfg(target_os = "android")]
            Self::Termux => "Termux",
            Self::Sh => "sh",
            Self::Bash => "Bash",
            Self::Zsh => "Zsh",
            Self::Fish => "Fish",
            Self::Dash => "Dash",
            Self::Mksh => "mksh",
            Self::BusyBox => "BusyBox sh",
            Self::Pwsh => "PowerShell 7",
            Self::PowerShell => "Windows PowerShell",
            Self::Cmd => "Command Prompt",
            Self::Custom(path) => path,
        }
    }

    /// Resolve on the host. A built-in name takes precedence over an identically named profile.
    pub fn resolve(selector: &str, profiles: &ShellProfiles) -> Result<Self, &'static str> {
        let shell = if let Some(name) = selector.strip_prefix("profile:") {
            Self::custom(profiles.get(name).ok_or("Unknown shell profile. Use --list-shells.")?.clone())?
        } else if cfg!(target_os = "android") && selector == "sh" {
            Self::Default
        } else if let Ok(shell) = Self::try_from(selector.to_owned()) {
            shell
        } else {
            Self::custom(profiles.get(selector).ok_or("Unknown shell or profile. Use --list-shells.")?.clone())?
        };
        if !shell.is_available() {
            return Err("Requested shell is unavailable or not executable on this device.");
        }
        Ok(shell)
    }

    pub fn available() -> Vec<Self> {
        let mut choices = vec![Self::Default];
        #[cfg(target_os = "android")]
        if Self::Termux.is_available() {
            choices.push(Self::Termux);
        }
        let mut paths = Vec::new();
        // Android's default has a fixed path even though Default.program() is None.
        #[cfg(target_os = "android")]
        paths.push(PathBuf::from(ANDROID_DEFAULT_SHELL));
        for (shell, _) in PRESETS {
            if let Some(path) = shell.program() {
                paths.push(path);
                choices.push(shell.clone());
            }
        }
        let mut add = |path: PathBuf| {
            if !executable(&path) || paths.iter().any(|p| same_program(p, &path)) {
                return;
            }
            if let Some(text) = path.to_str()
                && let Ok(shell) = Self::custom(text.to_owned())
            {
                paths.push(path);
                choices.push(shell);
            }
        };
        #[cfg(unix)]
        if let Some(shell) = env::var_os("SHELL") {
            add(shell.into());
        }
        #[cfg(all(unix, not(target_os = "android")))]
        if let Ok(file) = std::fs::read_to_string("/etc/shells") {
            for line in file.lines() {
                let path = line.split('#').next().unwrap_or("").trim();
                if !matches!(Path::new(path).file_name().and_then(|n| n.to_str()), Some("false" | "nologin")) {
                    add(path.into());
                }
            }
        }
        // Probe known names only. Never run candidates or traverse whole directories.
        let path = env::var_os("PATH").unwrap_or_default();
        for dir in env::split_paths(&path).filter(|dir| dir.is_absolute()) {
            for name in ["sh", "bash", "zsh", "fish", "dash", "mksh", "ksh", "ash", "nu", "elvish", "xonsh"] {
                add(dir.join(format!("{name}{}", env::consts::EXE_SUFFIX)));
            }
        }
        choices
    }

    pub fn is_available(&self) -> bool {
        #[cfg(target_os = "android")]
        if self == &Self::Termux {
            return TERMUX_INSTALLED.get().is_some_and(|probe| probe());
        }
        *self == Self::Default || self.program().is_some()
    }

    /// None uses the platform's existing default, including after an uninstall.
    #[cfg(unix)]
    pub fn program(&self) -> Option<PathBuf> {
        let name = match self {
            Self::Custom(path) => return executable(Path::new(path)).then(|| PathBuf::from(path)),
            Self::Sh if !cfg!(target_os = "android") => "sh",
            Self::Bash => "bash",
            Self::Zsh => "zsh",
            Self::Fish => "fish",
            Self::Dash => "dash",
            Self::Mksh => "mksh",
            Self::BusyBox if cfg!(target_os = "android") => "busybox",
            _ => return None,
        };
        #[cfg(target_os = "android")]
        let dirs = ["/system/bin", "/system/xbin", "/product/bin", "/vendor/bin"];
        #[cfg(not(target_os = "android"))]
        let dirs = ["/bin", "/usr/bin", "/usr/local/bin", "/opt/homebrew/bin"];
        dirs.iter().map(|dir| PathBuf::from(dir).join(name)).find(|path| executable(path))
    }

    #[cfg(windows)]
    pub fn program(&self) -> Option<PathBuf> {
        let system = || std::env::var_os("SystemRoot").map(|root| PathBuf::from(root).join("System32"));
        let path = match self {
            Self::Custom(path) => PathBuf::from(path),
            Self::Cmd => system()?.join("cmd.exe"),
            Self::PowerShell => system()?.join(r"WindowsPowerShell\v1.0\powershell.exe"),
            Self::Pwsh => return pwsh_candidates().into_iter().find(|p| p.is_file()),
            _ => return None,
        };
        executable(&path).then_some(path)
    }
}

fn same_program(a: &Path, b: &Path) -> bool {
    // sh and bash can be links to the same binary but have different startup semantics.
    if a == b { return true; }
    a.file_name() == b.file_name() && a.canonicalize().is_ok_and(|path| b.canonicalize().is_ok_and(|other| path == other))
}

#[cfg(windows)]
pub fn pwsh_candidates() -> Vec<PathBuf> {
    let roots: Vec<_> = ["ProgramW6432", "ProgramFiles", "ProgramFiles(x86)"]
        .into_iter()
        .filter_map(env::var_os)
        .map(PathBuf::from)
        .collect();
    let path = env::var_os("PATH").unwrap_or_default();
    let mut result = Vec::<PathBuf>::new();
    for dir in roots
        .iter()
        .map(|p| p.join(r"PowerShell\7"))
        .chain(env::split_paths(&path))
        .chain(env::var_os("LOCALAPPDATA").map(|p| PathBuf::from(p).join(r"Microsoft\WindowsApps")))
        .chain(roots.iter().map(|p| p.join(r"PowerShell\7-preview")))
        .filter(|p| p.is_absolute())
    {
        let exe = dir.join("pwsh.exe");
        if !result
            .iter()
            .any(|p| p.as_os_str().eq_ignore_ascii_case(exe.as_os_str()))
        {
            result.push(exe);
        }
    }
    result
}
