//! Shared client for the `maprisma-voice` dictation service (`com.maprisma.Voice1` /
//! `maprisma-voice dictate --events`) and perceptual microphone level / waveform helpers.
//!
//! All voice settings live centrally in `~/.config/maprisma-voice/settings.json` (managed via
//! Maprisma Settings › Voice). Apps discover `maprisma-voice` with [`executable`], query readiness
//! with [`available`], and stream live dictation events with [`VoiceSession::start`]. Subprocesses
//! are spawned directly with an argv list (never through a shell), stdout is strictly bounded, and
//! dropping a [`VoiceSession`] closes stdin and terminates the child so the microphone is never
//! left open.

use std::f32::consts::PI;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Map, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{Notify, mpsc};

/// Maximum accepted byte length for a single JSON event line from `dictate --events`.
pub const MAX_LINE_BYTES: usize = 64 * 1024;

/// Maximum accepted stdout size for `maprisma-voice status --json`.
pub const STATUS_MAX_BYTES: usize = 64 * 1024;

/// Wall-clock timeout for `maprisma-voice status --json` (first call may D-Bus-activate the daemon).
pub const STATUS_TIMEOUT: Duration = Duration::from_secs(8);

/// Grace period after [`VoiceSession::cancel`] before escalating to killing an unresponsive child.
const CANCEL_TIMEOUT: Duration = Duration::from_secs(5);

/// Grace period to reap a child after stdout closes or a terminal `closed` event arrives.
const EXIT_GRACE: Duration = Duration::from_secs(2);

/// Maximum stderr tail kept for diagnostics if `dictate --events` exits abnormally.
const STDERR_MAX_BYTES: usize = 2048;

/// Converts linear microphone RMS (`0.0..=1.0`) into a perceptual `0.0..=1.0` level for rings and
/// mic meters: `-50 dBFS` and below maps to `0.0`, `-16 dBFS` and above maps to `1.0`.
///
/// Non-finite (`NaN`, `±inf`) and non-positive values return `0.0`.
pub fn level_from_rms(rms: f64) -> f32 {
    if !rms.is_finite() || rms <= 0.0 {
        return 0.0;
    }
    let db = 20.0 * rms.log10();
    ((db + 50.0) / 34.0).clamp(0.0, 1.0) as f32
}

/// Visual bar heights (px, `3.0..=22.0`) for the 5-bar live microphone waveform while listening.
///
/// Matches `maprisma-dictation/overlay/src/aura.rs`: center-weighted `[0.62, 0.86, 1.0, 0.86, 0.62]`
/// profile, perceptual `lvl.powf(0.72)` lift, gentle idle wave when `live && !reduced`, and flat
/// `[3.0; 5]` dots when `!live`.
pub fn mic_bar_heights(levels: [f32; 5], t: f32, live: bool, reduced: bool) -> [f32; 5] {
    const PROFILE: [f32; 5] = [0.62, 0.86, 1.0, 0.86, 0.62];
    if !live {
        return [3.0; 5];
    }
    let mut out = [3.0; 5];
    for i in 0..5 {
        let raw = if levels[i].is_finite() { levels[i] } else { 0.0 };
        let lvl = raw.clamp(0.0, 1.0);
        // Gentle perceptual lift so modest desk-distance speech clearly animates the bars.
        let shaped = lvl.powf(0.72);
        let idle = if reduced || !t.is_finite() {
            0.35
        } else {
            0.5 + 0.5 * (2.0 * PI * 1.4 * t + i as f32 * 0.95).sin()
        };
        let base = 3.5 + 1.8 * idle * (1.0 - shaped);
        out[i] = (base + 17.5 * shaped * PROFILE[i]).clamp(3.0, 22.0);
    }
    out
}

/// Parsed response of `maprisma-voice status --json`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct VoiceStatus {
    /// Whether `maprisma-voice` is installed and returned a valid status JSON object.
    pub installed: bool,
    /// Whether dictation is switched on in `~/.config/maprisma-voice/settings.json`.
    pub enabled: bool,
    /// Whether the active engine and recorder are ready to listen right now.
    pub ready: bool,
    /// Machine reason code when not ready (e.g. `"disabled"`, `"no_model"`, `"no_recorder"`).
    pub why_not: String,
    /// Human-readable status or error message in the service's language.
    pub message: String,
    /// Active engine identifier (e.g. `"whisper"`, `"online"`, `"voxtype"`).
    pub engine: String,
    /// True when an external engine types into the focused window directly instead of returning text.
    pub typed_by_engine: bool,
    /// Configured noise filter mode (e.g. `"off"`, `"standard"`, `"strong"`).
    pub noise_filter: String,
    /// Configured VAD sensitivity (e.g. `"sensitive"`, `"normal"`, `"strict"`).
    pub vad_sensitivity: String,
    /// Whether the Whisper/online hallucination filter is enabled.
    pub hallucination_filter: bool,
    /// Media playback behavior while listening (e.g. `"keep"`, `"pause"`, `"duck"`).
    pub media_during_dictation: String,
}

impl VoiceStatus {
    /// Status representing a missing or unresponsive `maprisma-voice` installation.
    pub fn missing() -> Self {
        Self::default()
    }

    /// Returns `true` only when the service is installed, enabled, and ready for dictation.
    pub fn usable(&self) -> bool {
        self.installed && self.enabled && self.ready
    }

    /// Parses a `maprisma-voice status --json` payload; malformed or non-object JSON yields
    /// [`VoiceStatus::missing`].
    pub fn parse(json: &str) -> Self {
        let Ok(Value::Object(map)) = serde_json::from_str::<Value>(json.trim()) else {
            return Self::missing();
        };
        Self {
            installed: true,
            enabled: bool_field(&map, "enabled"),
            ready: bool_field(&map, "ready"),
            why_not: str_field(&map, "why_not"),
            message: str_field(&map, "message"),
            engine: str_field(&map, "engine"),
            typed_by_engine: bool_field(&map, "typed_by_engine"),
            noise_filter: str_field_or(&map, "noise_filter", "standard"),
            vad_sensitivity: str_field_or(&map, "vad_sensitivity", "normal"),
            hallucination_filter: bool_field_or(&map, "hallucination_filter", true),
            media_during_dictation: str_field_or(&map, "media_during_dictation", "keep"),
        }
    }
}

/// One typed event line emitted by `maprisma-voice dictate --events`.
#[derive(Debug, Clone, PartialEq)]
pub enum VoiceEvent {
    /// Session started with the given daemon session ID.
    Started(String),
    /// Lifecycle state transition: `"listening"`, `"transcribing"`, `"done"`, `"cancelled"`, or `"error"`.
    State(String),
    /// Linear microphone RMS level clamped to `0.0..=1.0` (~20 Hz while listening).
    Level(f64),
    /// Whole partial transcript recognized so far (local Whisper).
    Partial(String),
    /// Final dictation result. When `typed` is `true`, an external engine already typed the text.
    Final {
        text: String,
        typed: bool,
        engine: String,
    },
    /// Error emitted before `Closed("error")` (or synthetic `"exited"` if the process died).
    Error { code: String, message: String },
    /// Terminal event: `"finished"`, `"silence"`, `"no_speech"`, `"cancelled"`, `"preempted"`,
    /// `"error"`, or `"exited"`.
    Closed(String),
}

fn str_field(map: &Map<String, Value>, key: &str) -> String {
    map.get(key)
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

fn str_field_or(map: &Map<String, Value>, key: &str, default: &str) -> String {
    map.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(default)
        .to_string()
}

fn bool_field(map: &Map<String, Value>, key: &str) -> bool {
    bool_field_or(map, key, false)
}

fn bool_field_or(map: &Map<String, Value>, key: &str, default: bool) -> bool {
    map.get(key).and_then(Value::as_bool).unwrap_or(default)
}

/// Parses one JSON event line from `maprisma-voice dictate --events`.
///
/// Returns `None` for lines longer than [`MAX_LINE_BYTES`] (64 KiB), malformed JSON, non-object
/// values, or unknown/invalid event payloads.
pub fn parse_voice_event(line: &str) -> Option<VoiceEvent> {
    if line.len() > MAX_LINE_BYTES {
        return None;
    }
    let Value::Object(map) = serde_json::from_str::<Value>(line).ok()? else {
        return None;
    };
    match map.get("event").and_then(Value::as_str)? {
        "started" => Some(VoiceEvent::Started(str_field(&map, "session"))),
        "state" => {
            let state = str_field(&map, "state");
            if state.is_empty() {
                None
            } else {
                Some(VoiceEvent::State(state))
            }
        }
        "level" => {
            let rms = map.get("rms").and_then(Value::as_f64)?;
            if !rms.is_finite() {
                return None;
            }
            Some(VoiceEvent::Level(rms.clamp(0.0, 1.0)))
        }
        "partial" => Some(VoiceEvent::Partial(str_field(&map, "text"))),
        "final" => Some(VoiceEvent::Final {
            text: str_field(&map, "text"),
            typed: bool_field(&map, "typed"),
            engine: str_field(&map, "engine"),
        }),
        "error" => Some(VoiceEvent::Error {
            code: str_field(&map, "code"),
            message: str_field(&map, "message"),
        }),
        "closed" => {
            let reason = str_field(&map, "reason");
            Some(VoiceEvent::Closed(if reason.is_empty() {
                "exited".to_string()
            } else {
                reason
            }))
        }
        _ => None,
    }
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Locates `maprisma-voice` by checking `~/.local/bin/maprisma-voice` first, then each entry in
/// `PATH`, returning the first executable regular file.
pub fn executable() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from);
    let path = std::env::var("PATH").unwrap_or_default();
    executable_in(home.as_deref(), &path)
}

/// Testable version of [`executable`] taking explicit `home` and colon-separated `path`.
pub fn executable_in(home: Option<&Path>, path: &str) -> Option<PathBuf> {
    if let Some(h) = home
        && !h.as_os_str().is_empty()
    {
        let candidate = h.join(".local/bin/maprisma-voice");
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    for dir in path.split(':') {
        let dir_path = Path::new(dir);
        if dir.is_empty() || !dir_path.is_absolute() {
            continue;
        }
        let candidate = dir_path.join("maprisma-voice");
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

/// Queries `maprisma-voice status --json` using [`executable`].
///
/// Returns [`VoiceStatus::missing`] if the binary is absent, exits non-zero, exceeds 64 KiB, or
/// does not answer within 8 seconds.
pub async fn available() -> VoiceStatus {
    match executable() {
        Some(exe) => available_exe(&exe).await,
        None => VoiceStatus::missing(),
    }
}

/// Runs `exe status --json` directly (no shell) with null stdin/stderr, stdout bounded to
/// [`STATUS_MAX_BYTES`] (64 KiB), and a [`STATUS_TIMEOUT`] (8 s) timeout. Kills and reaps the
/// child on timeout or stdout overflow.
pub async fn available_exe(exe: &Path) -> VoiceStatus {
    available_exe_with_timeout(exe, STATUS_TIMEOUT).await
}

async fn available_exe_with_timeout(exe: &Path, timeout: Duration) -> VoiceStatus {
    let mut child = match tokio::process::Command::new(exe)
        .args(["status", "--json"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
    {
        Ok(c) => c,
        Err(_) => return VoiceStatus::missing(),
    };

    let Some(mut stdout) = child.stdout.take() else {
        let _ = child.kill().await;
        return VoiceStatus::missing();
    };

    let run = async {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            let n = stdout.read(&mut chunk).await.ok()?;
            if n == 0 {
                break;
            }
            if buf.len().saturating_add(n) > STATUS_MAX_BYTES {
                return None;
            }
            buf.extend_from_slice(&chunk[..n]);
        }
        let status = child.wait().await.ok()?;
        if !status.success() {
            return None;
        }
        Some(buf)
    };

    match tokio::time::timeout(timeout, run).await {
        Ok(Some(bytes)) => {
            let text = String::from_utf8_lossy(&bytes);
            VoiceStatus::parse(&text)
        }
        Ok(None) | Err(_) => {
            let _ = child.kill().await;
            VoiceStatus::missing()
        }
    }
}

/// Incrementally splits arbitrary byte chunks into UTF-8 lines, stripping trailing `\r` and
/// dropping any line longer than `max_line` bytes so memory stays strictly bounded.
struct BoundedLineSplitter {
    max_line: usize,
    buf: Vec<u8>,
    skipping: bool,
}

impl BoundedLineSplitter {
    fn new(max_line: usize) -> Self {
        Self {
            max_line,
            buf: Vec::new(),
            skipping: false,
        }
    }

    fn push_bytes(&mut self, bytes: &[u8], out: &mut Vec<String>) {
        for &b in bytes {
            if b == b'\n' {
                if !self.skipping {
                    if self.buf.last() == Some(&b'\r') {
                        self.buf.pop();
                    }
                    out.push(String::from_utf8_lossy(&self.buf).into_owned());
                }
                self.buf.clear();
                self.skipping = false;
            } else if !self.skipping {
                self.buf.push(b);
                if self.buf.len() > self.max_line {
                    self.buf.clear();
                    self.skipping = true;
                }
            }
        }
    }

    fn finish(&mut self, out: &mut Vec<String>) {
        if !self.skipping && !self.buf.is_empty() {
            if self.buf.last() == Some(&b'\r') {
                self.buf.pop();
            }
            out.push(String::from_utf8_lossy(&self.buf).into_owned());
        }
        self.buf.clear();
        self.skipping = false;
    }
}

#[derive(Debug, Clone, Copy)]
enum SessionCmd {
    Finish,
    Cancel,
}

struct AbortOnDrop(tokio::task::AbortHandle);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Cloneable control handle for sending `finish` / `cancel` to an active [`VoiceSession`].
#[derive(Debug, Clone)]
pub struct VoiceControls {
    cmd_tx: mpsc::UnboundedSender<SessionCmd>,
}

impl VoiceControls {
    /// Stops listening and asks `maprisma-voice` to transcribe (`finish\n`).
    pub fn finish(&self) {
        let _ = self.cmd_tx.send(SessionCmd::Finish);
    }

    /// Cancels dictation without returning text (`cancel\n`).
    pub fn cancel(&self) {
        let _ = self.cmd_tx.send(SessionCmd::Cancel);
    }
}

/// Active `maprisma-voice dictate --events` session.
///
/// Events stream over [`Self::events`] (or [`Self::recv`]). Call [`Self::finish`] to transcribe
/// what was heard, [`Self::cancel`] to abort without text, or drop the session to immediately
/// close stdin and terminate the child so the microphone is never left open.
pub struct VoiceSession {
    /// Stream of parsed [`VoiceEvent`]s ending after [`VoiceEvent::Closed`].
    pub events: mpsc::Receiver<VoiceEvent>,
    cmd_tx: Option<mpsc::UnboundedSender<SessionCmd>>,
    stdin_task: tokio::task::JoinHandle<()>,
    reader_task: tokio::task::JoinHandle<()>,
    child: Arc<Mutex<Option<tokio::process::Child>>>,
}

impl VoiceSession {
    /// Starts a dictation session using [`executable`].
    ///
    /// When `release` is `true`, passes `--release` so the session listens until [`Self::finish`]
    /// is called; when `false`, the daemon finishes automatically on silence.
    pub fn start(app_id: &str, language: Option<&str>, release: bool) -> io::Result<Self> {
        let exe = executable().ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotFound, "maprisma-voice is not installed")
        })?;
        Self::start_exe(&exe, app_id, language, release)
    }

    /// Starts a dictation session against a specific `maprisma-voice` executable (useful for tests).
    pub fn start_exe(
        exe: &Path,
        app_id: &str,
        language: Option<&str>,
        release: bool,
    ) -> io::Result<Self> {
        Self::start_exe_with_cancel_timeout(exe, app_id, language, release, CANCEL_TIMEOUT)
    }

    fn start_exe_with_cancel_timeout(
        exe: &Path,
        app_id: &str,
        language: Option<&str>,
        release: bool,
        cancel_timeout: Duration,
    ) -> io::Result<Self> {
        let app_id = app_id.trim();
        if app_id.is_empty() || app_id.starts_with('-') || app_id.chars().any(char::is_control) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "app_id must be a non-empty name not starting with '-'",
            ));
        }

        let handle = tokio::runtime::Handle::try_current()
            .map_err(|_| io::Error::other("VoiceSession::start requires an active Tokio runtime"))?;

        let mut args: Vec<&str> = vec!["dictate", "--events"];
        if release {
            args.push("--release");
        }
        args.push("--app-id");
        args.push(app_id);
        if let Some(lang) = language.map(str::trim).filter(|l| !l.is_empty()) {
            if lang.starts_with('-') || lang.chars().any(char::is_control) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "language must not start with '-' or contain control characters",
                ));
            }
            args.push("--language");
            args.push(lang);
        }

        let mut child = tokio::process::Command::new(exe)
            .args(&args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| io::Error::other("failed to pipe maprisma-voice stdin"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| io::Error::other("failed to pipe maprisma-voice stdout"))?;
        let stderr = child.stderr.take();

        let child = Arc::new(Mutex::new(Some(child)));
        let (events_tx, events_rx) = mpsc::channel::<VoiceEvent>(128);
        let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<SessionCmd>();
        let cancelled = Arc::new(AtomicBool::new(false));
        let closed = Arc::new(AtomicBool::new(false));
        let closed_notify = Arc::new(Notify::new());

        let stdin_child = Arc::clone(&child);
        let stdin_cancelled = Arc::clone(&cancelled);
        let stdin_closed = Arc::clone(&closed);
        let stdin_notify = Arc::clone(&closed_notify);
        let stdin_task = handle.spawn(async move {
            let mut stdin = stdin;
            while let Some(cmd) = cmd_rx.recv().await {
                match cmd {
                    SessionCmd::Finish => {
                        if stdin.write_all(b"finish\n").await.is_err()
                            || stdin.flush().await.is_err()
                        {
                            break;
                        }
                    }
                    SessionCmd::Cancel => {
                        stdin_cancelled.store(true, Ordering::SeqCst);
                        let _ = stdin.write_all(b"cancel\n").await;
                        let _ = stdin.flush().await;
                        if !stdin_closed.load(Ordering::SeqCst) {
                            let _ =
                                tokio::time::timeout(cancel_timeout, stdin_notify.notified()).await;
                        }
                        drop(stdin);
                        if !stdin_closed.load(Ordering::SeqCst)
                            && let Ok(mut guard) = stdin_child.lock()
                            && let Some(ref mut proc) = *guard
                        {
                            let _ = proc.start_kill();
                        }
                        return;
                    }
                }
            }
            drop(stdin);
        });

        let stdin_abort = stdin_task.abort_handle();
        let reader_child = Arc::clone(&child);
        let reader_cancelled = Arc::clone(&cancelled);
        let reader_closed = Arc::clone(&closed);
        let reader_notify = Arc::clone(&closed_notify);
        let reader_task = handle.spawn(async move {
            let stderr_task = stderr.map(|mut err| {
                tokio::spawn(async move {
                    let mut tail = Vec::new();
                    let mut buf = [0u8; 512];
                    while let Ok(n) = err.read(&mut buf).await {
                        if n == 0 {
                            break;
                        }
                        tail.extend_from_slice(&buf[..n]);
                        if tail.len() > STDERR_MAX_BYTES {
                            let drop_n = tail.len() - STDERR_MAX_BYTES;
                            tail.drain(..drop_n);
                        }
                    }
                    tail
                })
            });
            let _stderr_guard = stderr_task.as_ref().map(|h| AbortOnDrop(h.abort_handle()));

            let mut stdout = stdout;
            let mut splitter = BoundedLineSplitter::new(MAX_LINE_BYTES);
            let mut lines = Vec::new();
            let mut chunk = [0u8; 4096];
            let mut saw_error = false;
            let mut saw_closed = false;

            while let Ok(n) = stdout.read(&mut chunk).await {
                if n == 0 {
                    break;
                }
                splitter.push_bytes(&chunk[..n], &mut lines);
                for line in lines.drain(..) {
                    let Some(event) = parse_voice_event(&line) else {
                        continue;
                    };
                    if matches!(event, VoiceEvent::Error { .. }) {
                        saw_error = true;
                    }
                    let is_closed = matches!(event, VoiceEvent::Closed(_));
                    if events_tx.send(event).await.is_err() {
                        saw_closed = true;
                        break;
                    }
                    if is_closed {
                        saw_closed = true;
                        break;
                    }
                }
                if saw_closed {
                    break;
                }
            }

            if !saw_closed {
                splitter.finish(&mut lines);
                for line in lines.drain(..) {
                    let Some(event) = parse_voice_event(&line) else {
                        continue;
                    };
                    if matches!(event, VoiceEvent::Error { .. }) {
                        saw_error = true;
                    }
                    let is_closed = matches!(event, VoiceEvent::Closed(_));
                    if events_tx.send(event).await.is_err() {
                        saw_closed = true;
                        break;
                    }
                    if is_closed {
                        saw_closed = true;
                        break;
                    }
                }
            }

            reader_closed.store(true, Ordering::SeqCst);
            reader_notify.notify_one();
            stdin_abort.abort();

            let mut exit_code: Option<i32> = None;
            let taken = reader_child.lock().ok().and_then(|mut g| g.take());
            if let Some(mut proc) = taken {
                match tokio::time::timeout(EXIT_GRACE, proc.wait()).await {
                    Ok(Ok(status)) => exit_code = status.code(),
                    _ => {
                        let _ = proc.kill().await;
                    }
                }
            }

            if !saw_closed {
                if reader_cancelled.load(Ordering::SeqCst) {
                    let _ = events_tx.send(VoiceEvent::Closed("cancelled".into())).await;
                } else {
                    let stderr_text = if let Some(handle) = stderr_task {
                        let bytes = tokio::time::timeout(Duration::from_millis(200), handle)
                            .await
                            .ok()
                            .and_then(Result::ok)
                            .unwrap_or_default();
                        String::from_utf8_lossy(&bytes).trim().to_string()
                    } else {
                        String::new()
                    };
                    if exit_code != Some(0) && !saw_error {
                        let message = stderr_text
                            .lines()
                            .rev()
                            .find(|l| !l.trim().is_empty())
                            .map(str::to_string)
                            .unwrap_or_else(|| match exit_code {
                                Some(code) => format!("maprisma-voice ended ({code})."),
                                None => "maprisma-voice ended unexpectedly.".to_string(),
                            });
                        let _ = events_tx
                            .send(VoiceEvent::Error {
                                code: "exited".into(),
                                message,
                            })
                            .await;
                    }
                    let _ = events_tx.send(VoiceEvent::Closed("exited".into())).await;
                }
            }
        });

        Ok(Self {
            events: events_rx,
            cmd_tx: Some(cmd_tx),
            stdin_task,
            reader_task,
            child,
        })
    }

    /// Returns a cloneable control handle for triggering [`finish`](VoiceControls::finish) or
    /// [`cancel`](VoiceControls::cancel) from UI callbacks while another task drains [`Self::events`].
    pub fn controls(&self) -> VoiceControls {
        let cmd_tx = self
            .cmd_tx
            .as_ref()
            .expect("cmd_tx is only taken in Drop")
            .clone();
        VoiceControls { cmd_tx }
    }

    /// Receives the next [`VoiceEvent`], or `None` once the session has ended.
    pub async fn recv(&mut self) -> Option<VoiceEvent> {
        self.events.recv().await
    }

    /// Stops listening and asks `maprisma-voice` to transcribe (`finish\n`).
    pub fn finish(&self) {
        if let Some(tx) = &self.cmd_tx {
            let _ = tx.send(SessionCmd::Finish);
        }
    }

    /// Cancels dictation without returning text (`cancel\n`).
    pub fn cancel(&self) {
        if let Some(tx) = &self.cmd_tx {
            let _ = tx.send(SessionCmd::Cancel);
        }
    }
}

impl Drop for VoiceSession {
    fn drop(&mut self) {
        self.cmd_tx.take();
        self.stdin_task.abort();
        self.reader_task.abort();
        if let Ok(mut guard) = self.child.lock()
            && let Some(ref mut proc) = *guard
        {
            let _ = proc.start_kill();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::AtomicUsize;

    fn temp_dir(tag: &str) -> PathBuf {
        static SEQ: AtomicUsize = AtomicUsize::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "maprisma-voice-test-{}-{tag}-{n}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_fake_voice(dir: &Path) -> PathBuf {
        let exe = dir.join("maprisma-voice");
        let d = dir.display();
        let script = format!(
            r#"#!/bin/sh
echo "$@" >> "{d}/args.log"
case "$1" in
  status)
    if [ -f "{d}/hang-status" ]; then echo $$ > "{d}/status.pid"; exec sleep 30; fi
    if [ -f "{d}/flood-status" ]; then
      python3 -c 'import sys; sys.stdout.write("x" * 70000); sys.stdout.flush()'
      exit 0
    fi
    if [ -f "{d}/fail-status" ]; then exit 4; fi
    cat "{d}/status.json"
    exit 0
    ;;
  dictate) ;;
  *) exit 2 ;;
esac
if [ -f "{d}/fail-start" ]; then
  echo '{{"event":"error","code":"start","message":"No model"}}'
  echo "Could not start: No model" >&2
  exit 1
fi
if [ -f "{d}/crash" ]; then
  echo '{{"event":"started","session":"s-crash"}}'
  echo "boom detail" >&2
  exit 2
fi
echo '{{"event":"started","session":"s1"}}'
echo 'not valid json'
echo '{{"event":"state","state":"listening"}}'
echo '{{"event":"level","rms":0.4}}'
echo '{{"event":"partial","text":"hello"}}'
if [ -f "{d}/deaf" ]; then
  echo $$ > "{d}/dictate.pid"
  exec sleep 30
fi
while IFS= read -r line; do
  echo "$line" >> "{d}/stdin.log"
  case "$line" in
    cancel)
      echo '{{"event":"state","state":"cancelled"}}'
      echo '{{"event":"closed","reason":"cancelled"}}'
      exit 1
      ;;
    *)
      echo '{{"event":"state","state":"transcribing"}}'
      echo '{{"event":"final","text":"hello world","typed":false,"engine":"whisper"}}'
      echo '{{"event":"state","state":"done"}}'
      echo '{{"event":"closed","reason":"finished"}}'
      exit 0
      ;;
  esac
done
echo "EOF" >> "{d}/stdin.log"
echo '{{"event":"state","state":"cancelled"}}'
echo '{{"event":"closed","reason":"cancelled"}}'
exit 1
"#
        );
        // Write via a short-lived child process so the test runner never holds a writable FD on
        // the script inode across concurrent `fork()` calls in other test threads (avoids ETXTBSY).
        {
            use std::io::Write;
            let mut writer = std::process::Command::new("sh")
                .args(["-c", r#"cat > "$1" && chmod 755 "$1""#, "sh"])
                .arg(&exe)
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap();
            writer
                .stdin
                .take()
                .unwrap()
                .write_all(script.as_bytes())
                .unwrap();
            assert!(writer.wait().unwrap().success());
        }
        std::fs::write(
            dir.join("status.json"),
            r#"{"enabled":true,"ready":true,"why_not":"","message":"Ready","engine":"whisper","typed_by_engine":false,"noise_filter":"standard","vad_sensitivity":"normal","hallucination_filter":true,"media_during_dictation":"duck"}"#,
        )
        .unwrap();
        exe
    }

    fn pid_running(pid: u32) -> bool {
        let path = format!("/proc/{pid}/stat");
        let Ok(stat) = std::fs::read_to_string(path) else {
            return false;
        };
        let Some(pos) = stat.rfind(')') else {
            return false;
        };
        !stat[pos + 1..].trim_start().starts_with('Z')
    }

    #[test]
    fn level_from_rms_maps_db_range_and_handles_edge_values() {
        assert_eq!(level_from_rms(0.0), 0.0);
        assert_eq!(level_from_rms(-0.5), 0.0);
        assert_eq!(level_from_rms(f64::NAN), 0.0);
        assert_eq!(level_from_rms(f64::INFINITY), 0.0);
        assert_eq!(level_from_rms(f64::NEG_INFINITY), 0.0);
        assert_eq!(level_from_rms(1.0), 1.0);
        // -50 dBFS -> 0.0
        assert!(level_from_rms(10f64.powf(-50.0 / 20.0)) < 1e-5);
        // -16 dBFS -> 1.0
        assert!((level_from_rms(10f64.powf(-16.0 / 20.0)) - 1.0).abs() < 1e-5);
        // -33 dBFS is midway between -50 and -16 -> 0.5
        let mid = level_from_rms(10f64.powf(-33.0 / 20.0));
        assert!((mid - 0.5).abs() < 1e-4, "mid={mid}");
        // Desk-mic room noise vs speech (matching aura.rs)
        assert!(level_from_rms(0.003) < 0.05);
        let speech = level_from_rms(0.05);
        assert!((0.4..0.8).contains(&speech), "speech={speech}");
    }

    #[test]
    fn mic_bar_heights_matches_aura_contract() {
        // Before live audio arrives: flat 3 px dots regardless of levels/t.
        assert_eq!(mic_bar_heights([0.9; 5], 0.5, false, false), [3.0; 5]);
        assert_eq!(mic_bar_heights([0.0; 5], 0.0, false, true), [3.0; 5]);

        // Live quiet room with animation: gentle low wave (> 3 px, < 6 px), varying across bars.
        let quiet = mic_bar_heights([0.0; 5], 0.25, true, false);
        assert!(quiet.iter().all(|&h| (3.4..=5.5).contains(&h)), "{quiet:?}");
        assert!(quiet.iter().any(|&h| (h - quiet[0]).abs() > 0.1));

        // Reduced motion quiet room: static uniform idle height (3.5 + 1.8 * 0.35 = 4.13).
        let reduced_quiet = mic_bar_heights([0.0; 5], 0.25, true, true);
        assert!(
            reduced_quiet.iter().all(|&h| (h - 4.13).abs() < 1e-4),
            "{reduced_quiet:?}"
        );

        // Modest speech: visibly taller than quiet, center bar tallest and symmetric.
        let speech = mic_bar_heights([0.35; 5], 0.25, true, true);
        assert!(speech[2] > 11.0 && speech[2] > speech[0], "{speech:?}");
        assert!((speech[0] - speech[4]).abs() < 1e-5);
        assert!((speech[1] - speech[3]).abs() < 1e-5);

        // Loud speech stays clamped at 22 px.
        let loud = mic_bar_heights([1.0; 5], 0.25, true, false);
        assert!(loud.iter().all(|&h| (3.0..=22.0).contains(&h)) && loud[2] >= 20.5, "{loud:?}");

        // Non-finite inputs never produce NaN.
        let safe = mic_bar_heights([f32::NAN, f32::INFINITY, -1.0, 2.0, 0.5], f32::NAN, true, false);
        assert!(safe.iter().all(|h| h.is_finite() && (3.0..=22.0).contains(h)));
    }

    #[test]
    fn voice_status_parse_and_usable() {
        let missing = VoiceStatus::missing();
        assert!(!missing.installed);
        assert!(!missing.usable());

        let ready = VoiceStatus::parse(
            r#"{
                "enabled": true,
                "ready": true,
                "why_not": "",
                "message": "Ready",
                "engine": "whisper",
                "typed_by_engine": false,
                "noise_filter": "strong",
                "vad_sensitivity": "strict",
                "hallucination_filter": true,
                "media_during_dictation": "pause"
            }"#,
        );
        assert!(ready.installed);
        assert!(ready.enabled);
        assert!(ready.ready);
        assert!(ready.usable());
        assert_eq!(ready.engine, "whisper");
        assert!(!ready.typed_by_engine);
        assert_eq!(ready.noise_filter, "strong");
        assert_eq!(ready.vad_sensitivity, "strict");
        assert!(ready.hallucination_filter);
        assert_eq!(ready.media_during_dictation, "pause");

        let not_ready = VoiceStatus::parse(
            r#"{"enabled":true,"ready":false,"why_not":"no_model","message":"No model","typed_by_engine":true}"#,
        );
        assert!(not_ready.installed);
        assert!(!not_ready.usable());
        assert_eq!(not_ready.why_not, "no_model");
        assert_eq!(not_ready.message, "No model");
        assert!(not_ready.typed_by_engine);
        // Omitted settings fall back to daemon defaults (parity with maprisma-kit Dart).
        assert_eq!(not_ready.noise_filter, "standard");
        assert_eq!(not_ready.vad_sensitivity, "normal");
        assert!(not_ready.hallucination_filter);
        assert_eq!(not_ready.media_during_dictation, "keep");

        for bad in ["", "nope", "[]", "42", "null"] {
            assert_eq!(VoiceStatus::parse(bad), VoiceStatus::missing(), "input={bad}");
        }
    }

    #[test]
    fn parse_voice_event_handles_all_kinds_and_bounds() {
        assert_eq!(
            parse_voice_event(r#"{"event":"started","session":"a1"}"#),
            Some(VoiceEvent::Started("a1".into()))
        );
        assert_eq!(
            parse_voice_event(r#"{"event":"state","state":"listening"}"#),
            Some(VoiceEvent::State("listening".into()))
        );
        assert_eq!(
            parse_voice_event(r#"{"event":"level","rms":7}"#),
            Some(VoiceEvent::Level(1.0))
        );
        assert_eq!(
            parse_voice_event(r#"{"event":"level","rms":-2}"#),
            Some(VoiceEvent::Level(0.0))
        );
        assert_eq!(
            parse_voice_event(r#"{"event":"partial","text":"hal"}"#),
            Some(VoiceEvent::Partial("hal".into()))
        );
        assert_eq!(
            parse_voice_event(
                r#"{"event":"final","text":"Hallo","typed":false,"engine":"whisper"}"#
            ),
            Some(VoiceEvent::Final {
                text: "Hallo".into(),
                typed: false,
                engine: "whisper".into(),
            })
        );
        assert_eq!(
            parse_voice_event(r#"{"event":"error","code":"start","message":"Off"}"#),
            Some(VoiceEvent::Error {
                code: "start".into(),
                message: "Off".into(),
            })
        );
        assert_eq!(
            parse_voice_event(r#"{"event":"closed","reason":"no_speech"}"#),
            Some(VoiceEvent::Closed("no_speech".into()))
        );
        assert_eq!(
            parse_voice_event(r#"{"event":"closed","reason":""}"#),
            Some(VoiceEvent::Closed("exited".into()))
        );

        for junk in [
            "",
            "x",
            "[]",
            r#"{"event":"what"}"#,
            r#"{"event":"state","state":""}"#,
            r#"{"event":"level","rms":"a"}"#,
        ] {
            assert_eq!(parse_voice_event(junk), None, "junk={junk}");
        }

        let overlong = format!(r#"{{"event":"partial","text":"{}"}}"#, "a".repeat(MAX_LINE_BYTES));
        assert!(overlong.len() > MAX_LINE_BYTES);
        assert_eq!(parse_voice_event(&overlong), None);
    }

    #[test]
    fn bounded_line_splitter_strips_cr_drops_overlong_and_keeps_split_utf8() {
        let mut payload = Vec::new();
        payload.extend_from_slice(b"a\r\n");
        payload.extend_from_slice(&[b'x'; 50]);
        payload.extend_from_slice(b"\n");
        payload.extend_from_slice("ü\nend".as_bytes());

        let mut splitter = BoundedLineSplitter::new(20);
        let mut lines = Vec::new();
        // Split right inside the 2-byte UTF-8 sequence for `ü` (0xC3 0xBC).
        let split_u = payload.len() - 5;
        splitter.push_bytes(&payload[..4], &mut lines);
        splitter.push_bytes(&payload[4..split_u], &mut lines);
        splitter.push_bytes(&payload[split_u..], &mut lines);
        splitter.finish(&mut lines);
        assert_eq!(lines, vec!["a", "ü", "end"]);
    }

    #[test]
    fn executable_in_prefers_local_bin_and_requires_executable_file() {
        let dir = temp_dir("exec");
        let home = dir.join("home");
        let path_bin = dir.join("bin");
        let local_bin = home.join(".local/bin");
        std::fs::create_dir_all(&path_bin).unwrap();
        std::fs::create_dir_all(&local_bin).unwrap();

        // Non-executable file on PATH is ignored.
        let on_path = path_bin.join("maprisma-voice");
        std::fs::write(&on_path, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&on_path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(executable_in(Some(&home), &path_bin.to_string_lossy()), None);

        // Directory named maprisma-voice in ~/.local/bin is ignored.
        let local_exe = local_bin.join("maprisma-voice");
        std::fs::create_dir_all(&local_exe).unwrap();
        std::fs::set_permissions(&on_path, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            executable_in(Some(&home), &path_bin.to_string_lossy()),
            Some(on_path.clone())
        );

        // Executable regular file in ~/.local/bin takes precedence over PATH.
        std::fs::remove_dir(&local_exe).unwrap();
        std::fs::write(&local_exe, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&local_exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            executable_in(Some(&home), &path_bin.to_string_lossy()),
            Some(local_exe)
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn available_exe_parses_status_and_enforces_timeout_and_size_cap() {
        let dir = temp_dir("avail");
        let exe = write_fake_voice(&dir);

        let status = available_exe(&exe).await;
        assert!(status.usable());
        assert_eq!(status.engine, "whisper");
        assert_eq!(status.noise_filter, "standard");
        assert_eq!(status.vad_sensitivity, "normal");
        assert!(status.hallucination_filter);
        assert_eq!(status.media_during_dictation, "duck");

        // Non-zero exit -> missing.
        std::fs::write(dir.join("fail-status"), "1").unwrap();
        assert_eq!(available_exe(&exe).await, VoiceStatus::missing());
        std::fs::remove_file(dir.join("fail-status")).unwrap();

        // Output > 64 KiB -> missing.
        std::fs::write(dir.join("flood-status"), "1").unwrap();
        assert_eq!(available_exe(&exe).await, VoiceStatus::missing());
        std::fs::remove_file(dir.join("flood-status")).unwrap();

        // Hanging status -> killed & reaped promptly.
        std::fs::write(dir.join("hang-status"), "1").unwrap();
        let status = available_exe_with_timeout(&exe, Duration::from_millis(250)).await;
        assert_eq!(status, VoiceStatus::missing());
        if let Ok(pid_str) = std::fs::read_to_string(dir.join("status.pid"))
            && let Ok(pid) = pid_str.trim().parse::<u32>()
        {
            assert!(!pid_running(pid), "hung status child {pid} was not reaped");
        }

        // Missing executable -> missing.
        assert_eq!(
            available_exe(&dir.join("does-not-exist")).await,
            VoiceStatus::missing()
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn session_finish_streams_events_and_passes_expected_args() {
        let dir = temp_dir("finish");
        let exe = write_fake_voice(&dir);

        let mut session = VoiceSession::start_exe(&exe, "com.maprisma.Test", Some("de"), true).unwrap();
        let mut seen = Vec::new();
        while let Some(ev) = session.recv().await {
            let is_partial = matches!(ev, VoiceEvent::Partial(_));
            seen.push(ev);
            if is_partial {
                session.finish();
            }
        }

        assert!(seen.contains(&VoiceEvent::Started("s1".into())));
        assert!(seen.contains(&VoiceEvent::State("listening".into())));
        assert!(seen.contains(&VoiceEvent::Level(0.4)));
        assert!(seen.contains(&VoiceEvent::Partial("hello".into())));
        assert!(seen.contains(&VoiceEvent::Final {
            text: "hello world".into(),
            typed: false,
            engine: "whisper".into(),
        }));
        assert_eq!(seen.last(), Some(&VoiceEvent::Closed("finished".into())));

        let args = std::fs::read_to_string(dir.join("args.log")).unwrap();
        assert_eq!(
            args.trim(),
            "dictate --events --release --app-id com.maprisma.Test --language de"
        );
        let stdin_log = std::fs::read_to_string(dir.join("stdin.log")).unwrap();
        assert_eq!(stdin_log.trim(), "finish");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn session_cancel_and_controls_terminate_cleanly() {
        let dir = temp_dir("cancel");
        let exe = write_fake_voice(&dir);

        let mut session = VoiceSession::start_exe(&exe, "com.maprisma.Test", None, false).unwrap();
        let controls = session.controls();
        let mut seen = Vec::new();
        while let Some(ev) = session.recv().await {
            let listening = matches!(&ev, VoiceEvent::State(s) if s == "listening");
            seen.push(ev);
            if listening {
                controls.cancel();
            }
        }
        assert_eq!(seen.last(), Some(&VoiceEvent::Closed("cancelled".into())));
        let args = std::fs::read_to_string(dir.join("args.log")).unwrap();
        assert_eq!(args.trim(), "dictate --events --app-id com.maprisma.Test");

        // Deaf child ignores cancel -> escalated, killed, still emits Closed("cancelled").
        std::fs::write(dir.join("deaf"), "1").unwrap();
        let mut deaf = VoiceSession::start_exe_with_cancel_timeout(
            &exe,
            "com.maprisma.Test",
            None,
            true,
            Duration::from_millis(200),
        )
        .unwrap();
        let mut deaf_seen = Vec::new();
        while let Some(ev) = deaf.recv().await {
            let partial = matches!(ev, VoiceEvent::Partial(_));
            deaf_seen.push(ev);
            if partial {
                deaf.cancel();
            }
        }
        assert_eq!(deaf_seen.last(), Some(&VoiceEvent::Closed("cancelled".into())));
        let pid: u32 = std::fs::read_to_string(dir.join("dictate.pid"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert!(!pid_running(pid), "deaf child {pid} was not killed/reaped");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn session_drop_kills_running_child_and_crash_emits_error() {
        let dir = temp_dir("drop-crash");
        let exe = write_fake_voice(&dir);

        // Deaf child killed immediately on Drop so mic is never left open.
        std::fs::write(dir.join("deaf"), "1").unwrap();
        {
            let mut session = VoiceSession::start_exe(&exe, "com.maprisma.Test", None, true).unwrap();
            while let Some(ev) = session.recv().await {
                if matches!(ev, VoiceEvent::Partial(_)) {
                    break;
                }
            }
            // Wait briefly for the script to write dictate.pid before exec sleep.
            for _ in 0..20 {
                if dir.join("dictate.pid").exists() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        }
        // Yield briefly so Tokio's orphan reaper finishes reaping.
        tokio::time::sleep(Duration::from_millis(100)).await;
        let pid: u32 = std::fs::read_to_string(dir.join("dictate.pid"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert!(!pid_running(pid), "dropped session child {pid} still alive");
        std::fs::remove_file(dir.join("deaf")).unwrap();

        // Abnormal crash without `closed` event synthesizes Error + Closed("exited").
        std::fs::write(dir.join("crash"), "1").unwrap();
        let mut crash = VoiceSession::start_exe(&exe, "com.maprisma.Test", None, true).unwrap();
        let mut events = Vec::new();
        while let Some(ev) = crash.recv().await {
            events.push(ev);
        }
        assert!(events.contains(&VoiceEvent::Error {
            code: "exited".into(),
            message: "boom detail".into(),
        }));
        assert_eq!(events.last(), Some(&VoiceEvent::Closed("exited".into())));

        // Empty or option-like app_id / language are rejected before spawning.
        for bad in ["   ", "--evil", "bad\nid"] {
            let err = VoiceSession::start_exe(&exe, bad, None, true)
                .err()
                .expect("invalid app_id must fail");
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        }
        let err = VoiceSession::start_exe(&exe, "com.maprisma.Test", Some("--evil"), true)
            .err()
            .expect("option-like language must fail");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
