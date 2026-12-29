//! A short sound when a prompt shows, so the user notices it. It repeats while the prompt
//! waits. It never blocks the prompt: the player runs in the background, and a missing player
//! or file just means no sound.

use std::process::{Command, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

use safesh_policy::config::Sound;

use super::Env;

const MACOS_DEFAULT: &str = "/System/Library/Sounds/Glass.aiff";
const LINUX_DEFAULT: &str = "/usr/share/sounds/freedesktop/stereo/message-new-instant.oga";

const REPEAT_EVERY: Duration = Duration::from_secs(5);
const REPEAT_FOR: Duration = Duration::from_secs(30);

/// A chime that is playing. Dropping it stops the repeats.
pub struct Chime {
    _stop: Sender<()>,
}

/// Plays the sound now, then every 5 seconds for up to 30 seconds, until the `Chime` is dropped.
pub fn start(env: &Env, sound: &Sound) -> Option<Chime> {
    start_with(env, sound, REPEAT_EVERY, REPEAT_FOR)
}

fn start_with(env: &Env, sound: &Sound, every: Duration, repeat_for: Duration) -> Option<Chime> {
    // Over SSH the sound would play on the remote box, not where the user is.
    if env.over_ssh() || env.windows {
        return None;
    }
    let file = match sound {
        Sound::On(false) => return None,
        Sound::On(true) if env.macos => MACOS_DEFAULT,
        Sound::On(true) => LINUX_DEFAULT,
        Sound::File(f) => f.as_str(),
    }
    .to_string();
    let player = if env.macos { "afplay" } else { "paplay" };
    let bin = env.find_bin(player)?;
    if super::gui::tmux_client_over_ssh(env) {
        return None;
    }
    let (stop, stopped) = mpsc::channel::<()>();
    std::thread::spawn(move || {
        let first = Instant::now();
        let until = first + repeat_for;
        let mut next = first;
        loop {
            let child = Command::new(&bin)
                .arg(&file)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn();
            if let Ok(mut child) = child {
                // Reap it so it doesn't linger as a zombie, and kill it promptly on drop.
                loop {
                    match child.try_wait() {
                        Ok(Some(_)) | Err(_) => break,
                        Ok(None) => {
                            if stopped.recv_timeout(Duration::from_millis(10))
                                != Err(RecvTimeoutError::Timeout)
                            {
                                let _ = child.kill();
                                let _ = child.wait();
                                return;
                            }
                        }
                    }
                }
            }
            let now = Instant::now();
            if now >= until {
                return;
            }
            while next <= now {
                next += every;
            }
            if next > until {
                return;
            }
            // The sender never sends. This returns early only when the `Chime` is dropped.
            let wait = next.saturating_duration_since(Instant::now());
            if stopped.recv_timeout(wait) != Err(RecvTimeoutError::Timeout) {
                return;
            }
        }
    });
    Some(Chime { _stop: stop })
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// Starts a chime with a fake `paplay` that logs each play. Holds it for `hold`, drops it,
    /// and returns the number of plays once `want` have landed and no more follow.
    fn plays(hold: Duration, want: usize) -> usize {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("played");
        let player = dir.path().join("paplay");
        std::fs::write(
            &player,
            format!("#!/bin/sh\necho \"$1\" >> '{}'\n", log.display()),
        )
        .unwrap();
        std::fs::set_permissions(&player, std::fs::Permissions::from_mode(0o755)).unwrap();
        let env = Env {
            state_dir: dir.path().to_path_buf(),
            bin_dirs: vec![dir.path().to_path_buf()],
            ..Env::default()
        };
        let count = || {
            std::fs::read_to_string(&log)
                .unwrap_or_default()
                .lines()
                .count()
        };
        let chime = start_with(
            &env,
            &Sound::File("/x/ding.oga".into()),
            Duration::from_millis(200),
            Duration::from_millis(600),
        );
        assert!(chime.is_some());
        std::thread::sleep(hold);
        drop(chime);
        let end = Instant::now() + Duration::from_secs(10);
        while Instant::now() < end && count() < want {
            std::thread::sleep(Duration::from_millis(20));
        }
        // Let an unwanted extra play land before counting.
        std::thread::sleep(Duration::from_millis(400));
        count()
    }

    #[test]
    fn repeats_until_the_limit() {
        // Plays at 0, 200, 400 and 600 ms, then stops by itself. A play that starts late on a
        // busy machine skips the slots it missed, so there may be fewer.
        let n = plays(Duration::from_secs(2), 2);
        assert!((2..=4).contains(&n), "{n} plays");
    }

    #[test]
    fn stops_when_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("played");
        let player = dir.path().join("paplay");
        std::fs::write(
            &player,
            format!("#!/bin/sh\necho \"$1\" >> '{}'\n", log.display()),
        )
        .unwrap();
        std::fs::set_permissions(&player, std::fs::Permissions::from_mode(0o755)).unwrap();
        let env = Env {
            state_dir: dir.path().to_path_buf(),
            bin_dirs: vec![dir.path().to_path_buf()],
            ..Env::default()
        };
        let count = || {
            std::fs::read_to_string(&log)
                .unwrap_or_default()
                .lines()
                .count()
        };
        let chime = start_with(
            &env,
            &Sound::File("/x/ding.oga".into()),
            Duration::from_millis(100),
            Duration::from_millis(500),
        );
        assert!(chime.is_some());
        let end = Instant::now() + Duration::from_secs(5);
        while Instant::now() < end && count() < 1 {
            std::thread::sleep(Duration::from_millis(10));
        }
        drop(chime);
        std::thread::sleep(Duration::from_millis(400));
        assert_eq!(count(), 1);
    }

    #[test]
    fn drop_kills_inflight_player() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("pid");
        let player = dir.path().join("paplay");
        std::fs::write(
            &player,
            format!(
                "#!/bin/sh\necho $$ > '{}'\nexec sleep 30\n",
                pid_file.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&player, std::fs::Permissions::from_mode(0o755)).unwrap();
        let env = Env {
            state_dir: dir.path().to_path_buf(),
            bin_dirs: vec![dir.path().to_path_buf()],
            ..Env::default()
        };
        let chime = start_with(
            &env,
            &Sound::File("/x/ding.oga".into()),
            Duration::from_secs(5),
            Duration::from_secs(30),
        )
        .unwrap();
        let wait_pid = Instant::now() + Duration::from_secs(5);
        let pid: i32 = loop {
            if let Ok(s) = std::fs::read_to_string(&pid_file)
                && let Ok(p) = s.trim().parse::<i32>()
            {
                break p;
            }
            assert!(Instant::now() < wait_pid, "player never started");
            std::thread::sleep(Duration::from_millis(10));
        };
        assert!(safesh_policy::compat::pid_alive(pid));
        drop(chime);
        let wait_dead = Instant::now() + Duration::from_secs(2);
        while Instant::now() < wait_dead && safesh_policy::compat::pid_alive(pid) {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!safesh_policy::compat::pid_alive(pid));
    }

    #[test]
    fn slow_sound_does_not_replay_past_limit() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("played");
        let player = dir.path().join("paplay");
        std::fs::write(
            &player,
            format!(
                "#!/bin/sh\necho \"$1\" >> '{}'\nsleep 0.35\n",
                log.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&player, std::fs::Permissions::from_mode(0o755)).unwrap();
        let env = Env {
            state_dir: dir.path().to_path_buf(),
            bin_dirs: vec![dir.path().to_path_buf()],
            ..Env::default()
        };
        let chime = start_with(
            &env,
            &Sound::File("/x/ding.oga".into()),
            Duration::from_millis(100),
            Duration::from_millis(250),
        );
        assert!(chime.is_some());
        std::thread::sleep(Duration::from_millis(800));
        drop(chime);
        let plays = std::fs::read_to_string(&log)
            .unwrap_or_default()
            .lines()
            .count();
        assert_eq!(plays, 1);
    }

    #[test]
    fn suppressed_when_tmux_client_over_ssh() {
        let dir = tempfile::tempdir().unwrap();
        let player = dir.path().join("paplay");
        std::fs::write(&player, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&player, std::fs::Permissions::from_mode(0o755)).unwrap();
        let tmux = dir.path().join("tmux");
        std::fs::write(
            &tmux,
            "#!/bin/sh\nprintf 'SSH_CONNECTION=1.2.3.4 5 6.7.8.9 22\\n'\n",
        )
        .unwrap();
        std::fs::set_permissions(&tmux, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut env = Env {
            state_dir: dir.path().to_path_buf(),
            bin_dirs: vec![dir.path().to_path_buf()],
            ..Env::default()
        };
        env.vars
            .insert("TMUX".into(), "/tmp/tmux-1/default,1,0".into());
        env.vars.insert("TMUX_PANE".into(), "%1".into());
        assert!(start(&env, &Sound::File("/x/ding.oga".into())).is_none());
    }
}
