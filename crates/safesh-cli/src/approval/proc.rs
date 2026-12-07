//! Runs a channel's child process with a deadline.

use std::io::Read;
use std::process::{Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::sleep;
use std::time::{Duration, Instant};

/// Runs `cmd` with stdin closed, and returns its exit status and stdout if it exits before
/// `deadline`. At the deadline, or once `cancel` is set, the child is killed and `None` is
/// returned.
pub fn run_status(
    mut cmd: Command,
    deadline: Instant,
    cancel: &AtomicBool,
) -> Option<(ExitStatus, String)> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    // Dialog output is one short line, so the pipe can't fill and block the child.
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let mut out = String::new();
                child.stdout.take()?.read_to_string(&mut out).ok()?;
                return Some((status, out));
            }
            Ok(None) if Instant::now() < deadline && !cancel.load(Ordering::Relaxed) => {
                sleep(Duration::from_millis(50));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

/// Runs `cmd` with stdin closed, and returns its stdout if it exits 0 before `deadline`.
/// At the deadline the child is killed and `None` is returned.
pub fn run(cmd: Command, deadline: Instant) -> Option<String> {
    run_cancel(cmd, deadline, &AtomicBool::new(false))
}

/// Like [`run`], and also stops once `cancel` is set.
pub fn run_cancel(cmd: Command, deadline: Instant, cancel: &AtomicBool) -> Option<String> {
    let (status, out) = run_status(cmd, deadline, cancel)?;
    status.success().then_some(out)
}
