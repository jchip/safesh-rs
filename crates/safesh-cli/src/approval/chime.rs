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
    let (stop, stopped) = mpsc::channel::<()>();
    std::thread::spawn(move || {
        let first = Instant::now();
        let mut next = first;
        loop {
            let child = Command::new(&bin)
                .arg(&file)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn();
            if let Ok(mut child) = child {
                // Reap it so it doesn't linger as a zombie while the prompt waits.
                let _ = child.wait();
            }
            next += every;
            if next > first + repeat_for {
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
            Duration::from_millis(100),
            Duration::from_millis(300),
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
        // Plays at 0, 100, 200 and 300 ms, then stops by itself.
        assert_eq!(plays(Duration::from_secs(2), 4), 4);
    }

    #[test]
    fn stops_when_dropped() {
        assert_eq!(plays(Duration::ZERO, 1), 1);
    }
}
