//! Bounded, timed synchronous subprocess execution (std-only) so hung `hyprctl` / `gsettings` /
//! `pacman` / `curl` subprocesses can never freeze a UI thread or exhaust memory.

use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::sync::Arc;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::JoinHandle;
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

#[repr(C)]
struct PollFd {
    fd: i32,
    events: i16,
    revents: i16,
}

unsafe extern "C" {
    /// POSIX `poll(2)` (`nfds_t` is `unsigned long` on Linux).
    fn poll(fds: *mut PollFd, nfds: std::ffi::c_ulong, timeout: i32) -> i32;
}

const POLLIN: i16 = 0x1;
/// How often a reader waiting for data looks at its stop flag.
const STOP_CHECK_MS: i32 = 25;

/// Waits until `fd` has data or end-of-file (or an error) to read; `Ok(false)` once `stop` is set.
/// A reader never blocks in `read` on a pipe that something outside our process group keeps
/// open, so the caller's timeout stays a hard bound.
fn wait_readable(fd: i32, stop: &AtomicBool) -> io::Result<bool> {
    loop {
        if stop.load(Ordering::Acquire) {
            return Ok(false);
        }
        let mut p = PollFd {
            fd,
            events: POLLIN,
            revents: 0,
        };
        // SAFETY: one valid `pollfd` for the duration of the call.
        let rc = unsafe { poll(&mut p, 1, STOP_CHECK_MS) };
        if rc > 0 {
            return Ok(true);
        }
        if rc < 0 {
            let e = io::Error::last_os_error();
            if e.kind() != io::ErrorKind::Interrupted {
                return Err(e);
            }
        }
    }
}

fn stopped() -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, "reader stopped")
}

fn read_bounded_and_drain(
    mut r: impl Read + AsRawFd,
    limit: usize,
    stop: &AtomicBool,
) -> io::Result<(Vec<u8>, bool)> {
    let mut buf = Vec::new();
    let mut exceeded = false;
    let mut chunk = [0u8; 8192];
    loop {
        if !wait_readable(r.as_raw_fd(), stop)? {
            return Err(stopped());
        }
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

unsafe extern "C" {
    /// POSIX `kill(2)` from the C library std links anyway (`pid_t` is `i32` on Linux).
    fn kill(pid: i32, sig: i32) -> i32;
}

const SIGKILL: i32 = 9;

/// `command` spawned as the leader of a new process group, so [`kill_group`] can end anything
/// it started that still holds the pipes.
fn spawn_grouped(command: &mut Command) -> io::Result<Child> {
    command.process_group(0).spawn()
}

/// Kills the child's whole process group (grandchildren holding a pipe included, so the reader
/// threads see EOF and end) and reaps the child.
fn kill_group(child: &mut Child) {
    if let Ok(pid) = i32::try_from(child.id())
        && pid > 0
    {
        // SAFETY: plain syscall; the group is ours (`spawn_grouped`).
        unsafe {
            kill(-pid, SIGKILL);
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// Polls with a short, growing sleep until `done()` or `deadline`; whether `done()` came first.
fn poll_until(deadline: Instant, mut done: impl FnMut() -> bool) -> bool {
    let mut poll = Duration::from_millis(2);
    loop {
        if done() {
            return true;
        }
        let now = Instant::now();
        if now >= deadline {
            return false;
        }
        std::thread::sleep(poll.min(deadline.saturating_duration_since(now)));
        poll = (poll * 2).min(Duration::from_millis(20));
    }
}

/// Waits for the child until `deadline`; `None` (child and its group killed and reaped) on
/// timeout or a wait error.
fn wait_until(child: &mut Child, deadline: Instant) -> Option<ExitStatus> {
    let mut status = None;
    let mut failed = false;
    let exited = poll_until(deadline, || match child.try_wait() {
        Ok(Some(s)) => {
            status = Some(s);
            true
        }
        Ok(None) => false,
        Err(_) => {
            failed = true;
            true
        }
    });
    if !exited || failed {
        kill_group(child);
        return None;
    }
    status
}

/// Joins the reader threads once they end; when something the child started still holds a pipe
/// at `deadline`, kills the group and stops the readers. Never leaves a reader thread behind.
fn join_readers<T>(
    child: &mut Child,
    deadline: Instant,
    stop: &AtomicBool,
    readers: Vec<JoinHandle<T>>,
) -> Option<Vec<T>> {
    let in_time = poll_until(deadline, || readers.iter().all(JoinHandle::is_finished));
    if !in_time {
        kill_group(child);
        // Something outside the group (`setsid`) may still hold a pipe: the readers stop anyway.
        stop.store(true, Ordering::Release);
    }
    let joined: Vec<T> = readers.into_iter().filter_map(|h| h.join().ok()).collect();
    in_time.then_some(joined)
}

/// Runs `program` with `args`, `stdin`/`stderr` redirected to null, enforcing a wall-clock
/// `timeout` and a `max_bytes` stdout cap. Kills and reaps the child process (and anything it
/// started in its process group) on timeout; the reader thread always ends and is joined.
///
/// Returns `Some(stdout)` only when the process exits cleanly within `timeout`, succeeds
/// (`status.success()`), and writes at most `max_bytes` bytes to stdout.
pub fn run_bounded(
    program: impl AsRef<OsStr>,
    args: &[&str],
    timeout: Duration,
    max_bytes: usize,
) -> Option<Vec<u8>> {
    let deadline = Instant::now() + timeout;
    let mut child = spawn_grouped(
        Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null()),
    )
    .ok()?;
    let Some(stdout) = child.stdout.take() else {
        kill_group(&mut child);
        return None;
    };
    let stop = Arc::new(AtomicBool::new(false));
    let reader_stop = Arc::clone(&stop);
    let reader = std::thread::spawn(move || {
        let (buf, exceeded) = read_bounded_and_drain(stdout, max_bytes, &reader_stop).ok()?;
        (!exceeded).then_some(buf)
    });

    let Some(status) = wait_until(&mut child, deadline) else {
        stop.store(true, Ordering::Release);
        let _ = reader.join();
        return None;
    };
    let out = join_readers(&mut child, deadline, &stop, vec![reader])?
        .into_iter()
        .next()
        .flatten()?;
    status.success().then_some(out)
}

/// Runs `program` with `args`, capturing both stdout and stderr (each capped), returning
/// `Some(BoundedOutput)` even when the process exits with a non-zero exit code (for example
/// `pacman -Q` when only a subset of queried packages is installed).
///
/// Returns `None` if spawning fails, `timeout` elapses, or stdout exceeds `max_stdout`.
/// Excess stderr beyond `max_stderr` is truncated cleanly rather than failing the call.
/// The reader threads always end and are joined (the process group is killed on timeout).
pub fn run_bounded_output(
    program: impl AsRef<OsStr>,
    args: &[&str],
    timeout: Duration,
    max_stdout: usize,
    max_stderr: usize,
) -> Option<BoundedOutput> {
    let deadline = Instant::now() + timeout;
    let mut child = spawn_grouped(
        Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped()),
    )
    .ok()?;
    let (Some(stdout), Some(stderr)) = (child.stdout.take(), child.stderr.take()) else {
        kill_group(&mut child);
        return None;
    };

    let stop = Arc::new(AtomicBool::new(false));
    let (out_stop, err_stop) = (Arc::clone(&stop), Arc::clone(&stop));
    let out_reader = std::thread::spawn(move || {
        let (buf, exceeded) = read_bounded_and_drain(stdout, max_stdout, &out_stop).ok()?;
        (!exceeded).then_some(buf)
    });
    let err_reader = std::thread::spawn(move || {
        read_bounded_and_drain(stderr, max_stderr, &err_stop)
            .map(|(buf, _)| buf)
            .ok()
    });
    let readers = vec![out_reader, err_reader];

    let Some(status) = wait_until(&mut child, deadline) else {
        stop.store(true, Ordering::Release);
        for r in readers {
            let _ = r.join();
        }
        return None;
    };
    let mut joined = join_readers(&mut child, deadline, &stop, readers)?.into_iter();
    let stdout_buf = joined.next().flatten()?;
    let stderr_buf = joined.next().flatten().unwrap_or_default();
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
    let mut child = spawn_grouped(
        Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped()),
    )?;

    let (Some(mut stdout), Some(stderr)) = (child.stdout.take(), child.stderr.take()) else {
        kill_group(&mut child);
        return Err(io::Error::other("child stdout/stderr unavailable"));
    };

    let written_counter = AtomicU64::new(0);
    let abort_child = AtomicBool::new(false);
    let stop_readers = AtomicBool::new(false);

    let (status_res, copy_res, stderr_buf) = std::thread::scope(|s| {
        let out_handle = s.spawn(|| -> io::Result<u64> {
            let mut buf = [0u8; 64 * 1024];
            let mut total: u64 = 0;
            loop {
                if !wait_readable(stdout.as_raw_fd(), &stop_readers)? {
                    return Err(stopped());
                }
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

        let stop_err = &stop_readers;
        let err_handle = s.spawn(move || -> Vec<u8> {
            read_bounded_and_drain(stderr, max_stderr, stop_err)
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
                kill_group(&mut child);
                break Err(io::Error::other("aborted while streaming output"));
            }
            match child.try_wait() {
                Ok(Some(status)) => break Ok(status),
                Ok(None) => {
                    let now = Instant::now();
                    if now >= deadline {
                        kill_group(&mut child);
                        break Err(io::Error::new(io::ErrorKind::TimedOut, "command timed out"));
                    }
                    let remaining = deadline.saturating_duration_since(now);
                    std::thread::sleep(poll.min(remaining));
                    poll = (poll * 2).min(Duration::from_millis(25));
                }
                Err(e) => {
                    kill_group(&mut child);
                    break Err(e);
                }
            }
        };

        // The child is gone; something it started may still hold a pipe. Give the readers until
        // the deadline, then end the group so the scoped threads can be joined.
        let status_res = match status_res {
            Ok(status) if !poll_until(deadline, || out_handle.is_finished() && err_handle.is_finished()) => {
                kill_group(&mut child);
                let _ = status;
                Err(io::Error::new(io::ErrorKind::TimedOut, "command output did not end"))
            }
            other => other,
        };
        // The child (and its group) is gone, or the readers finished: readers kept waiting only by
        // a pipe held outside the group stop now, so the joins below are bounded.
        stop_readers.store(true, Ordering::Release);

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

    /// Whether `pid` is still running (absent or a zombie counts as gone).
    fn alive(pid: &str) -> bool {
        std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .ok()
            .and_then(|s| s.rfind(')').map(|i| !s[i + 1..].trim_start().starts_with('Z')))
            .unwrap_or(false)
    }

    fn gone_soon(pid: &str) -> bool {
        poll_until(Instant::now() + Duration::from_secs(2), || !alive(pid))
    }

    #[test]
    fn lingering_grandchild_neither_blocks_nor_leaks() {
        let dir = std::env::temp_dir().join(format!("cmd-group-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let pidfile = dir.join("pid");
        let script = format!("sleep 5 & echo $! > '{}'; printf hi", pidfile.display());

        // The shell exits at once but its background `sleep` keeps stdout open: the reader must
        // not wait 5 s for it, and the `sleep` must not outlive the call.
        for run in 0..3 {
            let start = Instant::now();
            let ok = match run {
                0 => run_bounded("sh", &["-c", &script], Duration::from_millis(300), 64).is_some(),
                1 => run_bounded_output("sh", &["-c", &script], Duration::from_millis(300), 64, 64)
                    .is_some(),
                _ => {
                    let mut sink = Vec::new();
                    run_bounded_to_writer(
                        "sh",
                        &["-c", &script],
                        &mut sink,
                        Duration::from_millis(300),
                        64,
                        64,
                        |_| {},
                    )
                    .is_ok()
                }
            };
            assert!(!ok, "run {run}: output never ended in time");
            assert!(start.elapsed() < Duration::from_secs(2), "run {run} blocked on the reader");
            let pid = std::fs::read_to_string(&pidfile).unwrap();
            assert!(gone_soon(pid.trim()), "run {run}: grandchild survived");
        }

        // On timeout the whole group goes, not only the direct child.
        let script = format!("sleep 30 & echo $! > '{}'; sleep 30", pidfile.display());
        let start = Instant::now();
        assert_eq!(run_bounded("sh", &["-c", &script], Duration::from_millis(300), 64), None);
        assert!(start.elapsed() < Duration::from_secs(2));
        let pid = std::fs::read_to_string(&pidfile).unwrap();
        assert!(gone_soon(pid.trim()), "grandchild survived the timeout");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn escaped_descendant_cannot_stretch_the_timeout() {
        let dir = std::env::temp_dir().join(format!("cmd-setsid-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let pidfile = dir.join("pid");
        // `setsid` leaves our process group, so the group kill misses it; it keeps the pipes open
        // for 3 s. The call must still end near its 300 ms timeout.
        let script = format!("setsid sleep 3 & echo $! > '{}'; printf hi", pidfile.display());
        let cleanup = |pidfile: &std::path::Path| {
            if let Ok(pid) = std::fs::read_to_string(pidfile) {
                let _ = Command::new("kill").args(["-9", pid.trim()]).status();
            }
        };
        for run in 0..3 {
            let start = Instant::now();
            let ok = match run {
                0 => run_bounded("sh", &["-c", &script], Duration::from_millis(300), 64).is_some(),
                1 => run_bounded_output("sh", &["-c", &script], Duration::from_millis(300), 64, 64)
                    .is_some(),
                _ => {
                    let mut sink = Vec::new();
                    run_bounded_to_writer(
                        "sh",
                        &["-c", &script],
                        &mut sink,
                        Duration::from_millis(300),
                        64,
                        64,
                        |_| {},
                    )
                    .is_ok()
                }
            };
            let took = start.elapsed();
            cleanup(&pidfile);
            assert!(!ok, "run {run}: output never ended in time");
            assert!(took < Duration::from_millis(1500), "run {run} took {took:?}");
        }
        let _ = std::fs::remove_dir_all(&dir);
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
