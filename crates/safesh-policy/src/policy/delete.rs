//! Delete decisions. A delete can't be undone, so write access alone does not allow it.

use std::path::{Path, PathBuf};

use super::{Policy, resolve_workspace, with_canonical};
use crate::config::Config;
use crate::effect::{Access, Decision, Reason};
use crate::host::HostEnv;
use crate::paths::{
    compute_temp_dir_defaults, is_path_within, is_path_within_any, resolve_path, same_path,
};

/// Dirs whose direct children are system dirs, whole drives or users' homes.
const SYSTEM_PARENTS: &[&str] = &["/private", "/Volumes", "/Users", "/home"];

/// All paths are absolute, in lexical and canonical form.
pub(super) struct DeleteRules {
    temp: Vec<String>,
    /// Deletes strictly inside these need no prompt.
    allowed: Vec<String>,
    /// Workspaces and write paths as wide as home. Deletes inside them ask.
    wide: Vec<String>,
    /// Never deleted, and neither is any dir above them.
    keep: Vec<String>,
    deny_write: Vec<String>,
}

impl DeleteRules {
    pub(super) fn new(
        config: &Config,
        cwd: &Path,
        host: &HostEnv,
        roots: &[String],
        saved_write: &[String],
        deny_write: Vec<String>,
    ) -> Self {
        let canonical =
            |v: Vec<String>| with_canonical(&v.into_iter().map(PathBuf::from).collect::<Vec<_>>());
        let temp = canonical(compute_temp_dir_defaults(
            host.tmpdir.as_deref().and_then(Path::to_str),
        ));
        let home = with_canonical(std::slice::from_ref(&host.home));
        let mut work = roots.to_vec();
        if let Some(dir) = &config.workspace_dir {
            work.extend(canonical(vec![resolve_workspace(dir, cwd, host)]));
        }
        let mut keep = [&home[..], &work, &temp].concat();
        // Git Bash's `/` is its install dir, so `rm -rf /` names that.
        if cfg!(windows) {
            keep.extend(crate::winpath::mounts().root.clone());
        }
        // A workspace or write path as wide as home does not make all of home safe to delete.
        let (wide, allowed) = [&work[..], &temp, saved_write]
            .concat()
            .into_iter()
            .partition(|dir| home.iter().any(|h| is_path_within(h, dir)));
        Self {
            temp,
            allowed,
            wide,
            keep,
            deny_write,
        }
    }

    /// Whether deleting the whole of `path` would take a dir that must stay.
    fn is_dangerous(&self, path: &Path) -> bool {
        let s = path.to_string_lossy();
        let top_level = path.parent().is_none_or(|p| {
            p.parent().is_none() || SYSTEM_PARENTS.iter().any(|d| p == Path::new(d))
        });
        top_level
            || self.keep.iter().any(|k| is_path_within(k, &s))
            || self.deny_write.iter().any(|d| {
                is_path_within(d, &s) && !same_path(Path::new(d), path) && Path::new(d).exists()
            })
    }
}

/// Git data holds history that may exist nowhere else. Stale lock files are fine to remove.
fn is_git_data(path: &Path) -> bool {
    path.components().any(|c| c.as_os_str() == ".git")
        && path.extension().is_none_or(|e| e != "lock")
}

impl Policy {
    /// Decides a delete of `path`. `filtered` means only some files below it go.
    #[must_use]
    pub fn check_delete(&self, path: &Path, cwd: &Path, filtered: bool) -> Decision {
        let real = resolve_path(path, cwd);
        let target = self.check_delete_at(real.clone(), cwd, filtered);
        // `rm link` removes the link, so the place it sits in must be fine too.
        let link = path.file_name().map(|name| {
            let parent = path.parent().unwrap_or(Path::new(""));
            resolve_path(parent, cwd).join(name)
        });
        match link {
            Some(link) if target.is_allow() && link != real => {
                self.check_delete_at(link, cwd, filtered)
            }
            _ => target,
        }
    }

    fn check_delete_at(&self, path: PathBuf, cwd: &Path, filtered: bool) -> Decision {
        let rules = &self.delete;
        if !filtered && rules.is_dangerous(&path) {
            return Decision::Deny {
                resolved: path,
                reason: Reason::DangerousDelete,
            };
        }
        let write = self.check_resolved(path.clone(), cwd, Access::Write);
        if matches!(write, Decision::Deny { .. }) {
            return write;
        }
        let s = path.to_string_lossy();
        if !is_path_within_any(&s, &rules.allowed) && !is_path_within_any(&s, &rules.wide) {
            return Decision::Deny {
                resolved: path,
                reason: Reason::DeleteOutside,
            };
        }
        if !write.is_allow() {
            return write;
        }
        // The user named exactly this path, in config or by approving a prompt.
        if self
            .explicit_write
            .iter()
            .any(|e| same_path(Path::new(e), &path))
        {
            return write;
        }
        let holds_repo = !filtered && path.join(".git").is_dir();
        let safe = is_path_within_any(&s, &rules.temp)
            || (is_path_within_any(&s, &rules.allowed) && !is_git_data(&path) && !holds_repo);
        if safe {
            write
        } else {
            Decision::Ask {
                resolved: path,
                reason: Reason::NotAllowed,
            }
        }
    }
}
