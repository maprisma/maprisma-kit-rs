//! Bounded, timed synchronous subprocess execution (std-only) so hung `hyprctl` / `gsettings`
//! daemons can never freeze a UI thread or exhaust memory.

use std::ffi::OsStr;
use std::io::Read;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Runs `program` with `args`, `stdin`/`stderr` redirected to null, enforcing a wall-clock
/// `timeout` and a `max_bytes` stdout cap. Kills and reaps the child process on timeout.
///
/// Returns `Some(stdout)` only when the process exits cleanly within `timeout`, succeeds
/// (`status.success()`), and writes at most `max_bytes` bytes to stdout.
pub(crate) fn run_bounded(
    program: impl AsRef<OsStr>,
    args: &[&str],
    timeout: Duration,
    max_bytes: usize,
) -> Option<Vec<u8>> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let stdout = child.stdout.take()?;
    let cap = (max_bytes as u64).saturating_add(1);
    let reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        stdout.take(cap).read_to_end(&mut buf).ok()?;
        Some(buf)
    });

    let deadline = Instant::now() + timeout;
    let mut poll = Duration::from_millis(2);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                let now = Instant::now();
                if now >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                let remaining = deadline.saturating_duration_since(now);
                std::thread::sleep(poll.min(remaining));
                poll = (poll * 2).min(Duration::from_millis(20));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    };

    if !status.success() {
        return None;
    }
    let buf = reader.join().ok()??;
    (buf.len() <= max_bytes).then_some(buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn captures_stdout_and_checks_status() {
        let out = run_bounded("sh", &["-c", "printf 'hello'"], Duration::from_secs(2), 64);
        assert_eq!(out.as_deref(), Some(b"hello".as_slice()));

        let failed = run_bounded("sh", &["-c", "printf 'no'; exit 1"], Duration::from_secs(2), 64);
        assert_eq!(failed, None);

        let missing = run_bounded("/nonexistent/maprisma-cmd-binary", &[], Duration::from_secs(1), 64);
        assert_eq!(missing, None);
    }

    #[test]
    fn enforces_max_bytes_bound() {
        let ok = run_bounded("sh", &["-c", "printf '12345'"], Duration::from_secs(2), 5);
        assert_eq!(ok.as_deref(), Some(b"12345".as_slice()));

        let over = run_bounded("sh", &["-c", "printf '123456'"], Duration::from_secs(2), 5);
        assert_eq!(over, None);
    }

    #[test]
    fn kills_and_reaps_on_timeout() {
        let start = Instant::now();
        let out = run_bounded("sleep", &["10"], Duration::from_millis(100), 64);
        assert_eq!(out, None);
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "hung command must time out promptly"
        );
    }
}
