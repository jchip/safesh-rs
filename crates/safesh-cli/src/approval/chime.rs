//! A short sound when a prompt shows, so the user notices it. It never blocks the prompt:
//! the player runs in the background, and a missing player or file just means no sound.

use std::process::{Command, Stdio};

use safesh_policy::config::Sound;

use super::Env;

const MACOS_DEFAULT: &str = "/System/Library/Sounds/Glass.aiff";
const LINUX_DEFAULT: &str = "/usr/share/sounds/freedesktop/stereo/message-new-instant.oga";

pub fn play(env: &Env, sound: &Sound) {
    // Over SSH the sound would play on the remote box, not where the user is.
    if env.over_ssh() || env.windows {
        return;
    }
    let file = match sound {
        Sound::On(false) => return,
        Sound::On(true) if env.macos => MACOS_DEFAULT,
        Sound::On(true) => LINUX_DEFAULT,
        Sound::File(f) => f.as_str(),
    };
    let player = if env.macos { "afplay" } else { "paplay" };
    let Some(bin) = env.find_bin(player) else {
        return;
    };
    let child = Command::new(bin)
        .arg(file)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    if let Ok(mut child) = child {
        // Reap it so it doesn't linger as a zombie while the prompt waits.
        std::thread::spawn(move || child.wait());
    }
}
