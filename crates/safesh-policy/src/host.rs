//! Snapshot of the host environment that policy code reads.
//!
//! Captured once per process with [`HostEnv::from_process`]. Tests build one directly.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostEnv {
    /// `$HOME`.
    pub home: PathBuf,
    /// `$TMPDIR`, if set.
    pub tmpdir: Option<PathBuf>,
    /// `$XDG_CONFIG_HOME`, if set.
    pub xdg_config_home: Option<PathBuf>,
    /// `$PATH`, if set.
    pub path: Option<OsString>,
    /// `$CLAUDE_PROJECT_DIR`, if set. Overrides project root detection.
    pub claude_project_dir: Option<PathBuf>,
    /// Real uid of this process.
    pub uid: u32,
    /// Root for safesh state: pending files, script cache. `$SAFESH_STATE_DIR`, else
    /// `$XDG_STATE_HOME/safesh` or `~/.local/state/safesh`.
    pub state_dir: PathBuf,
}

/// Set on every nested safesh: its trusted env values are in `SAFESH_HOST_<KEY>`, pinned by the
/// top-level run. The plain vars come from the script, which can change them.
pub const ENV_PINNED: &str = "SAFESH_HOST_PINNED";

/// Prefix of the pinned copies.
pub const PIN_PREFIX: &str = "SAFESH_HOST_";

/// Env vars that policy reads. A nested safesh takes them from the pins, never from the script.
pub const HOST_KEYS: &[&str] = &[
    "HOME",
    "USERPROFILE",
    "TMPDIR",
    "TEMP",
    "TMP",
    "XDG_CONFIG_HOME",
    "XDG_STATE_HOME",
    "PATH",
    "CLAUDE_PROJECT_DIR",
    "SAFESH_STATE_DIR",
    // Windows: where Git Bash is installed.
    "EXEPATH",
    "SHELL",
];

/// A trusted env var: the pinned copy in a nested safesh, else the process's own. Empty is unset.
#[must_use]
pub fn host_var(key: &str) -> Option<OsString> {
    let v = if std::env::var_os(ENV_PINNED).is_some() {
        std::env::var_os(format!("{PIN_PREFIX}{key}"))
    } else {
        std::env::var_os(key)
    };
    v.filter(|v| !v.is_empty())
}

/// [`host_var`] as a `String`.
#[must_use]
pub fn host_var_str(key: &str) -> Option<String> {
    host_var(key).and_then(|v| v.into_string().ok())
}

/// The pins to hand a nested safesh: every key in `keys`, empty when unset, plus [`ENV_PINNED`].
#[must_use]
pub fn pinned_env<'a>(keys: impl IntoIterator<Item = &'a str>) -> Vec<(String, String)> {
    keys.into_iter()
        .map(|k| {
            let v = host_var(k).map(|v| v.to_string_lossy().into_owned());
            (format!("{PIN_PREFIX}{k}"), v.unwrap_or_default())
        })
        .chain([(ENV_PINNED.to_string(), "1".to_string())])
        .collect()
}

impl HostEnv {
    #[must_use]
    pub fn from_process() -> Self {
        let var = host_var;
        let home = home(&var);
        Self {
            state_dir: var("SAFESH_STATE_DIR")
                .map_or_else(|| default_state_dir(&var, home.as_deref()), PathBuf::from),
            home: home.unwrap_or_else(|| PathBuf::from("/")),
            tmpdir: var("TMPDIR")
                .or_else(|| if cfg!(windows) { var("TEMP") } else { None })
                .map(PathBuf::from),
            xdg_config_home: var("XDG_CONFIG_HOME").map(PathBuf::from),
            path: var("PATH"),
            claude_project_dir: var("CLAUDE_PROJECT_DIR").map(PathBuf::from),
            #[cfg(unix)]
            uid: rustix::process::getuid().as_raw(),
            // Windows has no uid. Scratchpad trust there keys on `TEMP` and the dir owner instead.
            #[cfg(not(unix))]
            uid: 0,
        }
    }
}

/// `$HOME`. On Windows a Git Bash spelling (`/c/Users/me`) is mapped, and `USERPROFILE` is the
/// fallback, since a native process may not get `HOME` at all.
fn home(var: &impl Fn(&str) -> Option<std::ffi::OsString>) -> Option<PathBuf> {
    let home = var("HOME").map(PathBuf::from);
    if !cfg!(windows) {
        return home;
    }
    home.and_then(|h| match crate::paths::host_path(&h) {
        Some(mapped) => Some(mapped),
        None => crate::winpath::is_absolute(&h.to_string_lossy()).then_some(h),
    })
    .or_else(|| var("USERPROFILE").map(PathBuf::from))
}

/// `$XDG_STATE_HOME/safesh`, else `~/.local/state/safesh`. Not `/tmp`: macOS removes files there
/// that haven't changed in 3 days, such as the dashboard's lock file while the app runs.
/// `/tmp/safesh` is left only for a process with no home. Windows uses the user temp dir.
fn default_state_dir(var: &impl Fn(&str) -> Option<OsString>, home: Option<&Path>) -> PathBuf {
    if cfg!(windows) {
        return var("TMP")
            .or_else(|| var("TEMP"))
            .map_or_else(std::env::temp_dir, PathBuf::from)
            .join("safesh");
    }
    let state_home = var("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| home.map(|h| h.join(".local").join("state")));
    state_home.map_or_else(|| PathBuf::from("/tmp/safesh"), |d| d.join("safesh"))
}

#[cfg(all(test, not(windows)))]
mod tests {
    use super::*;

    fn state_dir(vars: &[(&str, &str)], home: Option<&str>) -> PathBuf {
        let var = |k: &str| {
            vars.iter()
                .find(|(n, _)| *n == k)
                .map(|(_, v)| OsString::from(v))
        };
        default_state_dir(&var, home.map(Path::new))
    }

    #[test]
    fn state_dir_is_under_home_local_state() {
        assert_eq!(
            state_dir(&[], Some("/Users/me")),
            PathBuf::from("/Users/me/.local/state/safesh")
        );
    }

    #[test]
    fn xdg_state_home_wins_when_absolute() {
        let home = Some("/Users/me");
        assert_eq!(
            state_dir(&[("XDG_STATE_HOME", "/xdg/state")], home),
            PathBuf::from("/xdg/state/safesh")
        );
        // The XDG spec says to ignore a relative path.
        assert_eq!(
            state_dir(&[("XDG_STATE_HOME", "rel")], home),
            PathBuf::from("/Users/me/.local/state/safesh")
        );
    }

    #[test]
    fn no_home_falls_back_to_tmp() {
        assert_eq!(state_dir(&[], None), PathBuf::from("/tmp/safesh"));
    }
}
