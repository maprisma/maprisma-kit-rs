//! Whether an app's window is shown, from the pid file the window writes while it is shown
//! (`$XDG_RUNTIME_DIR/<app>/window.pid`, removed when it hides or ends):
//!
//! ```text
//! 4242 123456
//! ```
//!
//! the window's pid and its start time (field 22 of `/proc/<pid>/stat`). The file is trusted only
//! while the process it names runs: the same pid, the same start time (a reused pid does not
//! count) and the app's program name (`comm`). A missing or broken file, or one whose window is
//! gone (a crash leaves the file), means hidden.
use crate::files::read_regular_file;
use crate::stamp::Cached;
use std::path::Path;

/// A pid file is one short line; a larger file is not ours.
pub const MAX_PID_FILE_BYTES: u64 = 64;

/// A process as a pid file (or a state file) names it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Process {
    pub pid: u32,
    /// Start time in clock ticks since boot (field 22 of `/proc/<pid>/stat`).
    pub start: u64,
}

/// `"<pid> <start>"` (one line, both above 0, nothing more), or None.
pub fn parse_pid_file(text: &str) -> Option<Process> {
    let mut words = text.split_whitespace();
    let pid = words.next()?.parse::<u32>().ok().filter(|p| *p > 0)?;
    let start = words.next()?.parse::<u64>().ok().filter(|s| *s > 0)?;
    words.next().is_none().then_some(Process { pid, start })
}

/// Field 22 (`starttime`) of a stat line; the name in field 2 may hold spaces or ')', so the
/// fields are counted after the last ')'.
pub fn start_time(stat: &str) -> Option<u64> {
    let rest = &stat[stat.rfind(')')? + 1..];
    rest.split_whitespace().nth(19)?.parse().ok()
}

/// Field 3 (`state`) of a stat line: `R`, `S`, `D`, `Z` (zombie), `X` (dead), … counted after the
/// last ')' as [`start_time`] does.
pub fn state(stat: &str) -> Option<char> {
    stat[stat.rfind(')')? + 1..].split_whitespace().next()?.chars().next()
}

/// A stat line of a process that still runs (not a zombie or dead one waiting to be reaped) with
/// start time `start`.
pub fn runs_since(stat: &str, start: u64) -> bool {
    !matches!(state(stat), Some('Z' | 'X' | 'x') | None) && start_time(stat) == Some(start)
}

/// The process runs under `proc` (normally /proc) with that start time and the program name
/// `comm` (as `/proc/<pid>/comm` has it: at most 15 bytes); a zombie or dead process (a crashed
/// window its parent hasn't reaped) does not count.
pub fn alive(proc: &Path, p: Process, comm: &str) -> bool {
    let dir = proc.join(p.pid.to_string());
    let named = std::fs::read_to_string(dir.join("comm")).map(|c| c.trim_end() == comm).unwrap_or(false);
    named && std::fs::read_to_string(dir.join("stat")).is_ok_and(|stat| runs_since(&stat, p.start))
}

/// A pid file read once now: whether it names a running `comm` window.
pub fn shown(file: &Path, proc: &Path, comm: &str) -> bool {
    PidReader::default().shown(file, proc, comm)
}

/// [`shown`] for a bar that looks every second: the pid file is read again only when it changed
/// (one `stat` per look); whether the window it names still runs is checked every time.
#[derive(Default)]
pub struct PidReader {
    pid: Cached<Option<Process>>,
}

impl PidReader {
    pub fn shown(&mut self, file: &Path, proc: &Path, comm: &str) -> bool {
        // one short line; a link, a FIFO or anything larger is not ours
        let process = *self.pid.get(file, |f| read_regular_file(f, MAX_PID_FILE_BYTES).as_deref().and_then(parse_pid_file));
        process.is_some_and(|p| alive(proc, p, comm))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("kit-applet-pid-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn parsing() {
        assert_eq!(parse_pid_file("42 777\n"), Some(Process { pid: 42, start: 777 }));
        assert_eq!(parse_pid_file("42"), None, "no start time: not trusted");
        assert_eq!(parse_pid_file("0 777"), None);
        assert_eq!(parse_pid_file("42 0"), None);
        assert_eq!(parse_pid_file("42 777 9"), None);
        assert_eq!(parse_pid_file("x y"), None);
        assert_eq!(parse_pid_file(""), None);
    }

    #[test]
    fn start_times() {
        assert_eq!(
            start_time("42 (a) b)) S 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 123456 9"),
            Some(123456),
            "a name with ') ' in it"
        );
        assert_eq!(start_time("42 (maprisma-app) S 1"), None);
        assert_eq!(start_time("garbage"), None);
        let own = std::fs::read_to_string("/proc/self/stat").unwrap();
        assert!(start_time(&own).unwrap() > 0);
    }

    #[test]
    fn states() {
        let line = |state: &str| format!("42 (a) b)) {state} 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 123456 9");
        assert_eq!(state(&line("S")), Some('S'));
        assert_eq!(state(&line("Z")), Some('Z'));
        assert_eq!(state("garbage"), None);
        assert!(runs_since(&line("S"), 123456));
        assert!(runs_since(&line("R"), 123456));
        assert!(runs_since(&line("D"), 123456));
        assert!(!runs_since(&line("S"), 123457), "another start time: a reused pid");
        assert!(!runs_since(&line("Z"), 123456), "a zombie");
        assert!(!runs_since(&line("X"), 123456), "dead");
        assert!(!runs_since("42 (a)", 123456));
        let own = std::fs::read_to_string("/proc/self/stat").unwrap();
        assert!(runs_since(&own, start_time(&own).unwrap()));
    }

    #[test]
    fn reading_the_file() {
        let root = temp("read");
        let proc = root.join("proc");
        let file = root.join("window.pid");
        let comm = "maprisma-app";
        assert!(!shown(&file, &proc, comm), "no file: hidden");
        std::fs::write(&file, "4242 5000\n").unwrap();
        let stat = |start: u64| format!("4242 (maprisma-app) S 1 4242 4242 0 -1 4194560 100 0 0 0 5 3 0 0 20 0 30 0 {start} 1000 50");
        assert!(!shown(&file, &proc, comm), "its window is gone (a crash left the file)");
        std::fs::create_dir_all(proc.join("4242")).unwrap();
        std::fs::write(proc.join("4242/stat"), stat(5000)).unwrap();
        std::fs::write(proc.join("4242/comm"), "bash\n").unwrap();
        assert!(!shown(&file, &proc, comm), "the pid belongs to another program now");
        std::fs::write(proc.join("4242/comm"), "maprisma-app\n").unwrap();
        assert!(shown(&file, &proc, comm));
        std::fs::write(proc.join("4242/stat"), stat(9999)).unwrap();
        assert!(!shown(&file, &proc, comm), "the pid was reused by a later window");
        std::fs::write(proc.join("4242/stat"), stat(5000).replace(") S ", ") Z ")).unwrap();
        assert!(!shown(&file, &proc, comm), "the window crashed, its parent hasn't reaped it");
        std::fs::write(proc.join("4242/stat"), stat(5000)).unwrap();
        assert!(shown(&file, &proc, comm));
        std::fs::write(&file, "x".repeat(100)).unwrap();
        assert!(!shown(&file, &proc, comm), "too large");
        std::fs::remove_file(&file).unwrap();
        let other = root.join("other.pid");
        std::fs::write(&other, "4242 5000\n").unwrap();
        std::os::unix::fs::symlink(&other, &file).unwrap();
        assert!(!shown(&file, &proc, comm), "a link is not followed");
        std::fs::remove_file(&file).unwrap();
        let name = std::ffi::CString::new(file.clone().into_os_string().into_encoded_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        assert!(!shown(&file, &proc, comm), "a FIFO is not waited on");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn reader_rereads_only_changes_but_checks_proc_each_time() {
        let root = temp("reader");
        let proc = root.join("proc");
        let file = root.join("window.pid");
        let mut reader = PidReader::default();
        std::fs::create_dir_all(proc.join("7")).unwrap();
        std::fs::write(proc.join("7/comm"), "maprisma-app\n").unwrap();
        std::fs::write(proc.join("7/stat"), "7 (maprisma-app) S 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 99 1").unwrap();
        std::fs::write(&file, "7 99\n").unwrap();
        assert!(reader.shown(&file, &proc, "maprisma-app"));
        std::fs::remove_dir_all(proc.join("7")).unwrap();
        assert!(!reader.shown(&file, &proc, "maprisma-app"), "the process is looked at every time");
        std::fs::remove_file(&file).unwrap();
        assert!(!reader.shown(&file, &proc, "maprisma-app"));
        std::fs::remove_dir_all(&root).unwrap();
    }
}
