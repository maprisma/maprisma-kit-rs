//! Bounded, timed synchronous subprocess execution (std-only) so hung `hyprctl` / `gsettings` /
//! `pacman` / `curl` subprocesses can never freeze a UI thread or exhaust memory.

use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, Read, Write};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Output of [`run_bounded_output`] when the child exited within the timeout and size caps.
#[derive(Debug)]
pub struct BoundedOutput {
    pub status: ExitStatus,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

/// Output of [`run_bounded_to_file`] / [`run_bounded_to_writer`].
#[derive(Debug)]
pub struct BoundedFileOutput {
    pub status: ExitStatus,
    pub bytes_written: u64,
    pub stderr: Vec<u8>,
}

fn read_bounded_and_drain(mut r: impl Read, limit: usize) -> io::Result<(Vec<u8>, bool)> {
    let mut buf = Vec::new();
    let mut exceeded = false;
    let mut chunk = [0u8; 8192];
    loop {
        match r.read(&mut chunk) {
            Ok(0) => return Ok((buf, exceeded)),
            Ok(n) => {
                if !exceeded {
                    let remaining = limit.saturating_sub(buf.len());
                    if n <= remaining {
                        buf.extend_from_slice(&chunk[..n]);
                    } else {
                        buf.extend_from_slice(&chunk[..remaining]);
                        exceeded = true;
                    }
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
}

/// Runs `program` with `args`, `stdin`/`stderr` redirected to null, enforcing a wall-clock
/// `timeout` and a `max_bytes` stdout cap. Kills and reaps the child process on timeout.
///
/// Returns `Some(stdout)` only when the process exits cleanly within `timeout`, succeeds
/// (`status.success()`), and writes at most `max_bytes` bytes to stdout.
pub fn run_bounded(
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
    let reader = std::thread::spawn(move || {
        let (buf, exceeded) = read_bounded_and_drain(stdout, max_bytes).ok()?;
        (!exceeded).then_some(buf)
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
    reader.join().ok()?
}

/// Runs `program` with `args`, capturing both stdout and stderr (each capped), returning
/// `Some(BoundedOutput)` even when the process exits with a non-zero exit code (for example
/// `pacman -Q` when only a subset of queried packages is installed).
///
/// Returns `None` if spawning fails, `timeout` elapses, or stdout exceeds `max_stdout`.
/// Excess stderr beyond `max_stderr` is truncated cleanly rather than failing the call.
pub fn run_bounded_output(
    program: impl AsRef<OsStr>,
    args: &[&str],
    timeout: Duration,
    max_stdout: usize,
    max_stderr: usize,
) -> Option<BoundedOutput> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .ok()?;
    let stdout = child.stdout.take()?;
    let stderr = child.stderr.take()?;

    let out_reader = std::thread::spawn(move || {
        let (buf, exceeded) = read_bounded_and_drain(stdout, max_stdout).ok()?;
        (!exceeded).then_some(buf)
    });
    let err_reader = std::thread::spawn(move || {
        read_bounded_and_drain(stderr, max_stderr)
            .map(|(buf, _)| buf)
            .unwrap_or_default()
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

    let stdout_buf = out_reader.join().ok()??;
    let stderr_buf = err_reader.join().unwrap_or_default();
    Some(BoundedOutput {
        status,
        stdout: stdout_buf,
        stderr: stderr_buf,
    })
}

/// Streams stdout of `program` directly into `writer` in fixed chunks without buffering the whole
/// output in memory, enforcing `timeout` and `max_bytes`.
///
/// Calls `on_progress(bytes_written)` on the calling thread whenever progress advances.
/// Captures up to `max_stderr` bytes of stderr (truncated if larger).
/// Kills and reaps the child immediately on timeout, write error, or byte-limit overflow.
pub fn run_bounded_to_writer<W, F>(
    program: impl AsRef<OsStr>,
    args: &[&str],
    writer: &mut W,
    timeout: Duration,
    max_bytes: u64,
    max_stderr: usize,
    mut on_progress: F,
) -> io::Result<BoundedFileOutput>
where
    W: Write + Send,
    F: FnMut(u64),
{
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;

    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("child stdout unavailable"))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| io::Error::other("child stderr unavailable"))?;

    let written_counter = AtomicU64::new(0);
    let abort_child = AtomicBool::new(false);

    let (status_res, copy_res, stderr_buf) = std::thread::scope(|s| {
        let out_handle = s.spawn(|| -> io::Result<u64> {
            let mut buf = [0u8; 64 * 1024];
            let mut total: u64 = 0;
            loop {
                match stdout.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        let next = total.saturating_add(n as u64);
                        if next > max_bytes {
                            abort_child.store(true, Ordering::Release);
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                format!("output exceeded {max_bytes} byte limit"),
                            ));
                        }
                        if let Err(err) = writer.write_all(&buf[..n]) {
                            abort_child.store(true, Ordering::Release);
                            return Err(err);
                        }
                        total = next;
                        written_counter.store(total, Ordering::Release);
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => {
                        abort_child.store(true, Ordering::Release);
                        return Err(e);
                    }
                }
            }
            writer.flush()?;
            Ok(total)
        });

        let err_handle = s.spawn(move || -> Vec<u8> {
            read_bounded_and_drain(stderr, max_stderr)
                .map(|(buf, _)| buf)
                .unwrap_or_default()
        });

        let deadline = Instant::now() + timeout;
        let mut poll = Duration::from_millis(2);
        let mut last_reported = 0u64;

        let status_res = loop {
            let cur = written_counter.load(Ordering::Acquire);
            if cur != last_reported {
                last_reported = cur;
                on_progress(cur);
            }
            if abort_child.load(Ordering::Acquire) {
                let _ = child.kill();
                let _ = child.wait();
                break Err(io::Error::other("aborted while streaming output"));
            }
            match child.try_wait() {
                Ok(Some(status)) => break Ok(status),
                Ok(None) => {
                    let now = Instant::now();
                    if now >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        break Err(io::Error::new(io::ErrorKind::TimedOut, "command timed out"));
                    }
                    let remaining = deadline.saturating_duration_since(now);
                    std::thread::sleep(poll.min(remaining));
                    poll = (poll * 2).min(Duration::from_millis(25));
                }
                Err(e) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break Err(e);
                }
            }
        };

        let copy_res = out_handle
            .join()
            .unwrap_or_else(|_| Err(io::Error::other("stdout reader panicked")));
        let stderr_buf = err_handle.join().unwrap_or_default();

        let final_written = written_counter.load(Ordering::Acquire);
        if final_written != last_reported {
            on_progress(final_written);
        }

        (status_res, copy_res, stderr_buf)
    });

    let bytes_written = copy_res?;
    let status = status_res?;
    Ok(BoundedFileOutput {
        status,
        bytes_written,
        stderr: stderr_buf,
    })
}

/// Streams stdout of `program` directly into an open [`File`] with wall-clock `timeout`,
/// `max_bytes` cap, and live progress callback (avoiding buffering large binaries in RAM).
pub fn run_bounded_to_file<F>(
    program: impl AsRef<OsStr>,
    args: &[&str],
    out: &mut File,
    timeout: Duration,
    max_bytes: u64,
    on_progress: F,
) -> io::Result<BoundedFileOutput>
where
    F: FnMut(u64),
{
    run_bounded_to_writer(program, args, out, timeout, max_bytes, 8 * 1024, on_progress)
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

        let missing = run_bounded(
            "/nonexistent/maprisma-cmd-binary",
            &[],
            Duration::from_secs(1),
            64,
        );
        assert_eq!(missing, None);
    }

    #[test]
    fn enforces_max_bytes_bound() {
        let ok = run_bounded("sh", &["-c", "printf '12345'"], Duration::from_secs(2), 5);
        assert_eq!(ok.as_deref(), Some(b"12345".as_slice()));

        let over = run_bounded("sh", &["-c", "printf '123456'"], Duration::from_secs(2), 5);
        assert_eq!(over, None);

        // Large output (> pipe buffer) must drain promptly rather than stalling until timeout.
        let start = Instant::now();
        let big = run_bounded(
            "sh",
            &["-c", "dd if=/dev/zero bs=4096 count=64 2>/dev/null"],
            Duration::from_secs(5),
            64,
        );
        assert_eq!(big, None);
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "exceeding max_bytes must drain quickly instead of waiting for timeout"
        );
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

    #[test]
    fn bounded_output_keeps_nonzero_stdout() {
        let res = run_bounded_output(
            "sh",
            &["-c", "printf 'pkg 1.0\n'; printf 'err' >&2; exit 1"],
            Duration::from_secs(2),
            64,
            64,
        )
        .unwrap();
        assert!(!res.status.success());
        assert_eq!(res.stdout, b"pkg 1.0\n");
        assert_eq!(res.stderr, b"err");
    }

    #[test]
    fn streams_to_file_and_enforces_limit_and_timeout() {
        let dir = std::env::temp_dir().join(format!("cmd-stream-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let path = dir.join("out.bin");
        let mut f = File::create(&path).unwrap();
        let mut last = 0u64;
        let out = run_bounded_to_file(
            "sh",
            &["-c", "printf 'hello world'; printf 'meta' >&2"],
            &mut f,
            Duration::from_secs(2),
            1024,
            |n| last = n,
        )
        .unwrap();
        assert!(out.status.success());
        assert_eq!(out.bytes_written, 11);
        assert_eq!(last, 11);
        assert_eq!(out.stderr, b"meta");
        assert_eq!(std::fs::read(&path).unwrap(), b"hello world");

        // Exceeding max_bytes aborts and returns InvalidData.
        let mut f2 = File::create(dir.join("over.bin")).unwrap();
        let err = run_bounded_to_file(
            "sh",
            &["-c", "printf '1234567890'"],
            &mut f2,
            Duration::from_secs(2),
            5,
            |_| {},
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);

        // Timeout kills promptly.
        let mut f3 = File::create(dir.join("hang.bin")).unwrap();
        let start = Instant::now();
        let err = run_bounded_to_file(
            "sleep",
            &["10"],
            &mut f3,
            Duration::from_millis(100),
            64,
            |_| {},
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert!(start.elapsed() < Duration::from_secs(2));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
