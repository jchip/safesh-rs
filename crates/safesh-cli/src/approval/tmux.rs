//! tmux popup over the agent's pane, running `safesh approve-ui`.

use std::path::Path;
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use super::{Channel, Choice, Env, Prompt, files, proc, ui};
use crate::hook::sh_quote;

pub struct Tmux;

impl Channel for Tmux {
    fn name(&self) -> &'static str {
        "tmux"
    }

    fn available(&self, env: &Env) -> bool {
        let (Some(_), Some(pane), Some(tmux)) =
            (env.var("TMUX"), env.var("TMUX_PANE"), env.find_bin("tmux"))
        else {
            return false;
        };
        popup_can_show(&tmux, pane)
    }

    fn ask(
        &self,
        env: &Env,
        prompt: &Prompt,
        deadline: Instant,
        cancel: &AtomicBool,
    ) -> Option<Choice> {
        let pane = env.var("TMUX_PANE")?;
        let tmux = env.find_bin("tmux")?;
        let nonce = files::write_prompt(&env.state_dir, prompt)?;
        let popup = popup_cmd(&tmux, env, prompt, pane, deadline);
        let shown = proc::run_cancel(popup, deadline, cancel);
        if shown.is_none() {
            // Killing the tmux client leaves the popup up, so close it explicitly.
            let mut close = Command::new(&tmux);
            close.args(["display-popup", "-C", "-t", pane]);
            let _ = proc::run(close, Instant::now() + Duration::from_secs(2));
        }
        files::take_answer(&env.state_dir, &prompt.id, &nonce)
    }
}

/// The pane still exists, a client has its session attached, and tmux has `display-popup`.
fn popup_can_show(tmux: &Path, pane: &str) -> bool {
    let mut cmd = Command::new(tmux);
    cmd.args([
        "display-message",
        "-p",
        "-t",
        pane,
        "#{session_attached} #{version}",
    ]);
    // tmux answers in milliseconds. The slack covers a slow first exec.
    proc::run(cmd, Instant::now() + Duration::from_secs(2)).is_some_and(|out| {
        let mut it = out.split_whitespace();
        let attached = it.next().and_then(|n| n.parse::<u32>().ok());
        attached.is_some_and(|n| n > 0) && it.next().is_some_and(has_popup)
    })
}

/// The agent's pane: its name for `Prompt::tmux`, and its key for `Prompt::pane`.
///
/// The name is `session:window (name)`, or `session:window.pane (name)` in a split window. The
/// popup shows on whatever window the user is viewing, so this says which agent asks. An
/// automatic window name follows the running program, so the pane's directory name stands in.
///
/// `None` when the env names a pane the agent isn't in, such as the one that started it, or one
/// of a tmux server that is gone.
pub fn place(env: &Env) -> Option<(String, String)> {
    let pane = env.var("TMUX_PANE")?;
    if env.own_pane.as_deref().is_some_and(|own| own != pane) {
        return None;
    }
    // `socket,server-pid,session`. Pane ids are unique only within one server.
    let tmux = env.var("TMUX")?;
    let (server, _session) = tmux.rsplit_once(',')?;
    let (_socket, pid) = server.rsplit_once(',')?;
    let mut cmd = Command::new(env.find_bin("tmux")?);
    // A nested shell can change TMUX. Look up the pane on the server it came from.
    cmd.env("TMUX", tmux);
    cmd.args([
        "display-message",
        "-p",
        "-t",
        pane,
        "#{pid} #{pane_id} \
         #{session_name}:#{window_index}#{?#{==:#{window_panes},1},,.#{pane_index}} \
         (#{?automatic-rename,#{b:pane_current_path},#{window_name}})",
    ]);
    let out = proc::run(cmd, Instant::now() + Duration::from_secs(2))?;
    // tmux reads only the socket in TMUX, so a new server there answers for the old one. For a
    // missing pane it can exit successfully with the pane fields empty.
    let name = out.trim().strip_prefix(&format!("{pid} {pane} "))?;
    Some((
        name.replace(char::is_control, " "),
        format!("{server} {pane}"),
    ))
}

/// `display-popup -T` (popup title) came in tmux 3.3. Versions look like `3.4`, `3.3a`,
/// `next-3.6` or `openbsd-7.4`.
fn has_popup(version: &str) -> bool {
    let v = version.rsplit('-').next().unwrap_or(version);
    let mut parts = v.split('.');
    let num = |s: Option<&str>| {
        let d: String = s?.chars().take_while(char::is_ascii_digit).collect();
        d.parse::<u32>().ok()
    };
    match (num(parts.next()), num(parts.next())) {
        (Some(major), Some(minor)) => (major, minor) >= (3, 3),
        _ => false,
    }
}

fn popup_cmd(tmux: &Path, env: &Env, prompt: &Prompt, pane: &str, deadline: Instant) -> Command {
    let left = deadline.saturating_duration_since(Instant::now());
    let deadline_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .saturating_add(left)
        .as_millis();
    // A single shell string: tmux runs it with `sh -c`, so every part is quoted.
    let inner = [
        env.exe.to_string_lossy().as_ref(),
        "approve-ui",
        "--id",
        &prompt.id,
        "--state-dir",
        env.state_dir.to_string_lossy().as_ref(),
        "--deadline-ms",
        &deadline_ms.to_string(),
        "--parent-pid",
        &std::process::id().to_string(),
    ]
    .map(sh_quote)
    .join(" ");
    let mut cmd = Command::new(tmux);
    cmd.args(["display-popup", "-E", "-t", pane, "-w"])
        .arg(ui::POPUP_WIDTH.to_string())
        .arg("-h")
        .arg(ui::popup_rows(prompt).to_string())
        .arg("-T")
        .arg(format!(" {} ", prompt.request.title()))
        .arg(&inner);
    cmd
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    /// Env inside tmux pane %1, with a fake `tmux` that runs `script`.
    fn env(script: &str) -> (Env, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("tmux");
        std::fs::write(&p, script).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut env = Env {
            bin_dirs: vec![dir.path().to_path_buf()],
            ..Env::default()
        };
        env.vars
            .insert("TMUX".into(), "/tmp/tmux-1/default,1,0".into());
        env.vars.insert("TMUX_PANE".into(), "%1".into());
        (env, dir)
    }

    #[test]
    fn popup_versions() {
        for v in ["3.3", "3.3a", "3.10", "4.0", "next-3.6", "openbsd-7.4"] {
            assert!(has_popup(v), "{v}");
        }
        for v in ["3.2", "3.2a", "3.1", "3.1c", "2.9a", "next", "", "x.y"] {
            assert!(!has_popup(v), "{v}");
        }
    }

    #[test]
    fn place_names_the_pane_and_its_server() {
        let name = |script: &str| place(&env(script).0).map(|(name, _)| name);
        let (e, _d) = env("#!/bin/sh\necho '1 %1 work:2 (claude)'\n");
        assert_eq!(
            place(&e),
            Some(("work:2 (claude)".into(), "/tmp/tmux-1/default,1 %1".into()))
        );
        assert_eq!(
            name("#!/bin/sh\nprintf '1 %%1 :odd:2 (a\\nb)\\n'\n").as_deref(),
            Some(":odd:2 (a b)")
        );
        assert_eq!(name("#!/bin/sh\nexit 1\n"), None);
        assert_eq!(name("#!/bin/sh\necho\n"), None);
        // The pane is gone.
        assert_eq!(name("#!/bin/sh\necho '1  :. ()'\n"), None);
        // Another server took over the socket.
        assert_eq!(name("#!/bin/sh\necho '7 %1 work:2 (claude)'\n"), None);
    }

    #[test]
    fn no_place_outside_tmux_or_in_another_pane() {
        let script = "#!/bin/sh\necho '1 %1 work:2 (claude)'\n";
        let (mut e, _d) = env(script);
        e.own_pane = Some("%2".into());
        assert_eq!(place(&e), None);
        let (mut e, _d) = env(script);
        e.vars.remove("TMUX_PANE");
        assert_eq!(place(&e), None);
    }

    #[test]
    fn place_uses_the_captured_server() {
        let (e, _dir) = env(
            "#!/bin/sh\n[ \"$TMUX\" = /tmp/tmux-1/default,1,0 ] && echo '1 %1 work:0 (test)'\n",
        );
        assert_eq!(place(&e).unwrap().0, "work:0 (test)");
    }

    #[test]
    fn available_only_when_pane_is_attached() {
        let ok = |script: &str| Tmux.available(&env(script).0);
        assert!(ok("#!/bin/sh\necho 1 3.8\n"));
        assert!(ok("#!/bin/sh\necho 2 3.3\n"));
        // Detached session.
        assert!(!ok("#!/bin/sh\necho 0 3.8\n"));
        // No display-popup -T before 3.3, and no version means unknown.
        assert!(!ok("#!/bin/sh\necho 1 3.2\n"));
        assert!(!ok("#!/bin/sh\necho 1 3.1c\n"));
        assert!(!ok("#!/bin/sh\necho 1\n"));
        // Pane gone: tmux errors.
        assert!(!ok("#!/bin/sh\necho \"can't find pane\" >&2; exit 1\n"));
        // Not inside tmux.
        let (mut e, _d) = env("#!/bin/sh\necho 1 3.8\n");
        e.vars.remove("TMUX");
        assert!(!Tmux.available(&e));
    }
}
