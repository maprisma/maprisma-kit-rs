//! Shared self-update, desktop compatibility ("Update needed"), and atomic AppImage replacement
//! for Maprisma Rust apps (no `libcosmic`, no third-party HTTP/TLS crate).
//!
//! Uses the system `curl` binary via [`crate::cmd`] with strict HTTPS-only host allowlists,
//! response-size bounds, ETag caching, shared cross-app fetch locking (`flock`), and constant-time
//! SHA-256 verification via `sha2` from the open staged file descriptor.
//!
//! Config & cache files follow the exact cross-kit JSON contract shared with `maprisma_core_kit`
//! (Dart):
//! - `~/.config/maprisma/updates.json` (mode `0600`, atomic tmp+rename)
//! - `~/.cache/maprisma/updates/<app_id>.json` (mode `0600`)
//! - `~/.cache/maprisma/updates/_releases.json` & `_compat.json` (1 h shared fetch cache)

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::ffi::{CString, OsStr, OsString};
use std::fmt;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::cmd;
use crate::desktop::{self, Desktop};

/// Public Maprisma server-cached releases endpoint.
pub const RELEASES_API_URL: &str = "https://maprisma.com/api/releases.php";
/// Public Maprisma desktop compatibility advisory feed.
pub const COMPAT_FEED_URL: &str = "https://maprisma.com/api/compat.json";
/// Non-identifying User-Agent sent by both Dart and Rust updaters.
pub const USER_AGENT: &str = "Maprisma-Updater/1";

const SCHEMA_VERSION: u64 = 1;
const MAX_LOCAL_JSON_BYTES: usize = 256 * 1024;
const MAX_SHARED_FEED_BYTES: usize = 1024 * 1024;
const MAX_API_JSON_BYTES: u64 = 1024 * 1024;
const MAX_SHA256_BYTES: u64 = 4096;
const MAX_ASSET_BYTES: u64 = 512 * 1024 * 1024;
const SHARED_CACHE_TTL_SECS: i64 = 3600;
const DAY_SECS: i64 = 86_400;
const WEEK_SECS: i64 = 7 * 86_400;
const JITTER_RANGE_SECS: i64 = 20 * 60;
const POST_UPDATE_COOLDOWN_SECS: u64 = 60;
const STALE_UPDATE_FILE_SECS: u64 = 86_400;
const LOCK_TIMEOUT: Duration = Duration::from_secs(10);
const PROBE_TIMEOUT: Duration = Duration::from_secs(2);
const PROBE_MAX_BYTES: usize = 256 * 1024;
const API_TIMEOUT: Duration = Duration::from_secs(30);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(10 * 60);

const BASE_ALLOWED_HOSTS: &[&str] = &["maprisma.com", "api.github.com", "github.com"];
const REDIRECT_ALLOWED_HOSTS: &[&str] = &[
    "maprisma.com",
    "api.github.com",
    "github.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
];

/// Desktop and Arch/CachyOS runtime packages tracked for compatibility advisories
/// (exact parity with `maprisma_core_kit` / `compat.dart`).
pub const COMPAT_TRACKED_PACKAGES: &[&str] = &[
    "hyprland",
    "quickshell",
    "quickshell-git",
    "plasma-desktop",
    "kwin",
    "kglobalaccel",
    "cosmic-session",
    "cosmic-comp",
    "cosmic-panel",
    "cosmic-applets",
    "gtk3",
    "qt6-base",
    "wayland",
    "pipewire",
    "python",
    "icu",
    "openssl",
];

static PROCESS_START: OnceLock<(Instant, i64)> = OnceLock::new();
static STARTUP_LOOP_GUARD_ONCE: OnceLock<bool> = OnceLock::new();
static TMP_COUNTER: AtomicU64 = AtomicU64::new(1);

fn process_start() -> (Instant, i64) {
    *PROCESS_START.get_or_init(|| {
        // Capture the boot time as seen near start, so a clock step before the first compat
        // check cannot hide a later package upgrade from the `ldd` gate.
        let _ = start_ticks_and_btime();
        (Instant::now(), now_unix())
    })
}

// ------------------------------------------------------------------ Public types

/// Compiled-in identity for a Maprisma app participating in self-update and compat checks.
///
/// Never read from untrusted user config.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UpdateApp {
    /// Stable app identifier (e.g. `"io.github.ubruckhaus.CosmicMaprismaClipboard"` or `"com.maprisma.Clipboard"`).
    pub id: &'static str,
    /// Public GitHub repository slug (`"maprisma/<name>"`), or `None` for local-only/private apps.
    pub repo: Option<&'static str>,
    /// Release asset filename prefix (`<asset_prefix>-<ver>-x86_64.AppImage`).
    pub asset_prefix: &'static str,
    /// Current compiled-in version (`env!("CARGO_PKG_VERSION")`).
    pub version: &'static str,
    /// Panel applets and tray daemons stage the update and exit so the panel/session restarts them.
    pub is_tray: bool,
    /// Short catalog ID used in `compat.json` advisories (e.g. `"clipboard"`), if different from `id`.
    pub catalog_id: Option<&'static str>,
}

impl UpdateApp {
    /// Creates an [`UpdateApp`] from static literals (usable in `const` / `static` items).
    pub const fn new(
        id: &'static str,
        repo: Option<&'static str>,
        asset_prefix: &'static str,
        version: &'static str,
    ) -> Self {
        Self {
            id,
            repo,
            asset_prefix,
            version,
            is_tray: false,
            catalog_id: None,
        }
    }

    /// Marks whether this process is a tray/panel applet that should not spawn a detached relaunch.
    pub const fn with_tray(mut self, is_tray: bool) -> Self {
        self.is_tray = is_tray;
        self
    }

    /// Sets the short catalog identifier used by `compat.json` advisories (e.g. `"clipboard"`).
    pub const fn with_catalog_id(mut self, catalog_id: &'static str) -> Self {
        self.catalog_id = Some(catalog_id);
        self
    }

    /// Validates `repo` against `^maprisma/[a-z0-9._-]+$` (rejecting `..` or leading `.`).
    pub fn validated_repo(&self) -> Option<&'static str> {
        let repo = self.repo?;
        is_valid_repo(repo).then_some(repo)
    }

    /// Returns candidate IDs to match against `compat.json` `affected_apps[*].id`.
    pub fn compat_ids(&self) -> Vec<String> {
        let mut out = Vec::new();
        if let Some(cat) = self.catalog_id
            && !cat.is_empty()
        {
            out.push(cat.to_ascii_lowercase());
        }
        if !self.id.is_empty() {
            let lower = self.id.to_ascii_lowercase();
            if !out.contains(&lower) {
                out.push(lower);
            }
            if let Some(short) = canonical_short_id(self.id)
                && !out.contains(&short)
            {
                out.push(short);
            }
        }
        if !self.asset_prefix.is_empty() {
            let p = self
                .asset_prefix
                .trim_start_matches("maprisma-")
                .to_ascii_lowercase();
            if !p.is_empty() && !out.contains(&p) {
                out.push(p);
            }
        }
        out
    }
}

/// Validates a repository slug against `^maprisma/[a-z0-9._-]+$` (and rejects `..` / leading `.`).
pub fn is_valid_repo(repo: &str) -> bool {
    let Some(name) = repo.strip_prefix("maprisma/") else {
        return false;
    };
    !name.is_empty()
        && name.len() <= 100
        && !name.starts_with('.')
        && !name.contains("..")
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-'))
}

fn canonical_short_id(id: &str) -> Option<String> {
    let tail = id.rsplit('.').next()?.trim();
    let tail = tail
        .strip_prefix("CosmicMaprisma")
        .or_else(|| tail.strip_prefix("Maprisma"))
        .unwrap_or(tail);
    let mut slug = String::new();
    for (i, c) in tail.chars().enumerate() {
        if c.is_ascii_uppercase() {
            if i > 0 && !slug.ends_with('-') {
                slug.push('-');
            }
            slug.push(c.to_ascii_lowercase());
        } else if c.is_ascii_alphanumeric() || c == '-' {
            slug.push(c.to_ascii_lowercase());
        }
    }
    (!slug.is_empty()).then_some(slug)
}

/// Automatic update check cadence stored in `~/.config/maprisma/updates.json`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Schedule {
    Off,
    Startup,
    #[default]
    Daily,
    Weekly,
}

impl Schedule {
    pub const ALL: [Schedule; 4] = [
        Schedule::Off,
        Schedule::Startup,
        Schedule::Daily,
        Schedule::Weekly,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Schedule::Off => "off",
            Schedule::Startup => "startup",
            Schedule::Daily => "daily",
            Schedule::Weekly => "weekly",
        }
    }

    pub fn from_str_lossy(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "off" => Schedule::Off,
            "startup" => Schedule::Startup,
            "daily" => Schedule::Daily,
            "weekly" => Schedule::Weekly,
            _ => Schedule::Daily,
        }
    }
}

/// Detected installation mechanism governing how (and whether) an app may self-update.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum InstallMode {
    AppImage,
    UserTarball,
    System,
    Dev,
    #[default]
    Unknown,
}

impl InstallMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            InstallMode::AppImage => "appimage",
            InstallMode::UserTarball => "user_tarball",
            InstallMode::System => "system",
            InstallMode::Dev => "dev",
            InstallMode::Unknown => "unknown",
        }
    }
}

/// Overall desktop compatibility state for this app.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CompatState {
    Ok,
    Note,
    UpdateNeeded,
    #[default]
    Unknown,
}

impl CompatState {
    pub const fn as_str(self) -> &'static str {
        match self {
            CompatState::Ok => "ok",
            CompatState::Note => "note",
            CompatState::UpdateNeeded => "update_needed",
            CompatState::Unknown => "unknown",
        }
    }

    pub fn from_str_lossy(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "ok" => CompatState::Ok,
            "note" => CompatState::Note,
            "update_needed" => CompatState::UpdateNeeded,
            _ => CompatState::Unknown,
        }
    }
}

/// Recommended user action derived from install mode, release state, compat state, and loop guard.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Action {
    #[default]
    None,
    UpdateNow,
    ViaSettings,
    OpenReleasePage,
    PacmanHint,
}

/// Effective per-app update preferences (merged `default` + `apps.<id>` override).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Prefs {
    pub schedule: Schedule,
    pub compat: bool,
}

impl Default for Prefs {
    fn default() -> Self {
        Self {
            schedule: Schedule::Daily,
            compat: true,
        }
    }
}

/// Single release artifact from `releases.php` or the GitHub Releases API.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseAsset {
    pub name: String,
    pub size: u64,
    pub url: String,
    pub sha256: Option<String>,
}

/// Latest release information for an app.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Release {
    pub version: String,
    pub release_url: String,
    pub assets: Vec<ReleaseAsset>,
}

/// Single matched compatibility advisory or local probe finding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompatHit {
    pub key: String,
    pub id: String,
    pub source: String,
    pub status: String,
    pub severity: String,
    pub fixed_in: Option<String>,
    pub title: String,
    pub hint: String,
}

/// Aggregated compatibility check result.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Compat {
    pub state: CompatState,
    pub hits: Vec<CompatHit>,
    pub fixed_in: Option<String>,
    pub missing_libs: Vec<String>,
}

/// Snapshot of an app's update and compatibility status.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Status {
    pub current: String,
    pub latest: Option<Release>,
    pub skipped: Option<String>,
    pub compat: Compat,
    pub mode: InstallMode,
    pub checked_at: Option<String>,
    pub action: Action,
    pub error: Option<String>,
}

impl Status {
    /// Returns `true` when `latest` matches the version skipped by the user.
    pub fn is_latest_skipped(&self) -> bool {
        match (self.latest.as_ref(), self.skipped.as_deref()) {
            (Some(rel), Some(skip)) => compare_versions(&rel.version, skip) == Ordering::Equal,
            _ => false,
        }
    }

    /// Returns `true` when `latest` is a strictly newer non-prerelease version than `current`
    /// and has not been skipped by the user.
    pub fn has_update(&self) -> bool {
        self.latest
            .as_ref()
            .is_some_and(|r| is_newer_release(&self.current, &r.version))
            && !self.is_latest_skipped()
    }

    /// Returns `true` when the header badge should be shown (update available, update needed, or note).
    pub fn needs_attention(&self) -> bool {
        self.has_update()
            || matches!(
                self.compat.state,
                CompatState::UpdateNeeded | CompatState::Note
            )
    }
}

/// Live progress states emitted during [`update`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Progress {
    Checking,
    Downloading { got: u64, total: Option<u64> },
    Verifying,
    Installing,
    Restarting,
    Failed(String),
}

/// Handoff returned by [`update`] once the replacement binary is safely swapped into place.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Restart {
    pub app_id: String,
    pub exe: PathBuf,
    pub old_version: String,
    pub new_version: String,
    pub is_tray: bool,
}

/// Structured update error carrying a stable machine code (for `last_attempt.result`) and message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error {
    pub code: &'static str,
    pub message: String,
}

impl Error {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Error {}

/// Filesystem root paths used by the updater (injectable in unit tests).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdatePaths {
    /// Directory containing `updates.json` (default: `~/.config/maprisma`).
    pub config_dir: PathBuf,
    /// Directory containing `<id>.json`, `_releases.json`, `_compat.json`, and lock files
    /// (default: `~/.cache/maprisma/updates`).
    pub cache_dir: PathBuf,
}

impl UpdatePaths {
    /// Standard XDG paths for the current user.
    pub fn default_user() -> Self {
        let home = PathBuf::from(std::env::var_os("HOME").unwrap_or_default());
        let config_base = std::env::var_os("XDG_CONFIG_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".config"));
        let cache_base = std::env::var_os("XDG_CACHE_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".cache"));
        Self {
            config_dir: config_base.join("maprisma"),
            cache_dir: cache_base.join("maprisma").join("updates"),
        }
    }

    pub fn config_file(&self) -> PathBuf {
        self.config_dir.join("updates.json")
    }

    pub fn app_cache_file(&self, app_id: &str) -> io::Result<PathBuf> {
        let safe = safe_cache_stem(app_id)?;
        Ok(self.cache_dir.join(format!("{safe}.json")))
    }

    pub fn app_lock_file(&self, app_id: &str) -> io::Result<PathBuf> {
        let safe = safe_cache_stem(app_id)?;
        Ok(self.cache_dir.join(format!("{safe}.lock")))
    }

    pub fn releases_cache_file(&self) -> PathBuf {
        self.cache_dir.join("_releases.json")
    }

    pub fn compat_cache_file(&self) -> PathBuf {
        self.cache_dir.join("_compat.json")
    }

    pub fn fetch_lock_file(&self) -> PathBuf {
        self.cache_dir.join("_fetch.lock")
    }
}

fn safe_cache_stem(id: &str) -> io::Result<&str> {
    if id.is_empty()
        || id.len() > 128
        || id.starts_with('.')
        || id.starts_with('_')
        || id.contains("..")
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid app identifier for cache filename",
        ));
    }
    Ok(id)
}

// ------------------------------------------------------------------ Time helpers (zero-dep UTC)

/// Current UTC timestamp as Unix seconds.
pub fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Formats Unix seconds as ISO-8601 UTC (`YYYY-MM-DDTHH:MM:SSZ`).
pub fn format_utc(unix_secs: i64) -> String {
    let days = unix_secs.div_euclid(86_400);
    let sod = unix_secs.rem_euclid(86_400);
    let hour = sod / 3600;
    let min = (sod % 3600) / 60;
    let sec = sod % 60;
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{min:02}:{sec:02}Z")
}

/// Formats Unix seconds in local time as `YYYY-MM-DD HH:MM` (matching Dart `_formatCheckedAt`).
pub fn format_local_hm(unix_secs: i64) -> String {
    let t = unix_secs as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    let ptr = unsafe { libc::localtime_r(&t, &mut tm) };
    if !ptr.is_null() {
        return format!(
            "{:04}-{:02}-{:02} {:02}:{:02}",
            tm.tm_year + 1900,
            tm.tm_mon + 1,
            tm.tm_mday,
            tm.tm_hour,
            tm.tm_min,
        );
    }
    let utc = format_utc(unix_secs);
    utc.get(..16).map(|s| s.replace('T', " ")).unwrap_or(utc)
}

/// Parses ISO-8601 UTC timestamps (`YYYY-MM-DDTHH:MM:SS(.frac)?(Z|+00:00)`), matching both Rust
/// and Dart (`DateTime.toUtc().toIso8601String()`).
pub fn parse_utc(raw: &str) -> Option<i64> {
    let s = raw.trim();
    let s = s
        .strip_suffix('Z')
        .or_else(|| s.strip_suffix('z'))
        .or_else(|| s.strip_suffix("+00:00"))
        .or_else(|| s.strip_suffix("+0000"))?;
    let (date, time_part) = s.split_once('T').or_else(|| s.split_once(' '))?;
    let time_no_frac = time_part.split('.').next()?;
    let mut dp = date.split('-');
    let year: i64 = dp.next()?.parse().ok()?;
    let month: u32 = dp.next()?.parse().ok()?;
    let day: u32 = dp.next()?.parse().ok()?;
    if dp.next().is_some() || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let mut tp = time_no_frac.split(':');
    let hour: i64 = tp.next()?.parse().ok()?;
    let min: i64 = tp.next()?.parse().ok()?;
    let sec: i64 = tp.next()?.parse().ok()?;
    if tp.next().is_some() || !(0..=23).contains(&hour) || !(0..=59).contains(&min) || !(0..=60).contains(&sec)
    {
        return None;
    }
    let days = days_from_civil(year, month, day);
    // Round-trip check rejects invalid dates like Feb 30.
    let (cy, cm, cd) = civil_from_days(days);
    if cy != year || cm != month || cd != day {
        return None;
    }
    Some(days * 86_400 + hour * 3600 + min * 60 + sec.min(59))
}

// Howard Hinnant's civil calendar algorithms (public domain).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y, m as u32, d as u32)
}

fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let m = m as u64;
    let d = d as u64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe as i64 - 719_468
}

// ------------------------------------------------------------------ Text & Version helpers

/// Strips ASCII control characters (`0x00..=0x1F`, `0x7F`), collapses whitespace runs to a single
/// space, trims, and caps at `max_length` characters (appending `…` when truncated).
///
/// Exact parity with `sanitizeCompatText` in `maprisma_core_kit`.
pub fn sanitize_text(raw: &str, max_length: usize) -> String {
    if max_length == 0 {
        return String::new();
    }
    let mut cleaned = String::with_capacity(raw.len().min(max_length * 4));
    let mut prev_ws = true;
    for c in raw.chars() {
        let mapped = if (c as u32) <= 0x1f || (c as u32) == 0x7f {
            ' '
        } else {
            c
        };
        if mapped.is_whitespace() {
            if !prev_ws {
                cleaned.push(' ');
                prev_ws = true;
            }
        } else {
            cleaned.push(mapped);
            prev_ws = false;
        }
    }
    let trimmed = cleaned.trim_end();
    if trimmed.chars().count() <= max_length {
        return trimmed.to_string();
    }
    let mut out: String = trimmed.chars().take(max_length.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// Strips leading `v`/`V`, Arch epoch (`1:1.12.0-1.1` -> `1.12.0`), and numeric pkgrel (`-1` / `-1.1`).
///
/// Exact parity with `normalizeCompatVersion` in `maprisma_core_kit`.
pub fn normalize_compat_version(raw: &str) -> String {
    let mut v = raw.trim();
    if let Some(rest) = v.strip_prefix('v').or_else(|| v.strip_prefix('V')) {
        v = rest;
    }
    if let Some(colon) = v.find(':')
        && colon > 0
        && v[..colon].bytes().all(|b| b.is_ascii_digit())
    {
        v = &v[colon + 1..];
    }
    if let Some(dash) = v.rfind('-')
        && dash > 0
    {
        let tail = &v[dash + 1..];
        if is_numeric_pkgrel(tail) {
            v = &v[..dash];
        }
    }
    v.to_string()
}

fn is_numeric_pkgrel(tail: &str) -> bool {
    if tail.is_empty() {
        return false;
    }
    if let Some((a, b)) = tail.split_once('.') {
        !a.is_empty()
            && !b.is_empty()
            && a.bytes().all(|c| c.is_ascii_digit())
            && b.bytes().all(|c| c.is_ascii_digit())
    } else {
        tail.bytes().all(|c| c.is_ascii_digit())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum VerTok {
    Num(u128),
    Alpha(String),
}

fn tokenize_version(raw: &str) -> Vec<VerTok> {
    let norm = normalize_compat_version(raw);
    let bytes = norm.as_bytes();
    let mut toks = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_digit() {
            let start = i;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
            let s = &norm[start..i];
            if let Ok(n) = s.parse::<u128>() {
                toks.push(VerTok::Num(n));
            } else {
                toks.push(VerTok::Alpha(s.to_ascii_lowercase()));
            }
        } else if bytes[i].is_ascii_alphabetic() {
            let start = i;
            while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
                i += 1;
            }
            toks.push(VerTok::Alpha(norm[start..i].to_ascii_lowercase()));
        } else {
            i += 1;
        }
    }
    toks
}

/// Pacman/semver segment comparison with 100% parity to `compareCompatVersions` in Dart.
pub fn compare_versions(a: &str, b: &str) -> Ordering {
    let ta = tokenize_version(a);
    let tb = tokenize_version(b);
    let len = ta.len().max(tb.len());
    for i in 0..len {
        let va = ta.get(i);
        let vb = tb.get(i);
        let ord = match (va, vb) {
            (Some(VerTok::Num(na)), Some(VerTok::Num(nb))) => na.cmp(nb),
            (Some(VerTok::Num(na)), None) => na.cmp(&0),
            (None, Some(VerTok::Num(nb))) => 0u128.cmp(nb),
            (Some(VerTok::Alpha(sa)), Some(VerTok::Alpha(sb))) => sa.cmp(sb),
            (Some(VerTok::Num(_)), Some(VerTok::Alpha(_)))
            | (None, Some(VerTok::Alpha(_))) => Ordering::Greater,
            (Some(VerTok::Alpha(_)), Some(VerTok::Num(_)))
            | (Some(VerTok::Alpha(_)), None) => Ordering::Less,
            (None, None) => Ordering::Equal,
        };
        if ord != Ordering::Equal {
            return ord;
        }
    }
    Ordering::Equal
}

/// Parses strict semver `v?MAJOR.MINOR.PATCH(-pre)?(+build)?`.
pub fn parse_strict_semver(raw: &str) -> Option<(u64, u64, u64, Option<&str>)> {
    let s = raw.trim();
    let s = s.strip_prefix('v').unwrap_or(s);
    let without_build = s.split_once('+').map(|(a, _)| a).unwrap_or(s);
    let (core, pre) = match without_build.split_once('-') {
        Some((c, p)) if !p.is_empty() => (c, Some(p)),
        Some(_) => return None,
        None => (without_build, None),
    };
    if let Some(p) = pre
        && !p
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'))
    {
        return None;
    }
    let mut parts = core.split('.');
    let maj_s = parts.next()?;
    let min_s = parts.next()?;
    let pat_s = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    if [maj_s, min_s, pat_s]
        .iter()
        .any(|p| p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()))
    {
        return None;
    }
    Some((
        maj_s.parse().ok()?,
        min_s.parse().ok()?,
        pat_s.parse().ok()?,
        pre,
    ))
}

/// Strips a leading `v` from a strict semver string, returning `"MAJOR.MINOR.PATCH"`.
pub fn canonical_release_version(raw: &str) -> Option<String> {
    let (maj, min, pat, pre) = parse_strict_semver(raw)?;
    if pre.is_some() {
        return None;
    }
    Some(format!("{maj}.{min}.{pat}"))
}

/// Returns `true` iff `candidate` is a valid non-prerelease strict semver strictly newer than `current`.
///
/// Pre-releases are never offered; downgrades are never offered.
pub fn is_newer_release(current: &str, candidate: &str) -> bool {
    let Some((cmaj, cmin, cpat, cpre)) = parse_strict_semver(current) else {
        return false;
    };
    let Some((nmaj, nmin, npat, npre)) = parse_strict_semver(candidate) else {
        return false;
    };
    if npre.is_some() {
        return false;
    }
    match (nmaj, nmin, npat).cmp(&(cmaj, cmin, cpat)) {
        Ordering::Greater => true,
        Ordering::Equal => cpre.is_some(),
        Ordering::Less => false,
    }
}

// ------------------------------------------------------------------ Compat evaluator

/// Parses `pacman -Q` output (`<name> <ver>`).
pub fn parse_pacman_query(output: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for line in output.lines() {
        let s = line.trim();
        if let Some((pkg, ver)) = s.split_once(' ') {
            let ver = ver.trim();
            if !pkg.is_empty() && !ver.is_empty() {
                out.insert(pkg.to_string(), ver.to_string());
            }
        }
    }
    out
}

/// Parses `ldd` output for missing shared libraries (`foo.so => not found`).
pub fn parse_ldd_missing(output: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in output.lines() {
        if let Some((left, _)) = line.split_once("=> not found") {
            let lib = sanitize_text(left, 80);
            if !lib.is_empty() && !out.contains(&lib) {
                out.push(lib);
            }
        }
    }
    out
}

fn opt_str(v: Option<&Value>) -> Option<&str> {
    v.and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// Evaluates `compat.json` advisories defensively against `desktop`, `installed_packages`,
/// and `installed_apps` (map of canonical/raw app ID -> installed version string).
///
/// Skips `resolved` and `draft` advisories, skips entries whose `fixed_in <= installed_version`,
/// and skips malformed entries individually without failing the evaluation.
pub fn evaluate_advisories(
    manifest: &Value,
    desktop: &str,
    installed_packages: &BTreeMap<String, String>,
    installed_apps: &BTreeMap<String, String>,
    language: &str,
) -> Vec<CompatHit> {
    let Some(raw_advisories) = manifest.get("advisories").and_then(Value::as_array) else {
        return Vec::new();
    };
    let desktop_lower = desktop.trim().to_ascii_lowercase();
    let mut findings = Vec::new();

    for entry in raw_advisories {
        let Some(obj) = entry.as_object() else {
            continue;
        };
        let status = opt_str(obj.get("status")).unwrap_or("investigating");
        if status == "resolved" || status == "draft" {
            continue;
        }

        let Some(raw_desktops) = obj.get("desktops").and_then(Value::as_array) else {
            continue;
        };
        let desktops: Vec<String> = raw_desktops
            .iter()
            .filter_map(Value::as_str)
            .map(|d| d.to_ascii_lowercase())
            .collect();
        if !desktops.is_empty()
            && !desktops.iter().any(|d| d == &desktop_lower || d == "all")
        {
            continue;
        }

        let Some(trigger) = obj.get("trigger").and_then(Value::as_object) else {
            continue;
        };
        let Some(pkg_name) = opt_str(trigger.get("package")) else {
            continue;
        };
        let Some(pkg_ver) = installed_packages.get(pkg_name).filter(|v| !v.is_empty()) else {
            continue;
        };

        let min_raw = trigger.get("min_version");
        let max_raw = trigger.get("max_version");
        if min_raw.is_some_and(|v| !v.is_null() && !v.is_string()) {
            continue;
        }
        if max_raw.is_some_and(|v| !v.is_null() && !v.is_string()) {
            continue;
        }
        if let Some(min_ver) = opt_str(min_raw)
            && compare_versions(pkg_ver, min_ver) == Ordering::Less
        {
            continue;
        }
        if let Some(max_ver) = opt_str(max_raw)
            && compare_versions(pkg_ver, max_ver) == Ordering::Greater
        {
            continue;
        }

        let advisory_id = sanitize_text(obj.get("id").and_then(Value::as_str).unwrap_or(""), 80);
        if advisory_id.is_empty() {
            continue;
        }

        let raw_sev = opt_str(obj.get("severity"))
            .unwrap_or("warning")
            .to_ascii_lowercase();
        let severity = match raw_sev.as_str() {
            "info" | "warning" | "breaking" => raw_sev,
            _ => "warning".to_string(),
        };

        let title_map = obj.get("title").and_then(Value::as_object);
        let hint_map = obj.get("hint").and_then(Value::as_object);
        let raw_title = title_map
            .and_then(|m| m.get(language).or_else(|| m.get("en")))
            .and_then(Value::as_str)
            .unwrap_or(&advisory_id);
        let raw_hint = hint_map
            .and_then(|m| m.get(language).or_else(|| m.get("en")))
            .and_then(Value::as_str)
            .unwrap_or("");
        let title = sanitize_text(raw_title, 120);
        let base_hint = sanitize_text(raw_hint, 360);

        let Some(raw_apps) = obj.get("affected_apps").and_then(Value::as_array) else {
            continue;
        };
        for app_spec in raw_apps {
            let Some(app_obj) = app_spec.as_object() else {
                continue;
            };
            let Some(raw_id) = opt_str(app_obj.get("id")) else {
                continue;
            };
            let key_lower = raw_id.to_ascii_lowercase();
            let app_ver = installed_apps
                .get(raw_id)
                .or_else(|| installed_apps.get(&key_lower));
            let Some(app_ver) = app_ver else {
                continue;
            };

            let fixed_raw = app_obj.get("fixed_in");
            if fixed_raw.is_some_and(|v| !v.is_null() && !v.is_string()) {
                continue;
            }
            let fixed_in = opt_str(fixed_raw).map(|s| sanitize_text(s, 40));
            if let Some(ref fi) = fixed_in
                && !app_ver.is_empty()
                && compare_versions(app_ver, fi) != Ordering::Less
            {
                continue;
            }

            let base = if base_hint.is_empty() {
                title.as_str()
            } else {
                base_hint.as_str()
            };
            let hint = match &fixed_in {
                Some(fi) => format!("{base} (fixed in {fi})"),
                None => base.to_string(),
            };

            findings.push(CompatHit {
                key: format!("advisory:{advisory_id}:{key_lower}"),
                id: advisory_id.clone(),
                source: "advisory".to_string(),
                status: status.to_string(),
                severity: severity.clone(),
                fixed_in,
                title: title.clone(),
                hint,
            });
        }
    }

    findings
}

/// Whether any advisory in `manifest` could produce a hit for `installed_apps` on `desktop`
/// (whatever the installed packages): not resolved or draft, for this desktop, with a trigger
/// package, and listing one of the apps. When `false`, [`evaluate_advisories`] returns nothing
/// for any package set, so the `pacman -Q` probe can be skipped.
pub fn advisories_may_match(
    manifest: &Value,
    desktop: &str,
    installed_apps: &BTreeMap<String, String>,
) -> bool {
    let Some(raw_advisories) = manifest.get("advisories").and_then(Value::as_array) else {
        return false;
    };
    let desktop_lower = desktop.trim().to_ascii_lowercase();
    raw_advisories.iter().filter_map(Value::as_object).any(|obj| {
        let status = opt_str(obj.get("status")).unwrap_or("investigating");
        if status == "resolved" || status == "draft" {
            return false;
        }
        let Some(raw_desktops) = obj.get("desktops").and_then(Value::as_array) else {
            return false;
        };
        let mut desktops = raw_desktops.iter().filter_map(Value::as_str).peekable();
        if desktops.peek().is_some()
            && !desktops.any(|d| d.eq_ignore_ascii_case(&desktop_lower) || d.eq_ignore_ascii_case("all"))
        {
            return false;
        }
        if obj
            .get("trigger")
            .and_then(Value::as_object)
            .and_then(|t| opt_str(t.get("package")))
            .is_none()
        {
            return false;
        }
        obj.get("affected_apps")
            .and_then(Value::as_array)
            .is_some_and(|apps| {
                apps.iter()
                    .filter_map(|a| a.as_object().and_then(|o| opt_str(o.get("id"))))
                    .any(|id| {
                        installed_apps.contains_key(id)
                            || installed_apps.contains_key(&id.to_ascii_lowercase())
                    })
            })
    })
}

/// The pacman database of installed packages (its mtime changes on every install / removal).
const PACMAN_LOCAL_DB: &str = "/var/lib/pacman/local";

/// Whether a package may have been installed or removed since this process started (then a
/// library it loaded may be gone, which `ldd` finds); `true` when anything is unknown.
fn libs_may_have_changed() -> bool {
    let Ok(db) = std::fs::metadata(PACMAN_LOCAL_DB).and_then(|m| m.modified()) else {
        return true;
    };
    let (Some((start_ticks, first_btime)), Ok(proc_stat)) = (
        start_ticks_and_btime(),
        std::fs::read_to_string("/proc/stat"),
    ) else {
        return true;
    };
    let ticks = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    libs_may_have_changed_at(db, start_ticks, first_btime, &proc_stat, ticks)
}

/// Slack when comparing the package database's mtime with the start (clock granularity, small
/// clock adjustments); errs towards running `ldd`.
const START_SLACK: Duration = Duration::from_secs(60);

/// `db_mtime` (wall clock) against the process start, which is `start_ticks` after boot. The boot
/// time (`btime`) moves whenever the wall clock is stepped (NTP after boot, RTC drift), so the
/// start is placed with the earlier of `first_btime` (read at the first check) and the fresh one
/// in `proc_stat`: an upgrade is never hidden by a clock step in either direction (at worst `ldd`
/// runs once too often). `true` when unknown.
fn libs_may_have_changed_at(
    db_mtime: SystemTime,
    start_ticks: u64,
    first_btime: u64,
    proc_stat: &str,
    ticks: libc::c_long,
) -> bool {
    match (parse_btime(proc_stat), u64::try_from(ticks).ok().filter(|t| *t > 0)) {
        // The earlier of the two frames: a backward step lowers the fresh btime, a forward step
        // after an upgrade raises it (the mtime stays in the old frame); either way the start
        // must not look later than it was.
        (Some(btime), Some(ticks)) => match start_time(start_ticks, btime.min(first_btime), ticks) {
            Some(started) => package_db_changed_since(db_mtime, started),
            None => true,
        },
        _ => true,
    }
}

/// `db_mtime` is at or after `started` (with [`START_SLACK`]).
fn package_db_changed_since(db_mtime: SystemTime, started: SystemTime) -> bool {
    db_mtime + START_SLACK >= started
}

/// This process's start in clock ticks after boot (`/proc/self/stat` field 22) and the boot time
/// (`btime`) as first read; both are read once.
fn start_ticks_and_btime() -> Option<(u64, u64)> {
    static START: OnceLock<Option<(u64, u64)>> = OnceLock::new();
    *START.get_or_init(|| {
        let ticks = parse_start_ticks(&std::fs::read_to_string("/proc/self/stat").ok()?)?;
        let btime = parse_btime(&std::fs::read_to_string("/proc/stat").ok()?)?;
        Some((ticks, btime))
    })
}

fn parse_start_ticks(self_stat: &str) -> Option<u64> {
    // Fields after the `comm` (which may hold spaces and parentheses) start at field 3.
    let after = &self_stat[self_stat.rfind(')')? + 1..];
    after.split_whitespace().nth(19)?.parse().ok()
}

fn parse_btime(proc_stat: &str) -> Option<u64> {
    proc_stat
        .lines()
        .find_map(|l| l.strip_prefix("btime "))?
        .trim()
        .parse()
        .ok()
}

fn start_time(start_ticks: u64, btime: u64, ticks: u64) -> Option<SystemTime> {
    let since_boot = Duration::from_secs(start_ticks / ticks)
        + Duration::from_nanos((start_ticks % ticks) * 1_000_000_000 / ticks);
    UNIX_EPOCH.checked_add(Duration::from_secs(btime) + since_boot)
}

/// Computes the aggregate [`Compat`] state from advisory hits, `ldd` missing libs, and probe health.
pub fn summarize_compat(
    hits: Vec<CompatHit>,
    missing_libs: Vec<String>,
    probe_failed: bool,
    feed_available: bool,
) -> Compat {
    let mut best_fixed_in: Option<String> = None;
    let mut has_breaking_or_fix = false;
    let mut has_note = false;

    for h in &hits {
        if let Some(ref fi) = h.fixed_in {
            has_breaking_or_fix = true;
            let replace = match &best_fixed_in {
                None => true,
                Some(cur) => compare_versions(fi, cur) == Ordering::Greater,
            };
            if replace {
                best_fixed_in = Some(fi.clone());
            }
        }
        if h.severity == "breaking" {
            has_breaking_or_fix = true;
        } else {
            has_note = true;
        }
    }

    let state = if !missing_libs.is_empty() || has_breaking_or_fix {
        CompatState::UpdateNeeded
    } else if has_note {
        CompatState::Note
    } else if probe_failed && !feed_available {
        CompatState::Unknown
    } else if probe_failed {
        // Security invariant 17: ldd failure counts as Unknown, never false UpdateNeeded.
        CompatState::Unknown
    } else if !feed_available {
        CompatState::Unknown
    } else {
        CompatState::Ok
    };

    Compat {
        state,
        hits,
        fixed_in: best_fixed_in,
        missing_libs,
    }
}

fn collect_tracked_packages(manifest: Option<&Value>) -> Vec<String> {
    let mut pkgs: Vec<String> = COMPAT_TRACKED_PACKAGES
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    let is_safe_pkg = |p: &str| {
        !p.is_empty()
            && p.len() <= 64
            && !p.starts_with('-')
            && p.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'@' | b'.' | b'_' | b'+' | b'-'))
    };
    if let Some(m) = manifest {
        if let Some(baselines) = m.get("tested_baselines").and_then(Value::as_object) {
            for group in baselines.values().filter_map(Value::as_object) {
                for pkg in group.keys() {
                    if is_safe_pkg(pkg) && !pkgs.iter().any(|x| x == pkg) {
                        pkgs.push(pkg.clone());
                    }
                }
            }
        }
        if let Some(advs) = m.get("advisories").and_then(Value::as_array) {
            for adv in advs {
                if let Some(pkg) = adv
                    .get("trigger")
                    .and_then(|t| t.get("package"))
                    .and_then(Value::as_str)
                    && is_safe_pkg(pkg)
                    && !pkgs.iter().any(|x| x == pkg)
                {
                    pkgs.push(pkg.to_string());
                }
            }
        }
    }
    pkgs
}

fn probe_pacman_packages(manifest: Option<&Value>) -> BTreeMap<String, String> {
    if cfg!(test) {
        return BTreeMap::new();
    }
    let pkgs = collect_tracked_packages(manifest);
    let mut args = Vec::with_capacity(pkgs.len() + 1);
    args.push("-Q");
    for p in &pkgs {
        args.push(p.as_str());
    }
    let Some(out) = cmd::run_bounded_output("pacman", &args, PROBE_TIMEOUT, PROBE_MAX_BYTES, 64 * 1024) else {
        return BTreeMap::new();
    };
    parse_pacman_query(&String::from_utf8_lossy(&out.stdout))
}

/// Runs `ldd /proc/self/exe` (bounded 2 s, 256 KiB).
///
/// Returns `Ok(missing_libs)` on clean execution, or `Err(())` on failure (caller treats failure as
/// [`CompatState::Unknown`], never false [`CompatState::UpdateNeeded`]).
fn probe_self_ldd() -> Result<Vec<String>, ()> {
    if cfg!(test) {
        return Ok(Vec::new());
    }
    let out = cmd::run_bounded_output(
        "ldd",
        &["/proc/self/exe"],
        PROBE_TIMEOUT,
        PROBE_MAX_BYTES,
        16 * 1024,
    )
    .ok_or(())?;
    if !out.status.success() {
        return Err(());
    }
    Ok(parse_ldd_missing(&String::from_utf8_lossy(&out.stdout)))
}

fn desktop_name_str(d: Desktop) -> &'static str {
    match d {
        Desktop::Cosmic => "cosmic",
        Desktop::Kde => "kde",
        Desktop::Hyprland => "hyprland",
        Desktop::Gnome => "gnome",
        Desktop::Other => "other",
    }
}

fn current_language_code() -> String {
    let raw = std::env::var("LC_ALL")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| std::env::var("LC_MESSAGES").ok().filter(|s| !s.is_empty()))
        .or_else(|| std::env::var("LANG").ok().filter(|s| !s.is_empty()))
        .unwrap_or_else(|| "en".to_string());
    let code = raw
        .split(['_', '.', '@', ':'])
        .next()
        .unwrap_or("en")
        .to_ascii_lowercase();
    if code.len() == 2 && code.bytes().all(|b| b.is_ascii_lowercase()) {
        code
    } else {
        "en".to_string()
    }
}

// ------------------------------------------------------------------ URL allowlist & curl

/// Validates an HTTPS URL strictly against the fixed Maprisma host allowlist.
///
/// Rejects non-HTTPS schemes, userinfo (`@`), non-443 ports, control characters, whitespace,
/// IP literals, and any host outside the allowlist.
pub fn validate_url(url: &str, allow_redirect_hosts: bool) -> Result<String, Error> {
    let trimmed = url.trim();
    if trimmed.is_empty()
        || trimmed.len() > 2048
        || trimmed.bytes().any(|b| b <= 0x20 || b == 0x7f)
    {
        return Err(Error::new("invalid-url", "URL contains invalid characters"));
    }
    let Some(rest) = trimmed
        .strip_prefix("https://")
        .or_else(|| {
            (trimmed.len() >= 8 && trimmed[..8].eq_ignore_ascii_case("https://"))
                .then(|| &trimmed[8..])
        })
    else {
        return Err(Error::new("insecure-url", "Only HTTPS URLs are allowed"));
    };
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    if authority.is_empty() || authority.contains('@') || authority.contains('[') {
        return Err(Error::new("invalid-url", "URL authority is not permitted"));
    }
    let (host, port) = match authority.split_once(':') {
        Some((h, p)) => (h, Some(p)),
        None => (authority, None),
    };
    if let Some(p) = port
        && p != "443"
    {
        return Err(Error::new("invalid-url", "Non-standard HTTPS port rejected"));
    }
    let host_lower = host.to_ascii_lowercase();
    let allowed = if allow_redirect_hosts {
        REDIRECT_ALLOWED_HOSTS
    } else {
        BASE_ALLOWED_HOSTS
    };
    if !allowed.iter().any(|h| *h == host_lower) {
        return Err(Error::new(
            "disallowed-host",
            format!("Host '{host_lower}' is not in the updater allowlist"),
        ));
    }
    Ok(trimmed.to_string())
}

/// Strictly pins an AppImage or `.sha256` download URL to `repo` on GitHub:
/// - `https://github.com/{repo}/releases/download/v{ver}/{name}` (case-insensitive repo match)
/// - `https://api.github.com/repos/{repo}/releases/assets/<id>` (case-insensitive repo match)
pub fn is_pinned_github_asset_url(url: &str, repo: &str, version: &str, name: &str) -> bool {
    if !is_valid_repo(repo)
        || name.is_empty()
        || name.contains('/')
        || name.contains('\\')
        || name.contains("..")
        || name.contains('?')
        || name.contains('#')
        || url != url.trim()
    {
        return false;
    }
    let Some(ver) = canonical_release_version(version) else {
        return false;
    };
    if validate_url(url, false).is_err() {
        return false;
    }
    if url.len() < 8 || !url[..8].eq_ignore_ascii_case("https://") {
        return false;
    }
    let rest = &url[8..];
    let Some((authority, path)) = rest.split_once('/') else {
        return false;
    };
    let host = authority.to_ascii_lowercase();
    if host == "github.com" {
        let expected_tail = format!("/releases/download/v{ver}/{name}");
        let Some(repo_part) = path.strip_suffix(&expected_tail) else {
            return false;
        };
        return repo_part.eq_ignore_ascii_case(repo);
    }
    if host == "api.github.com" {
        let Some(after_repos) = path.strip_prefix("repos/") else {
            return false;
        };
        if after_repos.len() <= repo.len()
            || !after_repos.is_char_boundary(repo.len())
            || !after_repos[..repo.len()].eq_ignore_ascii_case(repo)
        {
            return false;
        }
        let Some(id) = after_repos[repo.len()..].strip_prefix("/releases/assets/") else {
            return false;
        };
        return !id.is_empty() && id.len() <= 20 && id.bytes().all(|b| b.is_ascii_digit());
    }
    false
}

/// Validates a single release asset filename: no path separators, no `..`, no control chars,
/// and exact match against `<asset_prefix>-<ver>-x86_64.AppImage` (or `.sha256` suffix).
pub fn expected_appimage_name(asset_prefix: &str, version: &str) -> Result<String, Error> {
    let ver = canonical_release_version(version)
        .ok_or_else(|| Error::new("invalid-version", "Release version is not strict semver"))?;
    if asset_prefix.is_empty()
        || asset_prefix.contains('/')
        || asset_prefix.contains('\\')
        || asset_prefix.contains("..")
        || !asset_prefix
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return Err(Error::new("invalid-prefix", "Invalid asset prefix"));
    }
    Ok(format!("{asset_prefix}-{ver}-x86_64.AppImage"))
}

/// Strictly parses a `.sha256` file: must contain **exactly one** non-empty line of the form
/// `<64-hex>  <expected_name>` (or `*<expected_name>`).
pub fn parse_sha256_file(contents: &str, expected_name: &str) -> Result<[u8; 32], Error> {
    let lines: Vec<&str> = contents
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    if lines.len() != 1 {
        return Err(Error::new(
            "invalid-checksum",
            "Checksum file must contain exactly one entry",
        ));
    }
    let line = lines[0];
    let mut parts = line.split_whitespace();
    let hex = parts
        .next()
        .ok_or_else(|| Error::new("invalid-checksum", "Missing SHA-256 hex digest"))?;
    let name = parts
        .next()
        .ok_or_else(|| Error::new("invalid-checksum", "Missing filename in checksum file"))?;
    if parts.next().is_some() {
        return Err(Error::new(
            "invalid-checksum",
            "Unexpected extra tokens in checksum file",
        ));
    }
    let name = name.strip_prefix('*').unwrap_or(name);
    if name != expected_name {
        return Err(Error::new(
            "checksum-name-mismatch",
            "Checksum filename does not match expected asset",
        ));
    }
    decode_hex_32(hex)
}

/// Decodes a 64-character hex string into 32 bytes.
pub fn decode_hex_32(hex: &str) -> Result<[u8; 32], Error> {
    let hex = hex.trim();
    if hex.len() != 64 {
        return Err(Error::new(
            "invalid-checksum",
            "SHA-256 digest must be 64 hex characters",
        ));
    }
    let bytes = hex.as_bytes();
    let mut out = [0u8; 32];
    for i in 0..32 {
        let hi = hex_nibble(bytes[i * 2])
            .ok_or_else(|| Error::new("invalid-checksum", "Invalid hex character in SHA-256"))?;
        let lo = hex_nibble(bytes[i * 2 + 1])
            .ok_or_else(|| Error::new("invalid-checksum", "Invalid hex character in SHA-256"))?;
        out[i] = (hi << 4) | lo;
    }
    Ok(out)
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Constant-time 32-byte digest comparison.
pub fn ct_eq_32(a: &[u8; 32], b: &[u8; 32]) -> bool {
    let mut diff = 0u8;
    for i in 0..32 {
        diff |= std::hint::black_box(a[i] ^ b[i]);
    }
    std::hint::black_box(diff) == 0
}

/// Optional v1.1 signature verification hook (`SHA256SUMS.minisig`).
///
/// Always returns `Ok(())` in v1 while releases transition to signed checksums; will require a
/// valid `ed25519` signature in v1.1.
pub fn verify_signature(_sums: &[u8], _sig: Option<&[u8]>) -> Result<(), Error> {
    Ok(())
}

// ------------------------------------------------------------------ Private files & flock

fn cstring(s: &OsStr) -> io::Result<CString> {
    CString::new(s.as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL byte"))
}

fn ensure_private_dir(path: &Path) -> io::Result<OwnedFd> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    let cname = cstring(path.as_os_str())?;
    if unsafe { libc::mkdir(cname.as_ptr(), 0o700) } != 0 {
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::AlreadyExists {
            return Err(err);
        }
    }
    let fd = unsafe {
        libc::open(
            cname.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd.as_raw_fd(), &mut st) } != 0 {
        return Err(io::Error::last_os_error());
    }
    if (st.st_mode & libc::S_IFMT) != libc::S_IFDIR
        || st.st_uid != unsafe { libc::geteuid() }
        || (st.st_mode & 0o022) != 0
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "directory is not a private user-owned folder",
        ));
    }
    Ok(fd)
}

/// The first buffer for reading a file of `size` bytes (by `fstat`) capped at `limit`: one byte
/// more than it holds, so a file over the limit (or one that grew) shows.
fn initial_read_len(size: u64, limit: usize) -> usize {
    usize::try_from(size)
        .unwrap_or(usize::MAX)
        .min(limit)
        .saturating_add(1)
}

/// Reads a regular file without following symlinks or blocking on FIFOs, capped at `limit` bytes.
fn read_small_regular(path: &Path, limit: usize) -> Option<Vec<u8>> {
    let cname = cstring(path.as_os_str()).ok()?;
    let fd = unsafe {
        libc::open(
            cname.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return None;
    }
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd.as_raw_fd(), &mut st) } != 0
        || (st.st_mode & libc::S_IFMT) != libc::S_IFREG
    {
        return None;
    }
    // Sized from `fstat` (capped at the limit) and grown only if the file grows while read, so a
    // big `limit` costs nothing for a small file.
    let size = u64::try_from(st.st_size).unwrap_or(0);
    if size > limit as u64 {
        return None;
    }
    let mut data = vec![0u8; initial_read_len(size, limit)];
    let mut filled = 0usize;
    loop {
        if filled == data.len() {
            if filled > limit {
                break;
            }
            let next = filled.saturating_mul(2).max(64).min(limit.saturating_add(1));
            data.resize(next, 0);
        }
        let n = unsafe {
            libc::read(
                fd.as_raw_fd(),
                data[filled..].as_mut_ptr().cast(),
                data.len() - filled,
            )
        };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return None;
        }
        if n == 0 {
            break;
        }
        filled += n as usize;
    }
    if filled > limit {
        return None;
    }
    data.truncate(filled);
    Some(data)
}

fn read_json_object_with_limit(path: &Path, limit: usize) -> Option<Map<String, Value>> {
    let bytes = read_small_regular(path, limit)?;
    let val: Value = serde_json::from_slice(&bytes).ok()?;
    val.as_object().cloned()
}

fn read_json_object(path: &Path) -> Option<Map<String, Value>> {
    read_json_object_with_limit(path, MAX_LOCAL_JSON_BYTES)
}

fn unique_suffix() -> String {
    let n = TMP_COUNTER.fetch_add(1, AtomicOrdering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    format!("{}-{}-{:08x}", std::process::id(), n, nanos)
}

/// Atomically writes `data` to `path` (`0600`) inside a private user-owned directory using
/// `O_CREAT|O_EXCL|O_NOFOLLOW`, `fsync(file)`, `renameat`, and `fsync(dirfd)`.
fn atomic_write_private(path: &Path, data: &[u8]) -> io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "path has no parent"))?;
    let file_name = path
        .file_name()
        .and_then(OsStr::to_str)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid filename"))?;
    let dirfd = ensure_private_dir(parent)?;
    let cdest = cstring(OsStr::new(file_name))?;

    for _ in 0..32 {
        let tmp_name = format!(".{file_name}.tmp-{}", unique_suffix());
        let ctmp = cstring(OsStr::new(&tmp_name))?;
        let fd = unsafe {
            libc::openat(
                dirfd.as_raw_fd(),
                ctmp.as_ptr(),
                libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0o600 as libc::c_uint,
            )
        };
        if fd < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::AlreadyExists {
                continue;
            }
            return Err(err);
        }
        let mut file = unsafe { File::from_raw_fd(fd) };
        let write_res = file.write_all(data).and_then(|()| file.sync_all());
        drop(file);
        if let Err(err) = write_res {
            unsafe { libc::unlinkat(dirfd.as_raw_fd(), ctmp.as_ptr(), 0) };
            return Err(err);
        }
        if unsafe { libc::renameat(dirfd.as_raw_fd(), ctmp.as_ptr(), dirfd.as_raw_fd(), cdest.as_ptr()) } != 0
        {
            let err = io::Error::last_os_error();
            unsafe { libc::unlinkat(dirfd.as_raw_fd(), ctmp.as_ptr(), 0) };
            return Err(err);
        }
        let _ = unsafe { libc::fsync(dirfd.as_raw_fd()) };
        return Ok(());
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "could not allocate unique temp file",
    ))
}

struct FileLock {
    _file: File,
}

impl FileLock {
    fn open_file(path: &Path) -> io::Result<File> {
        let parent = path
            .parent()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "lock path has no parent"))?;
        let name = path
            .file_name()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "lock path has no name"))?;
        let dirfd = ensure_private_dir(parent)?;
        let cname = cstring(name)?;
        let fd = unsafe {
            libc::openat(
                dirfd.as_raw_fd(),
                cname.as_ptr(),
                libc::O_RDWR | libc::O_CREAT | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0o600 as libc::c_uint,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(unsafe { File::from_raw_fd(fd) })
    }

    fn try_exclusive(path: &Path) -> io::Result<Option<Self>> {
        let file = Self::open_file(path)?;
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc == 0 {
            return Ok(Some(Self { _file: file }));
        }
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::WouldBlock {
            Ok(None)
        } else {
            Err(err)
        }
    }

    fn exclusive_with_timeout(path: &Path, timeout: Duration) -> io::Result<Self> {
        let file = Self::open_file(path)?;
        let deadline = Instant::now() + timeout;
        let mut backoff = Duration::from_millis(5);
        loop {
            let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
            if rc == 0 {
                return Ok(Self { _file: file });
            }
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            if err.kind() != io::ErrorKind::WouldBlock {
                return Err(err);
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "timed out waiting for lock",
                ));
            }
            let remaining = deadline.saturating_duration_since(now);
            std::thread::sleep(backoff.min(remaining));
            backoff = (backoff * 2).min(Duration::from_millis(100));
        }
    }
}

struct UnlinkAtGuard {
    dirfd: RawFd,
    name: CString,
    armed: bool,
}

impl UnlinkAtGuard {
    fn new(dirfd: RawFd, name: CString) -> Self {
        Self {
            dirfd,
            name,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for UnlinkAtGuard {
    fn drop(&mut self) {
        if self.armed {
            unsafe { libc::unlinkat(self.dirfd, self.name.as_ptr(), 0) };
        }
    }
}

// ------------------------------------------------------------------ Config & Cache Store

/// Reads effective preferences for `app` from `~/.config/maprisma/updates.json`.
///
/// Missing, corrupt, unknown-schema, or oversized (>256 KiB) files safely return defaults.
pub fn prefs(app: &UpdateApp) -> Prefs {
    prefs_in(app, &UpdatePaths::default_user())
}

/// Reads effective preferences for `app` from a custom [`UpdatePaths`].
pub fn prefs_in(app: &UpdateApp, paths: &UpdatePaths) -> Prefs {
    let Some(root) = read_json_object(&paths.config_file()) else {
        return Prefs::default();
    };
    if root.get("schema").and_then(Value::as_u64) != Some(SCHEMA_VERSION) {
        return Prefs::default();
    }
    let mut eff = Prefs::default();
    if let Some(def) = root.get("default").and_then(Value::as_object) {
        if let Some(s) = def.get("schedule").and_then(Value::as_str) {
            eff.schedule = Schedule::from_str_lossy(s);
        }
        if let Some(c) = def.get("compat").and_then(Value::as_bool) {
            eff.compat = c;
        }
    }
    if let Some(apps) = root.get("apps").and_then(Value::as_object)
        && let Some(app_obj) = apps.get(app.id).and_then(Value::as_object)
    {
        if let Some(s) = app_obj.get("schedule").and_then(Value::as_str) {
            eff.schedule = Schedule::from_str_lossy(s);
        }
        if let Some(c) = app_obj.get("compat").and_then(Value::as_bool) {
            eff.compat = c;
        }
    }
    eff
}

/// Saves per-app preferences for `app` under `apps.<app.id>` in `~/.config/maprisma/updates.json`,
/// preserving `default` (`auto_install: false`) and other apps' entries.
pub fn set_prefs(app: &UpdateApp, new_prefs: Prefs) -> io::Result<()> {
    set_prefs_in(app, new_prefs, &UpdatePaths::default_user())
}

/// Saves per-app preferences using custom [`UpdatePaths`].
pub fn set_prefs_in(app: &UpdateApp, new_prefs: Prefs, paths: &UpdatePaths) -> io::Result<()> {
    let _lock = FileLock::exclusive_with_timeout(&paths.cache_dir.join("_config.lock"), LOCK_TIMEOUT)?;
    let mut root = read_json_object(&paths.config_file())
        .filter(|m| m.get("schema").and_then(Value::as_u64) == Some(SCHEMA_VERSION))
        .unwrap_or_default();

    root.insert("schema".into(), json!(SCHEMA_VERSION));

    let def_entry = root
        .entry("default")
        .or_insert_with(|| {
            json!({
                "schedule": Schedule::Daily.as_str(),
                "compat": true,
                "auto_install": false,
            })
        });
    if let Some(def_obj) = def_entry.as_object_mut() {
        def_obj
            .entry("schedule")
            .or_insert_with(|| json!(Schedule::Daily.as_str()));
        def_obj.entry("compat").or_insert_with(|| json!(true));
        def_obj.insert("auto_install".into(), json!(false));
    } else {
        *def_entry = json!({
            "schedule": Schedule::Daily.as_str(),
            "compat": true,
            "auto_install": false,
        });
    }

    let apps_entry = root.entry("apps").or_insert_with(|| json!({}));
    if !apps_entry.is_object() {
        *apps_entry = json!({});
    }
    if let Some(apps_obj) = apps_entry.as_object_mut() {
        apps_obj.insert(
            app.id.to_string(),
            json!({
                "schedule": new_prefs.schedule.as_str(),
                "compat": new_prefs.compat,
            }),
        );
    }

    let mut bytes = serde_json::to_vec_pretty(&Value::Object(root))
        .map_err(|e| io::Error::other(e.to_string()))?;
    bytes.push(b'\n');
    atomic_write_private(&paths.config_file(), &bytes)
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct LastAttempt {
    version: String,
    result: String,
    at: String,
    count: u32,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Etags {
    releases: Option<String>,
    compat: Option<String>,
    gh_latest: Option<String>,
}

#[derive(Debug, Clone, Default)]
struct AppCache {
    checked_at: Option<String>,
    next_due: Option<String>,
    backoff_until: Option<String>,
    current: Option<String>,
    latest: Option<String>,
    release_url: Option<String>,
    assets: Vec<ReleaseAsset>,
    compat: Compat,
    etag: Etags,
    skipped: Option<String>,
    pending_from: Option<String>,
    last_attempt: Option<LastAttempt>,
}

impl AppCache {
    fn from_value(obj: &Map<String, Value>) -> Option<Self> {
        if obj.get("schema").and_then(Value::as_u64) != Some(SCHEMA_VERSION) {
            return None;
        }
        let s = |k: &str| opt_str(obj.get(k)).map(ToString::to_string);
        let mut cache = AppCache {
            checked_at: s("checked_at"),
            next_due: s("next_due"),
            backoff_until: s("backoff_until"),
            current: s("current"),
            latest: s("latest"),
            release_url: s("release_url").filter(|u| validate_url(u, false).is_ok()),
            skipped: s("skipped"),
            pending_from: s("pending_from"),
            ..Default::default()
        };
        if let Some(arr) = obj.get("assets").and_then(Value::as_array) {
            for a in arr {
                if let Some(asset) = parse_asset_value(a) {
                    cache.assets.push(asset);
                }
            }
        }
        if let Some(c) = obj.get("compat").and_then(Value::as_object) {
            cache.compat.state = c
                .get("state")
                .and_then(Value::as_str)
                .map(CompatState::from_str_lossy)
                .unwrap_or(CompatState::Unknown);
            cache.compat.fixed_in = opt_str(c.get("fixed_in")).map(|v| sanitize_text(v, 40));
            if let Some(libs) = c.get("missing_libs").and_then(Value::as_array) {
                cache.compat.missing_libs = libs
                    .iter()
                    .filter_map(Value::as_str)
                    .map(|l| sanitize_text(l, 80))
                    .filter(|l| !l.is_empty())
                    .collect();
            }
            if let Some(hits) = c.get("hits").and_then(Value::as_array) {
                for h in hits {
                    if let Some(ho) = h.as_object()
                        && let Some(id) = opt_str(ho.get("id"))
                    {
                        cache.compat.hits.push(CompatHit {
                            key: opt_str(ho.get("key")).unwrap_or(id).to_string(),
                            id: sanitize_text(id, 80),
                            source: opt_str(ho.get("source")).unwrap_or("advisory").to_string(),
                            status: opt_str(ho.get("status")).unwrap_or("investigating").to_string(),
                            severity: opt_str(ho.get("severity")).unwrap_or("warning").to_string(),
                            fixed_in: opt_str(ho.get("fixed_in")).map(|v| sanitize_text(v, 40)),
                            title: sanitize_text(opt_str(ho.get("title")).unwrap_or(id), 120),
                            hint: sanitize_text(opt_str(ho.get("hint")).unwrap_or(""), 360),
                        });
                    }
                }
            }
        }
        if let Some(e) = obj.get("etag").and_then(Value::as_object) {
            cache.etag.releases = opt_str(e.get("releases")).map(ToString::to_string);
            cache.etag.compat = opt_str(e.get("compat")).map(ToString::to_string);
            cache.etag.gh_latest = opt_str(e.get("gh_latest")).map(ToString::to_string);
        }
        if let Some(la) = obj.get("last_attempt").and_then(Value::as_object)
            && let (Some(version), Some(result), Some(at)) = (
                opt_str(la.get("version")),
                opt_str(la.get("result")),
                opt_str(la.get("at")),
            )
        {
            cache.last_attempt = Some(LastAttempt {
                version: version.to_string(),
                result: result.to_string(),
                at: at.to_string(),
                count: la.get("count").and_then(Value::as_u64).unwrap_or(1) as u32,
            });
        }
        Some(cache)
    }

    fn to_value(&self) -> Value {
        let compat_ids: Vec<String> = self.compat.hits.iter().map(|h| h.id.clone()).collect();
        let compat_hits: Vec<Value> = self
            .compat
            .hits
            .iter()
            .map(|h| {
                json!({
                    "key": h.key,
                    "id": h.id,
                    "source": h.source,
                    "status": h.status,
                    "severity": h.severity,
                    "fixed_in": h.fixed_in,
                    "title": h.title,
                    "hint": h.hint,
                })
            })
            .collect();
        let assets: Vec<Value> = self
            .assets
            .iter()
            .map(|a| {
                json!({
                    "name": a.name,
                    "size": a.size,
                    "url": a.url,
                    "sha256": a.sha256,
                })
            })
            .collect();
        let last_attempt = self.last_attempt.as_ref().map(|la| {
            json!({
                "version": la.version,
                "result": la.result,
                "at": la.at,
                "count": la.count,
            })
        });
        json!({
            "schema": SCHEMA_VERSION,
            "checked_at": self.checked_at,
            "next_due": self.next_due,
            "backoff_until": self.backoff_until,
            "current": self.current,
            "latest": self.latest,
            "release_url": self.release_url,
            "assets": assets,
            "compat": {
                "state": self.compat.state.as_str(),
                "ids": compat_ids,
                "fixed_in": self.compat.fixed_in,
                "missing_libs": self.compat.missing_libs,
                "hits": compat_hits,
            },
            "etag": {
                "releases": self.etag.releases,
                "compat": self.etag.compat,
                "gh_latest": self.etag.gh_latest,
            },
            "skipped": self.skipped,
            "pending_from": self.pending_from,
            "last_attempt": last_attempt,
        })
    }
}

fn load_app_cache(app: &UpdateApp, paths: &UpdatePaths) -> AppCache {
    let Ok(file) = paths.app_cache_file(app.id) else {
        return AppCache::default();
    };
    read_json_object(&file)
        .and_then(|o| AppCache::from_value(&o))
        .unwrap_or_default()
}

fn save_app_cache(app: &UpdateApp, paths: &UpdatePaths, cache: &AppCache) -> io::Result<()> {
    let file = paths.app_cache_file(app.id)?;
    let mut bytes = serde_json::to_vec_pretty(&cache.to_value())
        .map_err(|e| io::Error::other(e.to_string()))?;
    bytes.push(b'\n');
    atomic_write_private(&file, &bytes)
}

fn parse_asset_value(v: &Value) -> Option<ReleaseAsset> {
    let obj = v.as_object()?;
    let name = opt_str(obj.get("name"))?.to_string();
    if name.contains('/') || name.contains('\\') || name.contains("..") {
        return None;
    }
    let url = opt_str(obj.get("url"))
        .or_else(|| opt_str(obj.get("browser_download_url")))?;
    let url = validate_url(url, true).ok()?;
    let size = obj.get("size").and_then(Value::as_u64).unwrap_or(0);
    let sha256 = opt_str(obj.get("sha256"))
        .map(|s| s.to_ascii_lowercase())
        .or_else(|| {
            opt_str(obj.get("digest"))
                .and_then(|d| d.strip_prefix("sha256:"))
                .map(|s| s.to_ascii_lowercase())
        })
        .filter(|h| decode_hex_32(h).is_ok());
    Some(ReleaseAsset {
        name,
        size,
        url,
        sha256,
    })
}

// ------------------------------------------------------------------ Install mode & action

/// Process environment inputs for [`detect_install_mode_with`] (enabling deterministic tests).
#[derive(Debug, Clone)]
pub struct InstallEnv {
    pub dev_env: bool,
    pub appimage: Option<PathBuf>,
    pub appdir: Option<PathBuf>,
    pub exe: Option<PathBuf>,
    pub euid: u32,
    pub home: Option<PathBuf>,
}

impl InstallEnv {
    pub fn from_process() -> Self {
        Self {
            dev_env: std::env::var("MAPRISMA_DEV").as_deref() == Ok("1"),
            appimage: std::env::var_os("APPIMAGE")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from),
            appdir: std::env::var_os("APPDIR")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from),
            exe: std::env::current_exe().ok(),
            euid: unsafe { libc::geteuid() },
            home: std::env::var_os("HOME")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from),
        }
    }
}

/// Detects how `app` is installed in the current process environment.
pub fn detect_install_mode(app: &UpdateApp) -> InstallMode {
    detect_install_mode_with(app, &InstallEnv::from_process())
}

/// Pure/testable installation-mode detector.
pub fn detect_install_mode_with(app: &UpdateApp, env: &InstallEnv) -> InstallMode {
    // 1. Dev detection (Security invariant 13).
    if env.dev_env
        || app.version.ends_with("-dev")
        || app.version.ends_with("+dirty")
        || env
            .exe
            .as_deref()
            .is_some_and(|exe| is_dev_exe_path(exe, env.home.as_deref()))
    {
        return InstallMode::Dev;
    }

    // 2. AppImage preconditions (Security invariant 7 + M1).
    // Only consider $APPIMAGE if this process actually belongs to that AppImage
    // (matching asset_prefix and exe inside $APPDIR or equal to $APPIMAGE).
    // Otherwise ignore inherited $APPIMAGE and fall through to tarball/system detection.
    if let Some(ref ai_path) = env.appimage
        && exe_belongs_to_appimage(
            ai_path,
            env.appdir.as_deref(),
            env.exe.as_deref(),
            Some(app.asset_prefix),
        )
    {
        if verify_appimage_preconditions(
            ai_path,
            env.appdir.as_deref(),
            env.exe.as_deref(),
            Some(app.asset_prefix),
            env.euid,
        )
        .is_ok()
        {
            return InstallMode::AppImage;
        }
        // If this process is running from its own AppImage but the file isn't safely user-owned
        // (e.g. root-owned or under /usr or /opt), degrade cleanly without self-swap.
        if is_system_path(ai_path) {
            return InstallMode::System;
        }
        return InstallMode::Unknown;
    }

    // 3. System vs UserTarball vs Unknown (Security invariants 11 & 12).
    if let Some(ref exe) = env.exe {
        if is_system_path(exe) {
            return InstallMode::System;
        }
        if let Ok(st) = lstat_path(exe)
            && st.st_uid != env.euid
        {
            return InstallMode::System;
        }
        if let Some(ref home) = env.home {
            let user_local = home.join(".local");
            if exe.starts_with(&user_local) {
                return InstallMode::UserTarball;
            }
        }
    }

    InstallMode::Unknown
}

fn is_dev_exe_path(exe: &Path, home: Option<&Path>) -> bool {
    for comp in exe.components() {
        if let Component::Normal(name) = comp
            && (name == "target" || name == "build")
        {
            return true;
        }
    }
    let home_canon = home.and_then(|h| std::fs::canonicalize(h).ok());
    let mut cur = exe.parent();
    let mut depth = 0usize;
    while let Some(dir) = cur {
        if depth > 8
            || dir == Path::new("/")
            || dir == Path::new("/tmp")
            || dir == Path::new("/var/tmp")
            || dir == Path::new("/run")
            || home.is_some_and(|h| dir == h)
            || home_canon.as_deref().is_some_and(|h| dir == h)
        {
            break;
        }
        if dir.join(".git").exists()
            || dir.join("Cargo.toml").exists()
            || dir.join("pubspec.yaml").exists()
        {
            return true;
        }
        cur = dir.parent();
        depth += 1;
    }
    false
}

fn is_system_path(path: &Path) -> bool {
    path.starts_with("/usr") || path.starts_with("/opt") || path.starts_with("/bin")
}

fn lstat_path(path: &Path) -> io::Result<libc::stat> {
    let cname = cstring(path.as_os_str())?;
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::lstat(cname.as_ptr(), &mut st) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(st)
}

fn appimage_name_matches_prefix(appimage: &Path, asset_prefix: Option<&str>) -> bool {
    let Some(prefix) = asset_prefix.filter(|p| !p.is_empty()) else {
        return true;
    };
    appimage
        .file_name()
        .and_then(OsStr::to_str)
        .is_some_and(|name| name.starts_with(prefix))
}

fn is_valid_appdir_mount(appdir: &Path) -> bool {
    appdir.is_absolute()
        && appdir.to_string_lossy().starts_with("/tmp/.mount_")
        && !appdir.components().any(|c| matches!(c, Component::ParentDir))
        && appdir.is_dir()
}

fn exe_belongs_to_appimage(
    appimage: &Path,
    appdir: Option<&Path>,
    exe: Option<&Path>,
    asset_prefix: Option<&str>,
) -> bool {
    let Some(exe_path) = exe else {
        return false;
    };
    if !appimage_name_matches_prefix(appimage, asset_prefix) {
        return false;
    }
    if exe_path == appimage {
        return true;
    }
    appdir.is_some_and(|ad| is_valid_appdir_mount(ad) && exe_path.starts_with(ad))
}

struct AppImageTarget {
    dirfd: OwnedFd,
    dev: u64,
    ino: u64,
}

/// Verifies all AppImage replacement preconditions (Security invariant 7 + M1).
fn verify_appimage_preconditions(
    appimage: &Path,
    appdir: Option<&Path>,
    exe: Option<&Path>,
    asset_prefix: Option<&str>,
    euid: u32,
) -> Result<AppImageTarget, Error> {
    if !appimage.is_absolute() {
        return Err(Error::new("appimage-relative", "$APPIMAGE must be absolute"));
    }
    let canon = std::fs::canonicalize(appimage)
        .map_err(|e| Error::new("appimage-canonical", format!("cannot canonicalize $APPIMAGE: {e}")))?;
    if canon != appimage {
        return Err(Error::new(
            "appimage-not-canonical",
            "$APPIMAGE must be canonical and not traverse symlinks",
        ));
    }

    if !appimage_name_matches_prefix(appimage, asset_prefix) {
        return Err(Error::new(
            "appimage-prefix-mismatch",
            "$APPIMAGE filename does not match this application",
        ));
    }

    let Some(exe_path) = exe else {
        return Err(Error::new(
            "appimage-exe-mismatch",
            "Cannot determine running executable for AppImage check",
        ));
    };
    let valid_exe = exe_path == appimage
        || appdir.is_some_and(|ad| is_valid_appdir_mount(ad) && exe_path.starts_with(ad));
    if !valid_exe {
        return Err(Error::new(
            "appimage-exe-mismatch",
            "Running executable is not mounted from this AppImage's $APPDIR",
        ));
    }

    let parent = appimage
        .parent()
        .ok_or_else(|| Error::new("appimage-parent", "$APPIMAGE has no parent directory"))?;
    let name = appimage
        .file_name()
        .ok_or_else(|| Error::new("appimage-name", "$APPIMAGE has no filename"))?;

    if is_tmp_dir(parent) {
        return Err(Error::new(
            "appimage-in-tmp",
            "Refusing to self-update an AppImage located in /tmp",
        ));
    }

    // Open parent with O_DIRECTORY | O_NOFOLLOW and verify ownership & permissions.
    let cparent = cstring(parent.as_os_str())
        .map_err(|_| Error::new("appimage-parent", "Invalid parent path"))?;
    let dirfd = unsafe {
        libc::open(
            cparent.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if dirfd < 0 {
        return Err(Error::new(
            "appimage-parent",
            "Cannot open AppImage parent directory safely",
        ));
    }
    let dirfd = unsafe { OwnedFd::from_raw_fd(dirfd) };
    let mut dst: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(dirfd.as_raw_fd(), &mut dst) } != 0 {
        return Err(Error::new("appimage-parent", "Cannot stat parent directory"));
    }
    if (dst.st_mode & libc::S_IFMT) != libc::S_IFDIR
        || dst.st_uid != euid
        || (dst.st_mode & 0o022) != 0
        || (dst.st_mode & 0o1000) != 0
    {
        return Err(Error::new(
            "appimage-parent-unsafe",
            "AppImage parent directory is not exclusively user-owned and private",
        ));
    }

    // Open target with O_PATH | O_NOFOLLOW and check fstat + lstat.
    let cname = cstring(name).map_err(|_| Error::new("appimage-name", "Invalid AppImage name"))?;
    let tfd = unsafe {
        libc::openat(
            dirfd.as_raw_fd(),
            cname.as_ptr(),
            libc::O_PATH | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if tfd < 0 {
        return Err(Error::new(
            "appimage-symlink",
            "AppImage target is missing or a symlink",
        ));
    }
    let tfd = unsafe { OwnedFd::from_raw_fd(tfd) };
    let mut tst: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(tfd.as_raw_fd(), &mut tst) } != 0 {
        return Err(Error::new("appimage-stat", "Cannot stat AppImage target"));
    }
    if (tst.st_mode & libc::S_IFMT) != libc::S_IFREG || tst.st_uid != euid {
        return Err(Error::new(
            "appimage-owner",
            "AppImage target must be a user-owned regular file",
        ));
    }

    Ok(AppImageTarget {
        dirfd,
        dev: tst.st_dev,
        ino: tst.st_ino,
    })
}

fn is_tmp_dir(dir: &Path) -> bool {
    if dir == Path::new("/tmp") || dir == Path::new("/var/tmp") {
        return true;
    }
    if let Ok(canon) = std::fs::canonicalize(dir)
        && (canon == Path::new("/tmp") || canon == Path::new("/var/tmp"))
    {
        return true;
    }
    false
}

/// How long a `PATH` scan for Maprisma Settings is trusted (it is installed rarely).
const SETTINGS_SCAN_TTL: Duration = Duration::from_secs(60);

fn has_maprisma_settings() -> bool {
    if cfg!(test) {
        return false;
    }
    static CACHE: std::sync::Mutex<Option<(Instant, bool)>> = std::sync::Mutex::new(None);
    cached_for(&CACHE, SETTINGS_SCAN_TTL, Instant::now(), || {
        which_in_path("maprisma-settings-core").is_some()
            || which_in_path("maprisma-settings").is_some()
    })
}

/// `cache`'s value while younger than `ttl`, else `compute()` (stored with `now`).
fn cached_for<T: Copy>(
    cache: &std::sync::Mutex<Option<(Instant, T)>>,
    ttl: Duration,
    now: Instant,
    compute: impl FnOnce() -> T,
) -> T {
    let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((at, value)) = *guard
        && now.saturating_duration_since(at) < ttl
    {
        return value;
    }
    let value = compute();
    *guard = Some((now, value));
    value
}

fn is_executable_file(path: &Path) -> bool {
    std::fs::metadata(path)
        .is_ok_and(|meta| meta.is_file() && (meta.permissions().mode() & 0o111) != 0)
}

fn which_in_path(bin: &str) -> Option<PathBuf> {
    let path_env = std::env::var_os("PATH");
    let home = std::env::var_os("HOME").map(PathBuf::from);
    which_in_path_with(bin, path_env.as_deref(), home.as_deref())
}

fn which_in_path_with(bin: &str, path_env: Option<&OsStr>, home: Option<&Path>) -> Option<PathBuf> {
    if bin.is_empty() || bin.contains('/') || bin.contains('\0') {
        return None;
    }
    if let Some(path_env) = path_env {
        for dir in std::env::split_paths(path_env) {
            if dir.as_os_str().is_empty() || !dir.is_absolute() {
                continue;
            }
            let cand = dir.join(bin);
            if is_executable_file(&cand) {
                return Some(cand);
            }
        }
    }
    if let Some(home) = home
        && !home.as_os_str().is_empty()
        && home.is_absolute()
    {
        let cand = home.join(".local/bin").join(bin);
        if is_executable_file(&cand) {
            return Some(cand);
        }
    }
    None
}

fn decide_action(
    app: &UpdateApp,
    mode: InstallMode,
    latest: Option<&Release>,
    skipped: Option<&str>,
    compat: &Compat,
    last_attempt: Option<&LastAttempt>,
    settings_available: bool,
) -> Action {
    if mode == InstallMode::Dev {
        return Action::None;
    }
    let has_newer_release = latest.is_some_and(|r| is_newer_release(app.version, &r.version));
    let is_skipped = match (latest, skipped) {
        (Some(rel), Some(skip)) => compare_versions(&rel.version, skip) == Ordering::Equal,
        _ => false,
    };
    let has_update = has_newer_release && !is_skipped;
    let needs_update = has_update || compat.state == CompatState::UpdateNeeded;
    if !needs_update {
        return Action::None;
    }

    // Loop guard: if 2+ attempts for the same latest version failed, degrade to manual release page.
    if let (Some(rel), Some(la)) = (latest, last_attempt)
        && compare_versions(&la.version, &rel.version) == Ordering::Equal
        && la.count >= 2
        && la.result.starts_with("failed:")
    {
        return Action::OpenReleasePage;
    }

    match mode {
        InstallMode::AppImage => {
            if has_newer_release && app.validated_repo().is_some() {
                Action::UpdateNow
            } else if latest.is_some() {
                Action::OpenReleasePage
            } else {
                Action::None
            }
        }
        InstallMode::UserTarball => {
            if settings_available {
                Action::ViaSettings
            } else {
                Action::OpenReleasePage
            }
        }
        InstallMode::System => Action::PacmanHint,
        InstallMode::Unknown => Action::OpenReleasePage,
        InstallMode::Dev => Action::None,
    }
}

// ------------------------------------------------------------------ Startup loop guard

/// Checks `MAPRISMA_UPDATED_FROM` / `MAPRISMA_UPDATE_JOB` (and cached `pending_from`) once per
/// process on startup, recording `failed:not-applied` if the binary version did not advance or
/// `ok` (clearing stale `latest`/`skipped`) if the update succeeded.
pub fn apply_startup_loop_guard(app: &UpdateApp, paths: &UpdatePaths) -> bool {
    *STARTUP_LOOP_GUARD_ONCE.get_or_init(|| {
        let from = std::env::var("MAPRISMA_UPDATED_FROM").ok();
        let job = std::env::var("MAPRISMA_UPDATE_JOB").ok();
        apply_startup_loop_guard_with(app, paths, from.as_deref(), job.as_deref(), now_unix())
    })
}

/// Pure/testable startup loop guard. Returns `true` if a failed/not-applied update was recorded.
pub fn apply_startup_loop_guard_with(
    app: &UpdateApp,
    paths: &UpdatePaths,
    updated_from: Option<&str>,
    update_job: Option<&str>,
    now: i64,
) -> bool {
    let env_from = match (
        updated_from.map(str::trim).filter(|s| !s.is_empty()),
        update_job.map(str::trim).filter(|s| !s.is_empty()),
    ) {
        (Some(from), Some(job)) if job == app.id => Some(from.to_string()),
        _ => None,
    };

    let mut cache = load_app_cache(app, paths);
    let pending_from = cache
        .pending_from
        .take()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let Some(from) = env_from.or(pending_from) else {
        return false;
    };

    // Update succeeded! Mirror Dart's success branch: record ok (count 1) and clear stale latest/skipped.
    if compare_versions(app.version, &from) == Ordering::Greater {
        cache.current = Some(app.version.to_string());
        cache.last_attempt = Some(LastAttempt {
            version: app.version.to_string(),
            result: "ok".to_string(),
            at: format_utc(now),
            count: 1,
        });
        if cache
            .latest
            .as_deref()
            .is_some_and(|l| !is_newer_release(app.version, l))
        {
            cache.latest = None;
            cache.release_url = None;
            cache.assets.clear();
        }
        if cache
            .skipped
            .as_deref()
            .is_some_and(|s| !is_newer_release(app.version, s))
        {
            cache.skipped = None;
        }
        let _ = save_app_cache(app, paths, &cache);
        return false;
    }

    // Update did not take effect (still running <= previous version).
    let target_ver = cache
        .last_attempt
        .as_ref()
        .map(|la| la.version.clone())
        .or_else(|| cache.latest.clone())
        .unwrap_or_else(|| from.clone());

    let next_count = match cache
        .last_attempt
        .as_ref()
        .filter(|la| compare_versions(&la.version, &target_ver) == Ordering::Equal)
    {
        Some(la) if la.result == "ok" => la.count.max(1),
        Some(la) => la.count.saturating_add(1),
        None => 1,
    };

    cache.current = Some(app.version.to_string());
    cache.last_attempt = Some(LastAttempt {
        version: target_ver,
        result: "failed:not-applied".to_string(),
        at: format_utc(now),
        count: next_count,
    });
    let _ = save_app_cache(app, paths, &cache);
    true
}

fn in_post_update_cooldown(app: &UpdateApp) -> bool {
    let has_from = std::env::var("MAPRISMA_UPDATED_FROM")
        .ok()
        .is_some_and(|v| !v.trim().is_empty());
    let matches_job = std::env::var("MAPRISMA_UPDATE_JOB")
        .ok()
        .is_some_and(|v| v.trim() == app.id);
    if !has_from || !matches_job {
        return false;
    }
    let (started, _) = process_start();
    started.elapsed() < Duration::from_secs(POST_UPDATE_COOLDOWN_SECS)
}

// ------------------------------------------------------------------ Schedule & due logic

/// Deterministic pseudo-random jitter in `[-1200, +1200]` seconds (±20 minutes).
pub fn schedule_jitter_secs(app_id: &str, now: i64) -> i64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in app_id.as_bytes() {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h ^= (now as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    h ^= h >> 33;
    let span = (JITTER_RANGE_SECS * 2 + 1) as u64;
    (h % span) as i64 - JITTER_RANGE_SECS
}

/// Computes the next due Unix timestamp for `schedule`, or `None` for `Off`/`Startup`.
pub fn next_due_unix(app_id: &str, schedule: Schedule, now: i64) -> Option<i64> {
    let base = match schedule {
        Schedule::Off | Schedule::Startup => return None,
        Schedule::Daily => DAY_SECS,
        Schedule::Weekly => WEEK_SECS,
    };
    Some(now + base + schedule_jitter_secs(app_id, now))
}

/// Returns `true` if `app` is due for an automatic update/compat check at `now_unix`.
pub fn is_due(app: &UpdateApp, now: i64) -> bool {
    let (_, started_unix) = process_start();
    is_due_in(app, &UpdatePaths::default_user(), now, started_unix)
}

/// Testable due-check using custom [`UpdatePaths`] and `process_started_unix`.
pub fn is_due_in(app: &UpdateApp, paths: &UpdatePaths, now: i64, process_started_unix: i64) -> bool {
    let p = prefs_in(app, paths);
    if p.schedule == Schedule::Off {
        return false;
    }
    let cache = load_app_cache(app, paths);
    if let Some(ref bo) = cache.backoff_until
        && parse_utc(bo).is_some_and(|until| now < until)
    {
        return false;
    }
    match p.schedule {
        Schedule::Off => false,
        Schedule::Startup => match cache.checked_at.as_deref().and_then(parse_utc) {
            None => true,
            Some(ts) => ts < process_started_unix,
        },
        Schedule::Daily | Schedule::Weekly => match cache.next_due.as_deref().and_then(parse_utc) {
            None => true,
            Some(due) => now >= due,
        },
    }
}

// ------------------------------------------------------------------ Curl HTTP client

#[derive(Debug)]
struct HttpResponse {
    status: u16,
    url_effective: String,
    etag: Option<String>,
    retry_after: Option<String>,
    ratelimit_reset: Option<String>,
}

fn parse_curl_headers_and_validate(
    hdr_bytes: &[u8],
    stderr_bytes: &[u8],
    allow_redirect_hosts: bool,
) -> Result<HttpResponse, Error> {
    let hdr_text = String::from_utf8_lossy(hdr_bytes);
    let mut last_status: u16 = 0;
    let mut etag: Option<String> = None;
    let mut retry_after: Option<String> = None;
    let mut ratelimit_reset: Option<String> = None;

    for raw_line in hdr_text.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with("HTTP/") {
            // Reset per-response headers on each redirect hop, while validating every Location.
            etag = None;
            retry_after = None;
            ratelimit_reset = None;
            if let Some(code_s) = line.split_whitespace().nth(1)
                && let Ok(code) = code_s.parse::<u16>()
            {
                last_status = code;
            }
            continue;
        }
        if let Some((k, v)) = line.split_once(':') {
            let k_lower = k.trim().to_ascii_lowercase();
            let v_trim = v.trim();
            match k_lower.as_str() {
                "location" => {
                    // Validate absolute and protocol-relative redirect URLs against allowlist
                    // (origin-relative `/path` redirects stay on the same validated host).
                    if v_trim.contains("://") || v_trim.starts_with("//") {
                        validate_url(v_trim, allow_redirect_hosts)?;
                    }
                }
                "etag" if !v_trim.is_empty() => etag = Some(v_trim.to_string()),
                "retry-after" if !v_trim.is_empty() => retry_after = Some(v_trim.to_string()),
                "x-ratelimit-reset" if !v_trim.is_empty() => {
                    ratelimit_reset = Some(v_trim.to_string());
                }
                _ => {}
            }
        }
    }

    let stderr_text = String::from_utf8_lossy(stderr_bytes);
    let mut url_effective = String::new();
    for line in stderr_text.lines().rev() {
        if let Some(rest) = line.trim().strip_prefix("MAPRISMA_META ") {
            let mut parts = rest.splitn(2, ' ');
            if let Some(code_s) = parts.next()
                && let Ok(code) = code_s.parse::<u16>()
                && code != 0
            {
                last_status = code;
            }
            if let Some(u) = parts.next() {
                url_effective = u.trim().to_string();
            }
            break;
        }
    }

    if url_effective.is_empty() {
        return Err(Error::new(
            "network-error",
            "Could not verify effective URL from curl",
        ));
    }
    validate_url(&url_effective, allow_redirect_hosts)?;

    Ok(HttpResponse {
        status: last_status,
        url_effective,
        etag,
        retry_after,
        ratelimit_reset,
    })
}

fn parse_backoff_until(resp: &HttpResponse, now: i64) -> i64 {
    if let Some(ref ra) = resp.retry_after
        && let Ok(secs) = ra.trim().parse::<i64>()
        && secs > 0
    {
        return now + secs.clamp(60, DAY_SECS);
    }
    if let Some(ref reset) = resp.ratelimit_reset
        && let Ok(ts) = reset.trim().parse::<i64>()
        && ts > now
    {
        return ts.min(now + DAY_SECS);
    }
    now + 3600
}

struct CurlRequest<'a> {
    url: &'a str,
    etag: Option<&'a str>,
    extra_headers: &'a [&'a str],
    max_bytes: u64,
    timeout: Duration,
    allow_redirect_hosts: bool,
    allow_special_status: bool,
    cache_dir: &'a Path,
}

fn validate_http_status(status: u16, exit_ok: bool, allow_special_status: bool) -> Result<(), Error> {
    if allow_special_status && (status == 304 || status == 403 || status == 429) {
        return Ok(());
    }
    if !exit_ok || !(200..300).contains(&status) {
        let code = if status == 403 || status == 429 {
            "rate-limited"
        } else {
            "http-error"
        };
        return Err(Error::new(
            code,
            format!("HTTP request failed (status {status})"),
        ));
    }
    Ok(())
}

fn curl_download_to_writer<W: Write + Send>(
    req: &CurlRequest<'_>,
    writer: &mut W,
    on_progress: impl FnMut(u64),
) -> Result<HttpResponse, Error> {
    let checked_url = validate_url(req.url, req.allow_redirect_hosts)?;
    let dirfd = ensure_private_dir(req.cache_dir)
        .map_err(|e| Error::new("cache-dir", format!("Cannot prepare cache dir: {e}")))?;
    let hdr_name = format!(".hdr-{}", unique_suffix());
    let chdr = cstring(OsStr::new(&hdr_name))
        .map_err(|_| Error::new("cache-dir", "Invalid header temp name"))?;
    let hfd = unsafe {
        libc::openat(
            dirfd.as_raw_fd(),
            chdr.as_ptr(),
            libc::O_RDWR | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0o600 as libc::c_uint,
        )
    };
    if hfd < 0 {
        return Err(Error::new(
            "cache-dir",
            format!("Cannot create header file: {}", io::Error::last_os_error()),
        ));
    }
    let _hfd_owned = unsafe { OwnedFd::from_raw_fd(hfd) };
    let _hdr_guard = UnlinkAtGuard::new(dirfd.as_raw_fd(), chdr);
    let hdr_path = req.cache_dir.join(&hdr_name);
    let hdr_path_str = hdr_path.to_string_lossy().into_owned();
    let max_size_str = req.max_bytes.to_string();

    let mut owned_args: Vec<String> = vec![
        "-q".into(),
        "--proto".into(),
        "=https".into(),
        "--proto-redir".into(),
        "=https".into(),
        "--max-redirs".into(),
        "5".into(),
        "--max-filesize".into(),
        max_size_str,
        "--connect-timeout".into(),
        "15".into(),
        "--speed-time".into(),
        "30".into(),
        "--speed-limit".into(),
        "1024".into(),
        "-fsSL".into(),
        "-A".into(),
        USER_AGENT.into(),
        "-D".into(),
        hdr_path_str,
        "-w".into(),
        "%{stderr}\nMAPRISMA_META %{http_code} %{url_effective}\n".into(),
        "-o".into(),
        "-".into(),
    ];
    if let Some(tag) = req.etag
        && !tag.is_empty()
        && !tag.bytes().any(|b| b < 0x20 || b == 0x7f)
    {
        owned_args.push("-H".into());
        owned_args.push(format!("If-None-Match: {tag}"));
    }
    for h in req.extra_headers {
        owned_args.push("-H".into());
        owned_args.push((*h).to_string());
    }
    owned_args.push("--".into());
    owned_args.push(checked_url);

    let arg_refs: Vec<&str> = owned_args.iter().map(String::as_str).collect();
    let out = cmd::run_bounded_to_writer(
        "curl",
        &arg_refs,
        writer,
        req.timeout,
        req.max_bytes,
        8 * 1024,
        on_progress,
    )
    .map_err(|e| Error::new("network-error", format!("curl failed: {e}")))?;

    let hdr_bytes = read_small_regular(&hdr_path, 64 * 1024).unwrap_or_default();
    let resp = parse_curl_headers_and_validate(&hdr_bytes, &out.stderr, req.allow_redirect_hosts)?;
    // Defense in depth: re-verify the final effective URL returned by curl.
    let _ = validate_url(&resp.url_effective, req.allow_redirect_hosts)?;

    validate_http_status(resp.status, out.status.success(), req.allow_special_status)?;
    Ok(resp)
}

fn curl_fetch_bytes(
    url: &str,
    etag: Option<&str>,
    extra_headers: &[&str],
    max_bytes: u64,
    allow_redirect_hosts: bool,
    allow_special_status: bool,
    cache_dir: &Path,
) -> Result<(HttpResponse, Vec<u8>), Error> {
    let mut buf = Vec::new();
    let req = CurlRequest {
        url,
        etag,
        extra_headers,
        max_bytes,
        timeout: API_TIMEOUT,
        allow_redirect_hosts,
        allow_special_status,
        cache_dir,
    };
    let resp = curl_download_to_writer(&req, &mut buf, |_| {})?;
    Ok((resp, buf))
}

// ------------------------------------------------------------------ Shared 1h feed cache

struct SharedFeed {
    fetched_at: i64,
    etag: Option<String>,
    body: Value,
}

fn is_shared_feed_fresh(fetched_at: i64, now: i64) -> bool {
    now >= fetched_at && (now - fetched_at) < SHARED_CACHE_TTL_SECS
}

fn read_shared_feed(path: &Path) -> Option<SharedFeed> {
    let obj = read_json_object_with_limit(path, MAX_SHARED_FEED_BYTES)?;
    if obj.get("schema").and_then(Value::as_u64) != Some(SCHEMA_VERSION) {
        return None;
    }
    let fetched_at = opt_str(obj.get("fetched_at")).and_then(parse_utc)?;
    let etag = opt_str(obj.get("etag")).map(ToString::to_string);
    let body = obj.get("body")?.clone();
    Some(SharedFeed {
        fetched_at,
        etag,
        body,
    })
}

fn write_shared_feed(path: &Path, now: i64, etag: Option<&str>, body: &Value) -> io::Result<()> {
    let payload = json!({
        "schema": SCHEMA_VERSION,
        "fetched_at": format_utc(now),
        "etag": etag,
        "body": body,
    });
    let mut bytes = serde_json::to_vec(&payload).map_err(|e| io::Error::other(e.to_string()))?;
    bytes.push(b'\n');
    atomic_write_private(path, &bytes)
}

/// Fetches a shared JSON feed (`_releases.json` or `_compat.json`) with 1 h TTL and
/// `_fetch.lock` coordination so 24 apps starting together make at most 2 HTTP requests.
fn fetch_shared_json(
    url: &str,
    cache_file: &Path,
    paths: &UpdatePaths,
    force: bool,
    now: i64,
) -> Result<(Value, Option<String>, Option<i64>), Error> {
    // Fast path without lock if cache is fresh (< 1h and not in the future).
    if !force
        && let Some(cached) = read_shared_feed(cache_file)
        && is_shared_feed_fresh(cached.fetched_at, now)
    {
        return Ok((cached.body, cached.etag, None));
    }

    // Acquire shared fetch lock with bounded timeout so a stuck peer never hangs the caller.
    let lock_path = paths.fetch_lock_file();
    let _lock = FileLock::exclusive_with_timeout(&lock_path, LOCK_TIMEOUT)
        .map_err(|e| Error::new("lock-error", format!("Failed to acquire fetch lock: {e}")))?;

    // Re-check cache after acquiring lock (a peer may have just populated it!).
    let cached = read_shared_feed(cache_file);
    if !force
        && let Some(ref c) = cached
        && is_shared_feed_fresh(c.fetched_at, now)
    {
        return Ok((c.body.clone(), c.etag.clone(), None));
    }

    let etag_in = cached.as_ref().and_then(|c| c.etag.as_deref());
    match curl_fetch_bytes(
        url,
        etag_in,
        &["Accept: application/json"],
        MAX_API_JSON_BYTES,
        false,
        true,
        &paths.cache_dir,
    ) {
        Ok((resp, bytes)) => {
            if resp.status == 304
                && let Some(c) = cached
            {
                let new_etag = resp.etag.or(c.etag);
                let _ = write_shared_feed(cache_file, now, new_etag.as_deref(), &c.body);
                return Ok((c.body, new_etag, None));
            }
            if resp.status == 403 || resp.status == 429 {
                let until = parse_backoff_until(&resp, now);
                if let Some(c) = cached {
                    return Ok((c.body, c.etag, Some(until)));
                }
                return Err(Error::new("rate-limited", "Rate limited by update server"));
            }
            let body: Value = serde_json::from_slice(&bytes)
                .map_err(|e| Error::new("invalid-json", format!("Invalid JSON from {url}: {e}")))?;
            let _ = write_shared_feed(cache_file, now, resp.etag.as_deref(), &body);
            Ok((body, resp.etag, None))
        }
        Err(err) => {
            if let Some(c) = cached {
                Ok((c.body, c.etag, None))
            } else {
                Err(err)
            }
        }
    }
}

/// Parses a single repo's release entry from `releases.php`.
pub fn parse_release_from_releases_php(body: &Value, repo: &str) -> Option<Release> {
    let entry = body.get("repos")?.get(repo)?.as_object()?;
    let raw_ver = opt_str(entry.get("version"))?;
    let version = canonical_release_version(raw_ver)?;
    let release_url = opt_str(entry.get("releaseUrl"))
        .and_then(|u| validate_url(u, false).ok())
        .unwrap_or_else(|| format!("https://github.com/{repo}/releases/tag/v{version}"));
    let mut assets = Vec::new();
    if let Some(arr) = entry.get("assets").and_then(Value::as_array) {
        for a in arr {
            if let Some(asset) = parse_asset_value(a) {
                assets.push(asset);
            }
        }
    }
    Some(Release {
        version,
        release_url,
        assets,
    })
}

/// Parses a GitHub `/repos/<repo>/releases/latest` JSON payload.
pub fn parse_release_from_github(body: &Value, repo: &str) -> Option<Release> {
    let obj = body.as_object()?;
    if obj.get("draft").and_then(Value::as_bool) == Some(true)
        || obj.get("prerelease").and_then(Value::as_bool) == Some(true)
    {
        return None;
    }
    let tag = opt_str(obj.get("tag_name"))?;
    let version = canonical_release_version(tag)?;
    let release_url = opt_str(obj.get("html_url"))
        .and_then(|u| validate_url(u, false).ok())
        .unwrap_or_else(|| format!("https://github.com/{repo}/releases/tag/v{version}"));
    let mut assets = Vec::new();
    if let Some(arr) = obj.get("assets").and_then(Value::as_array) {
        for a in arr {
            if let Some(asset) = parse_asset_value(a) {
                assets.push(asset);
            }
        }
    }
    Some(Release {
        version,
        release_url,
        assets,
    })
}

struct GitHubFetch {
    release: Option<Release>,
    etag: Option<String>,
    backoff_until: Option<i64>,
}

fn fetch_github_latest(
    repo: &str,
    etag: Option<&str>,
    paths: &UpdatePaths,
    now: i64,
) -> Result<GitHubFetch, Error> {
    let url = format!("https://api.github.com/repos/{repo}/releases/latest");
    let (resp, bytes) = curl_fetch_bytes(
        &url,
        etag,
        &[
            "Accept: application/vnd.github+json",
            "X-GitHub-Api-Version: 2022-11-28",
        ],
        MAX_API_JSON_BYTES,
        false,
        true,
        &paths.cache_dir,
    )?;
    if resp.status == 304 {
        return Ok(GitHubFetch {
            release: None,
            etag: resp.etag.or_else(|| etag.map(ToString::to_string)),
            backoff_until: None,
        });
    }
    if resp.status == 403 || resp.status == 429 {
        let until = parse_backoff_until(&resp, now);
        return Ok(GitHubFetch {
            release: None,
            etag: etag.map(ToString::to_string),
            backoff_until: Some(until),
        });
    }
    let val: Value = serde_json::from_slice(&bytes)
        .map_err(|e| Error::new("invalid-json", format!("Invalid GitHub JSON: {e}")))?;
    Ok(GitHubFetch {
        release: parse_release_from_github(&val, repo),
        etag: resp.etag,
        backoff_until: None,
    })
}

// ------------------------------------------------------------------ Public check & status API

/// Loads the last cached [`Status`] for `app` instantaneously (no network, no probes).
pub fn load_status(app: &UpdateApp) -> Status {
    let _ = process_start();
    load_status_in(app, &UpdatePaths::default_user(), &InstallEnv::from_process())
}

fn cached_latest_release(app: &UpdateApp, cache: &AppCache) -> Option<Release> {
    cache.latest.as_ref().and_then(|ver| {
        if !is_newer_release(app.version, ver) {
            return None;
        }
        let url = cache.release_url.clone().or_else(|| {
            app.validated_repo()
                .map(|r| format!("https://github.com/{r}/releases/tag/v{ver}"))
        })?;
        Some(Release {
            version: ver.clone(),
            release_url: url,
            assets: cache.assets.clone(),
        })
    })
}

/// Applies a release check result onto `cache`:
/// - `Some(fetched)` updates or clears `cache.latest`/`release_url`/`assets`.
/// - `None` (network failure, rate limit, or 304 without body) preserves the cached release.
fn merge_check_release(
    app: &UpdateApp,
    cache: &mut AppCache,
    fetched: Option<Option<Release>>,
) -> Option<Release> {
    if let Some(rel_opt) = fetched {
        let offered = rel_opt.filter(|r| is_newer_release(app.version, &r.version));
        if let Some(ref rel) = offered {
            cache.latest = Some(rel.version.clone());
            cache.release_url = Some(rel.release_url.clone());
            cache.assets = rel.assets.clone();
        } else {
            cache.latest = None;
            cache.release_url = None;
            cache.assets.clear();
        }
        offered
    } else {
        cached_latest_release(app, cache)
    }
}

/// Testable cache-only status loader.
pub fn load_status_in(app: &UpdateApp, paths: &UpdatePaths, env: &InstallEnv) -> Status {
    let _ = apply_startup_loop_guard(app, paths);
    let cache = load_app_cache(app, paths);
    let mode = detect_install_mode_with(app, env);
    let latest = cached_latest_release(app, &cache);
    let action = decide_action(
        app,
        mode,
        latest.as_ref(),
        cache.skipped.as_deref(),
        &cache.compat,
        cache.last_attempt.as_ref(),
        has_maprisma_settings(),
    );
    Status {
        current: app.version.to_string(),
        latest,
        skipped: cache.skipped,
        compat: cache.compat,
        mode,
        checked_at: cache.checked_at,
        action,
        error: None,
    }
}

/// Performs a blocking update and compatibility check, updating `~/.cache/maprisma/updates/<id>.json`.
///
/// Run on a background thread (e.g. `tokio::task::spawn_blocking`) when called from a UI app.
pub fn check(app: &UpdateApp, force: bool) -> Result<Status, Error> {
    check_in(app, force, &UpdatePaths::default_user(), &InstallEnv::from_process())
}

/// Performs a blocking update and compatibility check using custom paths and environment.
pub fn check_in(
    app: &UpdateApp,
    force: bool,
    paths: &UpdatePaths,
    env: &InstallEnv,
) -> Result<Status, Error> {
    let now = now_unix();
    let _ = apply_startup_loop_guard(app, paths);
    let mode = detect_install_mode_with(app, env);
    let p = prefs_in(app, paths);
    let mut cache = load_app_cache(app, paths);

    // Opportunistically clean up stale .update-* files next to $APPIMAGE (>1 day old).
    if mode == InstallMode::AppImage
        && let Some(ref ai) = env.appimage
    {
        cleanup_stale_staged_files(ai, env.euid);
    }

    if !force
        && let Some(ref bo) = cache.backoff_until
        && parse_utc(bo).is_some_and(|until| now < until)
    {
        return Ok(load_status_in(app, paths, env));
    }

    let mut error_note: Option<String> = None;
    // `Some(rel_opt)` when a definitive release check succeeded; `None` when the check failed
    // or was rate-limited/304 so previously cached release info is preserved.
    let mut fetched_release: Option<Option<Release>> = None;

    // 1. Release check (only when app has a valid public repo).
    if let Some(repo) = app.validated_repo() {
        match fetch_shared_json(
            RELEASES_API_URL,
            &paths.releases_cache_file(),
            paths,
            force,
            now,
        ) {
            Ok((body, etag, backoff)) => {
                cache.etag.releases = etag;
                if let Some(until) = backoff {
                    cache.backoff_until = Some(format_utc(until));
                }
                fetched_release = Some(parse_release_from_releases_php(&body, repo));
            }
            Err(e) => {
                // Fallback to GitHub Releases API only on explicit forced check when releases.php fails.
                if force {
                    match fetch_github_latest(repo, cache.etag.gh_latest.as_deref(), paths, now) {
                        Ok(gh) => {
                            cache.etag.gh_latest = gh.etag;
                            if let Some(until) = gh.backoff_until {
                                cache.backoff_until = Some(format_utc(until));
                            } else if gh.release.is_some() {
                                fetched_release = Some(gh.release);
                            }
                        }
                        Err(gh_err) => {
                            error_note = Some(gh_err.message);
                        }
                    }
                } else {
                    error_note = Some(e.message);
                }
            }
        }
    } else {
        fetched_release = Some(None);
    }

    // 2. Desktop compatibility check (if enabled in prefs).
    let compat = if p.compat {
        let (manifest, feed_ok) = match fetch_shared_json(
            COMPAT_FEED_URL,
            &paths.compat_cache_file(),
            paths,
            force,
            now,
        ) {
            Ok((body, etag, backoff)) => {
                cache.etag.compat = etag;
                if let Some(until) = backoff {
                    cache.backoff_until = Some(format_utc(until));
                }
                let ok = body.get("schema").and_then(Value::as_u64) == Some(SCHEMA_VERSION);
                (ok.then_some(body), ok)
            }
            Err(_) => (None, false),
        };

        // The libraries this process loaded at start are all there; only a package change since
        // then can have removed one, so `ldd` runs only when that may have happened.
        let (missing_libs, ldd_failed) = if libs_may_have_changed() {
            match probe_self_ldd() {
                Ok(libs) => (libs, false),
                Err(()) => (Vec::new(), true),
            }
        } else {
            (Vec::new(), false)
        };

        let hits = if let Some(ref m) = manifest {
            let mut apps_map = BTreeMap::new();
            for cid in app.compat_ids() {
                apps_map.insert(cid, app.version.to_string());
            }
            apps_map.insert(app.id.to_string(), app.version.to_string());
            let desk = desktop_name_str(desktop::desktop());
            // `pacman -Q` only when some advisory could match this app at all.
            if advisories_may_match(m, desk, &apps_map) {
                let pkgs = probe_pacman_packages(Some(m));
                let lang = current_language_code();
                evaluate_advisories(m, desk, &pkgs, &apps_map, &lang)
            } else {
                Vec::new()
            }
        } else {
            Vec::new()
        };

        summarize_compat(hits, missing_libs, ldd_failed, feed_ok)
    } else {
        Compat {
            state: CompatState::Unknown,
            ..Default::default()
        }
    };

    // Only keep `latest` if strictly newer than current (no downgrades, no prereleases).
    // Preserve cached `latest`/assets when a release fetch failed.
    let offered_latest = merge_check_release(app, &mut cache, fetched_release);

    cache.checked_at = Some(format_utc(now));
    cache.next_due = next_due_unix(app.id, p.schedule, now).map(format_utc);
    cache.current = Some(app.version.to_string());
    cache.compat = compat.clone();
    let _ = save_app_cache(app, paths, &cache);

    let action = decide_action(
        app,
        mode,
        offered_latest.as_ref(),
        cache.skipped.as_deref(),
        &compat,
        cache.last_attempt.as_ref(),
        has_maprisma_settings(),
    );

    Ok(Status {
        current: app.version.to_string(),
        latest: offered_latest,
        skipped: cache.skipped,
        compat,
        mode,
        checked_at: cache.checked_at,
        action,
        error: error_note,
    })
}

/// Records `version` as skipped by the user in per-app cache.
pub fn skip_version(app: &UpdateApp, version: &str) -> io::Result<()> {
    skip_version_in(app, version, &UpdatePaths::default_user())
}

pub fn skip_version_in(app: &UpdateApp, version: &str, paths: &UpdatePaths) -> io::Result<()> {
    let mut cache = load_app_cache(app, paths);
    cache.skipped = Some(sanitize_text(version, 40));
    save_app_cache(app, paths, &cache)
}

// ------------------------------------------------------------------ Atomic AppImage swap

/// Cleans up stale `.<name>.update-*` files older than 24 hours in `appimage`'s parent directory.
pub fn cleanup_stale_staged_files(appimage: &Path, euid: u32) {
    let (Some(parent), Some(base_name)) = (appimage.parent(), appimage.file_name().and_then(OsStr::to_str))
    else {
        return;
    };
    let prefix = format!(".{base_name}.update-");
    let Ok(entries) = std::fs::read_dir(parent) else {
        return;
    };
    let now = SystemTime::now();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_s) = name.to_str() else {
            continue;
        };
        if !name_s.starts_with(&prefix) {
            continue;
        }
        let path = entry.path();
        let Ok(st) = lstat_path(&path) else {
            continue;
        };
        if (st.st_mode & libc::S_IFMT) != libc::S_IFREG || st.st_uid != euid {
            continue;
        }
        if let Ok(meta) = std::fs::symlink_metadata(&path)
            && let Ok(mtime) = meta.modified()
            && let Ok(age) = now.duration_since(mtime)
            && age.as_secs() >= STALE_UPDATE_FILE_SECS
        {
            let _ = std::fs::remove_file(&path);
        }
    }
}

/// Stages, verifies (constant-time SHA-256 from open fd), checks target `(dev, ino)` unchanged,
/// and atomically swaps a new AppImage into `appimage_path`.
///
/// The `write_payload` callback writes the candidate binary into the open `0600` staged file
/// descriptor (`O_RDWR|O_CREAT|O_EXCL|O_NOFOLLOW`) located in the **same directory** as
/// `appimage_path` (guaranteeing same filesystem / no `EXDEV`).
///
/// The `before_swap` hook is invoked right before the final `fstatat` + `renameat` (for tests
/// verifying inode-swap abort).
#[allow(clippy::too_many_arguments)]
pub fn atomic_swap_appimage<W, H>(
    appimage_path: &Path,
    appdir: Option<&Path>,
    exe_path: Option<&Path>,
    asset_prefix: Option<&str>,
    euid: u32,
    expected_sha256: &[u8; 32],
    write_payload: W,
    mut on_progress: impl FnMut(Progress),
    before_swap: H,
) -> Result<(), Error>
where
    W: FnOnce(&mut File, &mut dyn FnMut(Progress)) -> Result<[u8; 32], Error>,
    H: FnOnce(),
{
    let orig = verify_appimage_preconditions(appimage_path, appdir, exe_path, asset_prefix, euid)?;
    let dirfd = orig.dirfd;
    let name = appimage_path
        .file_name()
        .and_then(OsStr::to_str)
        .ok_or_else(|| Error::new("appimage-name", "Invalid AppImage filename"))?;
    let cname = cstring(OsStr::new(name))
        .map_err(|_| Error::new("appimage-name", "Invalid AppImage filename"))?;

    // Allocate unique staged file in the same directory (O_CREAT | O_EXCL | O_NOFOLLOW, 0600).
    let (mut staged_file, ctmp) = {
        let mut created = None;
        for _ in 0..32 {
            let tmp_name = format!(".{name}.update-{}", unique_suffix());
            let ctmp = cstring(OsStr::new(&tmp_name))
                .map_err(|_| Error::new("stage-failed", "Invalid staged filename"))?;
            let fd = unsafe {
                libc::openat(
                    dirfd.as_raw_fd(),
                    ctmp.as_ptr(),
                    libc::O_RDWR
                        | libc::O_CREAT
                        | libc::O_EXCL
                        | libc::O_NOFOLLOW
                        | libc::O_CLOEXEC,
                    0o600 as libc::c_uint,
                )
            };
            if fd >= 0 {
                created = Some((unsafe { File::from_raw_fd(fd) }, ctmp));
                break;
            }
            let err = io::Error::last_os_error();
            if err.kind() != io::ErrorKind::AlreadyExists {
                return Err(Error::new(
                    "stage-failed",
                    format!("Cannot create staged file: {err}"),
                ));
            }
        }
        created.ok_or_else(|| Error::new("stage-failed", "Could not allocate staged file"))?
    };

    let mut unlink_guard = UnlinkAtGuard::new(dirfd.as_raw_fd(), ctmp.clone());

    // Stream payload into staged file (returns streaming SHA-256).
    let stream_digest = write_payload(&mut staged_file, &mut on_progress)?;

    on_progress(Progress::Verifying);

    // 1. Constant-time check against streaming SHA-256.
    if !ct_eq_32(&stream_digest, expected_sha256) {
        return Err(Error::new(
            "checksum-mismatch",
            "Downloaded file SHA-256 did not match expected checksum",
        ));
    }

    // 2. fsync staged file and mark executable (0755).
    staged_file
        .sync_all()
        .map_err(|e| Error::new("io-error", format!("fsync failed: {e}")))?;
    if unsafe { libc::fchmod(staged_file.as_raw_fd(), 0o755) } != 0 {
        return Err(Error::new(
            "chmod-failed",
            format!("fchmod failed: {}", io::Error::last_os_error()),
        ));
    }

    // 3. Re-verify SHA-256 directly from the open staged file descriptor (no re-open, zero TOCTOU).
    staged_file
        .seek(SeekFrom::Start(0))
        .map_err(|e| Error::new("io-error", format!("seek failed: {e}")))?;
    let fd_digest = hash_reader(&mut staged_file)
        .map_err(|e| Error::new("io-error", format!("readback failed: {e}")))?;
    if !ct_eq_32(&fd_digest, expected_sha256) {
        return Err(Error::new(
            "checksum-mismatch",
            "Staged file SHA-256 changed before install",
        ));
    }

    // Hook for tests to simulate concurrent target swap before renameat.
    before_swap();

    on_progress(Progress::Installing);

    // 4. Verify target (dev, ino), type, and owner did not change since precondition check.
    let mut cur_st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe {
        libc::fstatat(
            dirfd.as_raw_fd(),
            cname.as_ptr(),
            &mut cur_st,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    } != 0
    {
        return Err(Error::new(
            "target-gone",
            "Target AppImage disappeared during update",
        ));
    }
    if (cur_st.st_mode & libc::S_IFMT) != libc::S_IFREG
        || cur_st.st_uid != euid
        || cur_st.st_dev != orig.dev
        || cur_st.st_ino != orig.ino
    {
        return Err(Error::new(
            "target-changed",
            "Target AppImage was modified concurrently; aborting update",
        ));
    }

    // 5. Atomic rename in same directory + fsync parent directory.
    drop(staged_file);
    if unsafe {
        libc::renameat(
            dirfd.as_raw_fd(),
            ctmp.as_ptr(),
            dirfd.as_raw_fd(),
            cname.as_ptr(),
        )
    } != 0
    {
        return Err(Error::new(
            "rename-failed",
            format!("Atomic rename failed: {}", io::Error::last_os_error()),
        ));
    }
    unlink_guard.disarm();
    let _ = unsafe { libc::fsync(dirfd.as_raw_fd()) };
    Ok(())
}

fn hash_reader<R: Read>(r: &mut R) -> io::Result<[u8; 32]> {
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        match r.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => hasher.update(&buf[..n]),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    let out: [u8; 32] = hasher.finalize().into();
    Ok(out)
}

struct HashingFileWriter<'a> {
    file: &'a mut File,
    hasher: Sha256,
}

impl<'a> HashingFileWriter<'a> {
    fn new(file: &'a mut File) -> Self {
        Self {
            file,
            hasher: Sha256::new(),
        }
    }

    fn finalize(self) -> [u8; 32] {
        self.hasher.finalize().into()
    }
}

impl Write for HashingFileWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.file.write(buf)?;
        self.hasher.update(&buf[..n]);
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

/// Downloads, verifies, and atomically installs the latest AppImage release for `app`.
///
/// Enforces single-flight locking (`flock` on `<id>.lock`), post-update cooldown, loop guard,
/// `releases.php` ⇄ GitHub version agreement, `.sha256` verification, and same-directory atomic
/// rename. Returns [`Restart`] for the caller to invoke [`relaunch`] and exit.
pub fn update(app: &UpdateApp, progress: impl FnMut(Progress)) -> Result<Restart, Error> {
    update_in(
        app,
        &UpdatePaths::default_user(),
        &InstallEnv::from_process(),
        progress,
    )
}

/// Enforces H1: self-update NEVER falls back to `releases.php` alone; a valid GitHub release is
/// required and must agree in version with `releases.php` when both are present.
fn select_verified_update_release(
    php_rel: Option<Release>,
    gh_rel: Option<Release>,
) -> Result<Release, Error> {
    let Some(g) = gh_rel else {
        return Err(Error::new(
            "no-release",
            "Could not verify latest release from GitHub",
        ));
    };
    if let Some(ref p) = php_rel
        && compare_versions(&p.version, &g.version) != Ordering::Equal
    {
        return Err(Error::new(
            "version-mismatch",
            "Release metadata from maprisma.com and GitHub did not match",
        ));
    }
    Ok(g)
}

pub fn update_in(
    app: &UpdateApp,
    paths: &UpdatePaths,
    env: &InstallEnv,
    mut progress: impl FnMut(Progress),
) -> Result<Restart, Error> {
    let now = now_unix();
    let _ = apply_startup_loop_guard(app, paths);

    if in_post_update_cooldown(app) {
        let err = Error::new(
            "cooldown",
            "Recently restarted after an update; please wait a moment before trying again",
        );
        progress(Progress::Failed(err.message.clone()));
        return Err(err);
    }

    let mode = detect_install_mode_with(app, env);
    if mode != InstallMode::AppImage {
        let err = Error::new(
            "unsupported-mode",
            format!("In-place self-update is not available for {} installs", mode.as_str()),
        );
        progress(Progress::Failed(err.message.clone()));
        return Err(err);
    }

    let repo = app
        .validated_repo()
        .ok_or_else(|| Error::new("no-repo", "App has no public update repository"))?;

    let appimage_path = env
        .appimage
        .clone()
        .ok_or_else(|| Error::new("no-appimage", "$APPIMAGE is not set"))?;

    // Single-flight per-app lock (Security invariant 16).
    let lock_path = paths
        .app_lock_file(app.id)
        .map_err(|e| Error::new("lock-error", format!("Invalid lock path: {e}")))?;
    let _app_lock = match FileLock::try_exclusive(&lock_path) {
        Ok(Some(l)) => l,
        Ok(None) => {
            let err = Error::new("already-running", "Update already running in another window");
            progress(Progress::Failed(err.message.clone()));
            return Err(err);
        }
        Err(e) => {
            let err = Error::new("lock-error", format!("Cannot acquire update lock: {e}"));
            progress(Progress::Failed(err.message.clone()));
            return Err(err);
        }
    };

    progress(Progress::Checking);

    let mut cache = load_app_cache(app, paths);

    // Cross-check releases.php, and always fetch fresh GitHub Releases API without ETag so retries
    // never receive a bodyless 304 and never fall back to releases.php alone (H1).
    let php_rel = fetch_shared_json(
        RELEASES_API_URL,
        &paths.releases_cache_file(),
        paths,
        true,
        now,
    )
    .ok()
    .and_then(|(body, _, _)| parse_release_from_releases_php(&body, repo));

    let gh = fetch_github_latest(repo, None, paths, now)?;
    if gh.etag.is_some() {
        cache.etag.gh_latest = gh.etag;
    }
    if let Some(until) = gh.backoff_until {
        cache.backoff_until = Some(format_utc(until));
        let _ = save_app_cache(app, paths, &cache);
        let err = Error::new("rate-limited", "GitHub API rate limit reached; try again later");
        progress(Progress::Failed(err.message.clone()));
        return Err(err);
    }

    let release = match select_verified_update_release(php_rel, gh.release) {
        Ok(r) => r,
        Err(err) => {
            progress(Progress::Failed(err.message.clone()));
            return Err(err);
        }
    };

    if !is_newer_release(app.version, &release.version) {
        let err = Error::new("up-to-date", "Already running the latest version");
        progress(Progress::Failed(err.message.clone()));
        return Err(err);
    }

    // Loop guard: refuse automated repeat after 2 failed attempts for the same target version.
    if let Some(ref la) = cache.last_attempt
        && compare_versions(&la.version, &release.version) == Ordering::Equal
        && la.count >= 2
        && la.result.starts_with("failed:")
    {
        let err = Error::new(
            "loop-guard",
            "Previous update attempts for this version did not take; please download from the release page",
        );
        progress(Progress::Failed(err.message.clone()));
        return Err(err);
    }

    let asset_name = expected_appimage_name(app.asset_prefix, &release.version)?;
    let sha_name = format!("{asset_name}.sha256");

    let appimage_asset = release
        .assets
        .iter()
        .find(|a| a.name == asset_name)
        .ok_or_else(|| {
            Error::new(
                "missing-asset",
                format!("Release does not contain expected asset {asset_name}"),
            )
        })?;

    // H1: Strictly pin AppImage download URL to this app's repo on GitHub.
    if !is_pinned_github_asset_url(&appimage_asset.url, repo, &release.version, &asset_name) {
        let err = Error::new(
            "disallowed-asset-url",
            "AppImage download URL is not pinned to this app's GitHub repository",
        );
        progress(Progress::Failed(err.message.clone()));
        return Err(err);
    }

    // Resolve expected SHA-256 (prefer separate .sha256 asset pinned to repo; require agreement if both exist).
    let expected_sha256 = resolve_expected_sha256(
        repo,
        &release,
        appimage_asset,
        &asset_name,
        &sha_name,
        &paths.cache_dir,
    )?;

    let size_cap = if appimage_asset.size > 0 {
        appimage_asset.size.min(MAX_ASSET_BYTES)
    } else {
        MAX_ASSET_BYTES
    };
    let total_opt = (appimage_asset.size > 0).then_some(appimage_asset.size);
    let asset_headers: &[&str] = if appimage_asset.url.starts_with("https://api.github.com/") {
        &["Accept: application/octet-stream"]
    } else {
        &[]
    };

    let swap_res = atomic_swap_appimage(
        &appimage_path,
        env.appdir.as_deref(),
        env.exe.as_deref(),
        Some(app.asset_prefix),
        env.euid,
        &expected_sha256,
        |staged_file, report| {
            let mut hw = HashingFileWriter::new(staged_file);
            let req = CurlRequest {
                url: &appimage_asset.url,
                etag: None,
                extra_headers: asset_headers,
                max_bytes: size_cap,
                timeout: DOWNLOAD_TIMEOUT,
                allow_redirect_hosts: true,
                allow_special_status: false,
                cache_dir: &paths.cache_dir,
            };
            curl_download_to_writer(&req, &mut hw, |got| {
                report(Progress::Downloading {
                    got,
                    total: total_opt,
                });
            })?;
            Ok(hw.finalize())
        },
        &mut progress,
        || {},
    );

    let prev_count = cache
        .last_attempt
        .as_ref()
        .filter(|la| compare_versions(&la.version, &release.version) == Ordering::Equal)
        .map(|la| la.count)
        .unwrap_or(0);

    match swap_res {
        Ok(()) => {
            cache.pending_from = Some(app.version.to_string());
            cache.last_attempt = Some(LastAttempt {
                version: release.version.clone(),
                result: "ok".to_string(),
                at: format_utc(now_unix()),
                count: prev_count.saturating_add(1),
            });
            let _ = save_app_cache(app, paths, &cache);
            progress(Progress::Restarting);
            Ok(Restart {
                app_id: app.id.to_string(),
                exe: appimage_path,
                old_version: app.version.to_string(),
                new_version: release.version,
                is_tray: app.is_tray,
            })
        }
        Err(err) => {
            cache.last_attempt = Some(LastAttempt {
                version: release.version,
                result: format!("failed:{}", err.code),
                at: format_utc(now_unix()),
                count: prev_count.saturating_add(1),
            });
            let _ = save_app_cache(app, paths, &cache);
            progress(Progress::Failed(err.message.clone()));
            Err(err)
        }
    }
}

fn resolve_expected_sha256(
    repo: &str,
    release: &Release,
    appimage_asset: &ReleaseAsset,
    asset_name: &str,
    sha_name: &str,
    cache_dir: &Path,
) -> Result<[u8; 32], Error> {
    let api_digest = match appimage_asset.sha256.as_deref() {
        Some(h) => Some(decode_hex_32(h)?),
        None => None,
    };

    if let Some(sha_asset) = release.assets.iter().find(|a| a.name == sha_name) {
        if !is_pinned_github_asset_url(&sha_asset.url, repo, &release.version, sha_name) {
            return Err(Error::new(
                "disallowed-asset-url",
                "Checksum download URL is not pinned to this app's GitHub repository",
            ));
        }
        let sha_headers: &[&str] = if sha_asset.url.starts_with("https://api.github.com/") {
            &["Accept: application/octet-stream"]
        } else {
            &[]
        };
        let (_, sha_bytes) = curl_fetch_bytes(
            &sha_asset.url,
            None,
            sha_headers,
            MAX_SHA256_BYTES,
            true,
            false,
            cache_dir,
        )?;
        verify_signature(&sha_bytes, None)?;
        let sha_text = String::from_utf8(sha_bytes)
            .map_err(|_| Error::new("invalid-checksum", "Checksum file is not valid UTF-8"))?;
        let file_digest = parse_sha256_file(&sha_text, asset_name)?;
        if let Some(api_d) = api_digest
            && !ct_eq_32(&file_digest, &api_d)
        {
            return Err(Error::new(
                "checksum-mismatch",
                "Release asset digest disagreed with .sha256 file",
            ));
        }
        return Ok(file_digest);
    }

    api_digest.ok_or_else(|| {
        Error::new(
            "missing-checksum",
            "Release has no .sha256 checksum; download manually from the release page",
        )
    })
}

// ------------------------------------------------------------------ Relaunch & External helpers

const CHILD_ENV_REMOVE: &[&str] = &[
    "APPIMAGE",
    "APPDIR",
    "ARGV0",
    "OWD",
    "MAPRISMA_UPDATED_FROM",
    "MAPRISMA_UPDATE_JOB",
];

const CHILD_ENV_PATH_LISTS: &[&str] = &[
    "LD_LIBRARY_PATH",
    "PATH",
    "XDG_DATA_DIRS",
    "GSETTINGS_SCHEMA_DIR",
    "QT_PLUGIN_PATH",
];

/// Returns the current process environment scrubbed for spawning detached children (`relaunch`,
/// `open_url`, `launch_settings_update`):
/// - Removes `APPIMAGE`, `APPDIR`, `ARGV0`, `OWD`, `MAPRISMA_UPDATED_FROM`, `MAPRISMA_UPDATE_JOB`.
/// - Drops entries inside the old `$APPDIR` from `LD_LIBRARY_PATH`, `PATH`, `XDG_DATA_DIRS`,
///   `GSETTINGS_SCHEMA_DIR`, `GDK_PIXBUF_MODULE_FILE`, and `QT_PLUGIN_PATH`.
pub fn sanitized_child_env() -> Vec<(OsString, OsString)> {
    sanitized_child_env_from(std::env::vars_os())
}

fn sanitized_child_env_from<I>(vars: I) -> Vec<(OsString, OsString)>
where
    I: IntoIterator<Item = (OsString, OsString)>,
{
    let all: Vec<(OsString, OsString)> = vars.into_iter().collect();
    let old_appdir: Option<PathBuf> = all
        .iter()
        .find(|(k, _)| k == OsStr::new("APPDIR"))
        .map(|(_, v)| v)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);

    let mut out = Vec::with_capacity(all.len());
    for (k, v) in all {
        let Some(k_str) = k.to_str() else {
            out.push((k, v));
            continue;
        };
        if CHILD_ENV_REMOVE.contains(&k_str) {
            continue;
        }
        if let Some(ref appdir) = old_appdir {
            if k_str == "GDK_PIXBUF_MODULE_FILE" {
                if Path::new(&v).starts_with(appdir) {
                    continue;
                }
            } else if CHILD_ENV_PATH_LISTS.contains(&k_str) {
                let kept: Vec<PathBuf> = std::env::split_paths(&v)
                    .filter(|p| !p.starts_with(appdir))
                    .collect();
                if kept.is_empty() {
                    continue;
                }
                if let Ok(joined) = std::env::join_paths(&kept) {
                    out.push((k, joined));
                    continue;
                }
            }
        }
        out.push((k, v));
    }
    out
}

/// Relaunches the newly installed binary detached (`setsid`, null stdio, clean AppImage env).
///
/// For tray / panel applets (`restart.is_tray == true`), returns `Ok(())` without spawning a new
/// process so the host panel/session restarts the applet cleanly when the caller exits.
pub fn relaunch(restart: &Restart) -> io::Result<()> {
    if restart.is_tray {
        return Ok(());
    }
    let mut cmd = Command::new(&restart.exe);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .env_clear()
        .envs(sanitized_child_env())
        .env("MAPRISMA_UPDATED_FROM", &restart.old_version)
        .env("MAPRISMA_UPDATE_JOB", &restart.app_id);
    // SAFETY: `setsid()` is async-signal-safe per POSIX.
    unsafe {
        cmd.pre_exec(|| {
            let _ = libc::setsid();
            Ok(())
        });
    }
    let _child = cmd.spawn()?;
    Ok(())
}

/// Validates `url` against the strict HTTPS allowlist and opens it via `xdg-open` (detached).
pub fn open_url(url: &str) -> io::Result<()> {
    let checked = validate_url(url, false)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.message))?;
    let mut cmd = Command::new("xdg-open");
    cmd.arg(checked)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .env_clear()
        .envs(sanitized_child_env());
    // SAFETY: `setsid()` is async-signal-safe per POSIX.
    unsafe {
        cmd.pre_exec(|| {
            let _ = libc::setsid();
            Ok(())
        });
    }
    spawn_reaped(&mut cmd)?;
    Ok(())
}

/// Launches `maprisma-settings-core update <app_id>` (or `maprisma-settings` as fallback) detached.
pub fn launch_settings_update(app_id: &str) -> io::Result<()> {
    let safe = safe_cache_stem(app_id)?;
    let (program, args): (PathBuf, Vec<&str>) = if let Some(core) = which_in_path("maprisma-settings-core") {
        (core, vec!["update", safe])
    } else if let Some(ui) = which_in_path("maprisma-settings") {
        (ui, Vec::new())
    } else {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "Maprisma Settings is not installed",
        ));
    };
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .env_clear()
        .envs(sanitized_child_env());
    // SAFETY: `setsid()` is async-signal-safe per POSIX.
    unsafe {
        cmd.pre_exec(|| {
            let _ = libc::setsid();
            Ok(())
        });
    }
    spawn_reaped(&mut cmd)?;
    Ok(())
}

/// Spawns `cmd` and waits for it on a small background thread, so a finished child never stays
/// a zombie while the app runs; the child's pid.
fn spawn_reaped(cmd: &mut Command) -> io::Result<u32> {
    let mut child = cmd.spawn()?;
    let pid = child.id();
    let _ = std::thread::Builder::new()
        .name("maprisma-reap".into())
        .spawn(move || {
            let _ = child.wait();
        });
    Ok(pid)
}

// ------------------------------------------------------------------ Tests

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compat_probes_skip_when_nothing_can_match() {
        let manifest = json!({
            "schema": 1,
            "advisories": [
                {"id": "a", "status": "investigating", "desktops": ["hyprland"],
                 "trigger": {"package": "icu"}, "affected_apps": [{"id": "clipboard"}]},
                {"id": "b", "status": "resolved", "desktops": [],
                 "trigger": {"package": "icu"}, "affected_apps": [{"id": "llm-monitor"}]},
                {"id": "c", "status": "investigating", "desktops": ["all"],
                 "affected_apps": [{"id": "theme"}]},
                {"id": "d", "status": "investigating", "desktops": [],
                 "trigger": {"package": "mesa"}, "affected_apps": [{"id": "Launcher"}]}
            ]
        });
        let apps = |id: &str| BTreeMap::from([(id.to_string(), "0.1.0".to_string())]);
        assert!(advisories_may_match(&manifest, "hyprland", &apps("clipboard")));
        assert!(!advisories_may_match(&manifest, "kde", &apps("clipboard")), "other desktop");
        assert!(!advisories_may_match(&manifest, "kde", &apps("llm-monitor")), "resolved");
        assert!(!advisories_may_match(&manifest, "kde", &apps("theme")), "no trigger");
        assert!(advisories_may_match(&manifest, "cosmic", &apps("launcher")), "any desktop");
        assert!(!advisories_may_match(&json!({"schema": 1}), "kde", &apps("clipboard")));
        // Whenever it says no, evaluation finds nothing for any packages.
        let pkgs = BTreeMap::from([
            ("icu".to_string(), "77.1-1".to_string()),
            ("mesa".to_string(), "26.3.1-5".to_string()),
        ]);
        for desk in ["hyprland", "kde", "cosmic"] {
            for id in ["clipboard", "llm-monitor", "theme", "launcher", "other"] {
                if !advisories_may_match(&manifest, desk, &apps(id)) {
                    assert!(evaluate_advisories(&manifest, desk, &pkgs, &apps(id), "en").is_empty());
                }
            }
        }
    }

    #[test]
    fn ldd_only_after_a_package_change() {
        let start = UNIX_EPOCH + Duration::from_secs(1_000_000);
        assert!(!package_db_changed_since(start - Duration::from_secs(3600), start));
        assert!(package_db_changed_since(start + Duration::from_secs(60), start));
        assert!(package_db_changed_since(start - Duration::from_secs(30), start), "slack");
        let stat = "1234 (my (odd) app) S 1 1234 1234 0 -1 4194304 1 0 0 0 0 0 0 0 20 0 1 0 250 0 0";
        assert_eq!(parse_start_ticks(stat), Some(250));
        assert_eq!(parse_start_ticks("garbage"), None);
        assert_eq!(parse_btime("cpu 1 2 3\nbtime 1000\n"), Some(1000));
        assert_eq!(parse_btime("cpu 1\n"), None);
        assert_eq!(
            start_time(250, 1000, 100),
            Some(UNIX_EPOCH + Duration::from_millis(1_002_500))
        );
        assert!(start_ticks_and_btime().is_some());

        let at = |secs: u64| UNIX_EPOCH + Duration::from_secs(secs);
        // Unknowns run ldd.
        assert!(libs_may_have_changed_at(at(0), 250, 1000, "cpu 1\n", 100));
        assert!(libs_may_have_changed_at(at(0), 250, 1000, "btime 1000\n", 0));
        // Started 2.5 s after a boot at 1000; nothing installed since.
        assert!(!libs_may_have_changed_at(at(500), 250, 1000, "btime 1000\n", 100));
        assert!(libs_may_have_changed_at(at(2000), 250, 1000, "btime 1000\n", 100));
    }

    #[test]
    fn ldd_check_follows_a_stepped_clock() {
        // Started 1000 s after boot; the wall clock said boot was at 100 000 then. Afterwards NTP
        // stepped it back 10 minutes, so btime now reads 99 400, and an upgrade 5 minutes after
        // the start got mtime 99 400 + 1000 + 300 = 100 700 (wall clock after the step).
        let ticks = 100;
        let start_ticks = 1000 * 100;
        let upgrade = UNIX_EPOCH + Duration::from_secs(100_700);
        // A start computed once with the old btime puts the upgrade before the start: ldd skipped.
        let cached_start = start_time(start_ticks, 100_000, ticks).unwrap();
        assert!(!package_db_changed_since(upgrade, cached_start));
        // With btime read at check time the upgrade is after the start.
        assert!(libs_may_have_changed_at(upgrade, start_ticks, 100_000, "btime 99400\n", 100));
        // And a database older than the start (same frame) still skips it.
        let before = UNIX_EPOCH + Duration::from_secs(99_400 + 1000 - 3600);
        assert!(!libs_may_have_changed_at(before, start_ticks, 100_000, "btime 99400\n", 100));

        // Forward step: the clock was 10 minutes slow at the start (btime 100 000), an upgrade
        // 5 minutes later got mtime 100 000 + 1000 + 300 = 101 300, then NTP stepped the clock
        // forward 10 minutes (btime now 100 600). A start from the fresh btime alone (101 600)
        // would put the upgrade before it.
        let upgrade = UNIX_EPOCH + Duration::from_secs(101_300);
        assert!(!package_db_changed_since(
            upgrade,
            start_time(start_ticks, 100_600, ticks).unwrap()
        ));
        assert!(libs_may_have_changed_at(upgrade, start_ticks, 100_000, "btime 100600\n", 100));
        // Still skipped when nothing was installed after the start, whichever way the clock went.
        let before = UNIX_EPOCH + Duration::from_secs(100_000 + 1000 - 3600);
        assert!(!libs_may_have_changed_at(before, start_ticks, 100_000, "btime 100600\n", 100));
        assert!(!libs_may_have_changed_at(before, start_ticks, 100_000, "btime 99400\n", 100));
    }

    #[test]
    fn settings_scan_is_cached() {
        let cache = std::sync::Mutex::new(None);
        let calls = std::cell::Cell::new(0);
        let now = Instant::now();
        let scan = || {
            calls.set(calls.get() + 1);
            true
        };
        assert!(cached_for(&cache, Duration::from_secs(60), now, scan));
        assert!(cached_for(&cache, Duration::from_secs(60), now + Duration::from_secs(30), scan));
        assert_eq!(calls.get(), 1);
        assert!(cached_for(&cache, Duration::from_secs(60), now + Duration::from_secs(61), scan));
        assert_eq!(calls.get(), 2);
    }

    #[test]
    fn spawn_reaped_leaves_no_zombie() {
        let pid = spawn_reaped(Command::new("true").stdin(Stdio::null())).unwrap();
        let stat = format!("/proc/{pid}/stat");
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            // Gone from /proc once reaped; a zombie stays there in state `Z`.
            match std::fs::read_to_string(&stat) {
                Err(_) => break,
                Ok(_) if std::time::Instant::now() >= deadline => {
                    panic!("child {pid} was not reaped")
                }
                Ok(_) => std::thread::sleep(Duration::from_millis(10)),
            }
        }
    }

    #[test]
    fn read_small_regular_buffer_follows_file_size() {
        assert_eq!(initial_read_len(5, 1024), 6);
        assert_eq!(initial_read_len(0, 1024), 1);
        assert_eq!(initial_read_len(4096, 1024), 1025);
        assert_eq!(initial_read_len(u64::MAX, usize::MAX), usize::MAX);

        let dir = std::env::temp_dir().join(format!(
            "kit-read-small-{}-{}",
            std::process::id(),
            module_path!().replace("::", "-")
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("small");
        std::fs::write(&file, b"hello").unwrap();
        // A huge limit must not allocate limit + 1 bytes up front (that overflows / aborts).
        assert_eq!(
            read_small_regular(&file, usize::MAX - 1).as_deref(),
            Some(&b"hello"[..])
        );
        assert_eq!(read_small_regular(&file, 5).as_deref(), Some(&b"hello"[..]));
        assert_eq!(read_small_regular(&file, 4), None);
        let empty = dir.join("empty");
        std::fs::write(&empty, b"").unwrap();
        assert_eq!(read_small_regular(&empty, 64).as_deref(), Some(&b""[..]));
        let big = dir.join("big");
        std::fs::write(&big, vec![b'x'; 300]).unwrap();
        assert_eq!(read_small_regular(&big, 300).map(|d| d.len()), Some(300));
        assert_eq!(read_small_regular(&big, 299), None);
        let _ = std::fs::remove_dir_all(&dir);
    }
    use std::os::unix::fs::symlink;

    const TEST_APP: UpdateApp = UpdateApp::new(
        "com.maprisma.Clipboard",
        Some("maprisma/clipboard"),
        "maprisma-clipboard",
        "0.3.0",
    )
    .with_catalog_id("clipboard");

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "maprisma-update-test-{}-{tag}-{}",
            std::process::id(),
            unique_suffix()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        dir
    }

    fn sha256_of(bytes: &[u8]) -> [u8; 32] {
        Sha256::digest(bytes).into()
    }

    fn hex_of(digest: &[u8; 32]) -> String {
        let mut s = String::with_capacity(64);
        for b in digest {
            use std::fmt::Write;
            let _ = write!(s, "{b:02x}");
        }
        s
    }

    #[test]
    fn repo_validation() {
        assert!(is_valid_repo("maprisma/clipboard"));
        assert!(is_valid_repo("maprisma/video-translator"));
        assert!(is_valid_repo("maprisma/kit_1.2"));
        assert!(!is_valid_repo("other/clipboard"));
        assert!(!is_valid_repo("maprisma/"));
        assert!(!is_valid_repo("maprisma/../evil"));
        assert!(!is_valid_repo("maprisma/.hidden"));
        assert!(!is_valid_repo("maprisma/Upper"));
        assert!(!is_valid_repo("maprisma/a/b"));
        assert_eq!(TEST_APP.validated_repo(), Some("maprisma/clipboard"));
    }

    #[test]
    fn version_normalization_and_comparison() {
        assert_eq!(normalize_compat_version("1:1.12.0-1.1"), "1.12.0");
        assert_eq!(normalize_compat_version("v0.57.2-2.1"), "0.57.2");
        assert_eq!(normalize_compat_version("V6.8.4-1"), "6.8.4");
        assert_eq!(normalize_compat_version("0.3.1-beta.1"), "0.3.1-beta.1");

        assert_eq!(compare_versions("0.3.0", "0.3.1"), Ordering::Less);
        assert_eq!(compare_versions("1:1.12.0-1.1", "1.12.0"), Ordering::Equal);
        assert_eq!(compare_versions("0.57.2-2.1", "0.56.2"), Ordering::Greater);
        assert_eq!(compare_versions("1.2.0", "1.2.0-rc1"), Ordering::Greater);
        assert_eq!(compare_versions("1.2.0-alpha", "1.2.0-beta"), Ordering::Less);

        // Strict semver release checks: no prereleases, no downgrades.
        assert!(is_newer_release("0.3.0", "0.3.1"));
        assert!(is_newer_release("0.3.0", "v0.4.0"));
        assert!(is_newer_release("0.3.0-rc.1", "0.3.0"));
        assert!(!is_newer_release("0.3.0", "0.3.0"));
        assert!(!is_newer_release("0.4.0", "0.3.9"));
        assert!(!is_newer_release("0.3.0", "0.3.1-rc.1"));
        assert!(!is_newer_release("0.3.0", "not-a-version"));
    }

    #[test]
    fn pacman_ldd_and_sanitize() {
        let pac = parse_pacman_query("hyprland 0.57.2-2.1\ncosmic-comp 1:1.12.0-1.1\n\nbadline\n");
        assert_eq!(pac.get("hyprland").map(String::as_str), Some("0.57.2-2.1"));
        assert_eq!(
            pac.get("cosmic-comp").map(String::as_str),
            Some("1:1.12.0-1.1")
        );
        assert_eq!(pac.len(), 2);

        let ldd = "\tlinux-vdso.so.1 (0x00007fff)\n\tlibicui18n.so.77 => not found\n\tlibfoo.so.1 => /usr/lib/libfoo.so.1\n\tlibbar.so.2 => not found\n";
        assert_eq!(
            parse_ldd_missing(ldd),
            vec!["libicui18n.so.77".to_string(), "libbar.so.2".to_string()]
        );

        assert_eq!(sanitize_text("  hello\x1b[31m\tworld\n ", 100), "hello [31m world");
        assert_eq!(sanitize_text("abcdef", 4), "abc…");
    }

    #[test]
    fn advisory_evaluation_matches_dart_rules() {
        let manifest = json!({
            "schema": 1,
            "advisories": [
                {
                    "id": "adv-resolved",
                    "status": "resolved",
                    "desktops": ["hyprland"],
                    "trigger": { "package": "hyprland", "min_version": "0.50.0" },
                    "severity": "breaking",
                    "title": { "en": "Old resolved" },
                    "affected_apps": [{ "id": "clipboard", "fixed_in": "0.9.0" }]
                },
                {
                    "id": "adv-draft",
                    "status": "draft",
                    "desktops": ["all"],
                    "trigger": { "package": "hyprland" },
                    "severity": "breaking",
                    "title": { "en": "Draft" },
                    "affected_apps": [{ "id": "clipboard" }]
                },
                {
                    "id": "adv-already-fixed",
                    "status": "fix_available",
                    "desktops": ["hyprland"],
                    "trigger": { "package": "hyprland", "min_version": "0.55.0" },
                    "severity": "warning",
                    "title": { "en": "Already fixed" },
                    "affected_apps": [{ "id": "clipboard", "fixed_in": "0.3.0" }]
                },
                {
                    "id": "adv-fix-needed",
                    "status": "fix_available",
                    "desktops": ["hyprland"],
                    "trigger": { "package": "hyprland", "min_version": "0.57.0", "max_version": "0.58.0" },
                    "severity": "warning",
                    "title": { "en": "Hyprland 0.57 focus bug", "de": "Hyprland 0.57 Fokus-Fehler" },
                    "hint": { "en": "Update clipboard for 0.57" },
                    "affected_apps": [{ "id": "clipboard", "fixed_in": "0.3.1" }]
                },
                {
                    "id": "adv-investigating",
                    "status": "investigating",
                    "desktops": ["all"],
                    "trigger": { "package": "wayland", "min_version": "1.26.0" },
                    "severity": "warning",
                    "title": { "en": "Wayland note" },
                    "hint": { "en": "Minor flicker" },
                    "affected_apps": [{ "id": "clipboard" }]
                },
                {
                    "id": "adv-wrong-desktop",
                    "status": "investigating",
                    "desktops": ["kde"],
                    "trigger": { "package": "wayland" },
                    "severity": "breaking",
                    "title": { "en": "KDE only" },
                    "affected_apps": [{ "id": "clipboard" }]
                }
            ]
        });

        let mut pkgs = BTreeMap::new();
        pkgs.insert("hyprland".into(), "0.57.2-2.1".into());
        pkgs.insert("wayland".into(), "1.26.0-1.1".into());
        let mut apps = BTreeMap::new();
        apps.insert("clipboard".into(), "0.3.0".into());

        let hits = evaluate_advisories(&manifest, "hyprland", &pkgs, &apps, "de");
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].id, "adv-fix-needed");
        assert_eq!(hits[0].title, "Hyprland 0.57 Fokus-Fehler");
        assert_eq!(hits[0].fixed_in.as_deref(), Some("0.3.1"));
        assert!(hits[0].hint.contains("(fixed in 0.3.1)"));
        assert_eq!(hits[1].id, "adv-investigating");
        assert_eq!(hits[1].fixed_in, None);

        let compat = summarize_compat(hits, Vec::new(), false, true);
        assert_eq!(compat.state, CompatState::UpdateNeeded);
        assert_eq!(compat.fixed_in.as_deref(), Some("0.3.1"));

        // Warning-only without fixed_in => Note.
        let note_only = vec![compat.hits[1].clone()];
        let c_note = summarize_compat(note_only, Vec::new(), false, true);
        assert_eq!(c_note.state, CompatState::Note);

        // Missing lib => UpdateNeeded even with no advisories.
        let c_lib = summarize_compat(Vec::new(), vec!["libicu.so.77".into()], false, true);
        assert_eq!(c_lib.state, CompatState::UpdateNeeded);

        // ldd failure => Unknown, never UpdateNeeded.
        let c_err = summarize_compat(Vec::new(), Vec::new(), true, true);
        assert_eq!(c_err.state, CompatState::Unknown);
    }

    #[test]
    fn config_cache_roundtrip_and_corrupt_resilience() {
        let root = scratch("cfg");
        let paths = UpdatePaths {
            config_dir: root.join("config/maprisma"),
            cache_dir: root.join("cache/maprisma/updates"),
        };

        // Missing config => safe defaults.
        assert_eq!(prefs_in(&TEST_APP, &paths), Prefs::default());

        // Write per-app override and verify exact JSON contract.
        set_prefs_in(
            &TEST_APP,
            Prefs {
                schedule: Schedule::Weekly,
                compat: false,
            },
            &paths,
        )
        .unwrap();
        let meta = std::fs::metadata(paths.config_file()).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);

        let raw: Value =
            serde_json::from_slice(&std::fs::read(paths.config_file()).unwrap()).unwrap();
        assert_eq!(raw["schema"], 1);
        assert_eq!(raw["default"]["schedule"], "daily");
        assert_eq!(raw["default"]["compat"], true);
        assert_eq!(raw["default"]["auto_install"], false);
        assert_eq!(raw["apps"]["com.maprisma.Clipboard"]["schedule"], "weekly");
        assert_eq!(raw["apps"]["com.maprisma.Clipboard"]["compat"], false);

        assert_eq!(
            prefs_in(&TEST_APP, &paths),
            Prefs {
                schedule: Schedule::Weekly,
                compat: false,
            }
        );

        // Corrupt JSON => defaults, no panic.
        std::fs::write(paths.config_file(), b"{not valid json").unwrap();
        assert_eq!(prefs_in(&TEST_APP, &paths), Prefs::default());

        // Oversized (>256 KiB) => defaults, no panic.
        std::fs::write(paths.config_file(), vec![b' '; MAX_LOCAL_JSON_BYTES + 16]).unwrap();
        assert_eq!(prefs_in(&TEST_APP, &paths), Prefs::default());

        // Unknown schema => defaults.
        std::fs::write(paths.config_file(), br#"{"schema":99,"default":{"schedule":"off"}}"#)
            .unwrap();
        assert_eq!(prefs_in(&TEST_APP, &paths), Prefs::default());

        // Schedule due logic + UTC roundtrip (including Dart fractional seconds).
        let ts = parse_utc("2026-12-07T14:18:11.123456Z").unwrap();
        assert_eq!(format_utc(ts), "2026-12-07T14:18:11Z");

        set_prefs_in(&TEST_APP, Prefs { schedule: Schedule::Off, compat: true }, &paths).unwrap();
        assert!(!is_due_in(&TEST_APP, &paths, ts, ts));

        set_prefs_in(&TEST_APP, Prefs { schedule: Schedule::Daily, compat: true }, &paths).unwrap();
        assert!(is_due_in(&TEST_APP, &paths, ts, ts));
        let cache = AppCache {
            checked_at: Some(format_utc(ts)),
            next_due: Some(format_utc(ts + 3600)),
            ..Default::default()
        };
        save_app_cache(&TEST_APP, &paths, &cache).unwrap();
        assert!(!is_due_in(&TEST_APP, &paths, ts + 100, ts));
        assert!(is_due_in(&TEST_APP, &paths, ts + 3601, ts));

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn url_allowlist_blocks_malicious_urls_and_redirects() {
        assert!(validate_url("https://maprisma.com/api/releases.php", false).is_ok());
        assert!(validate_url("https://api.github.com/repos/maprisma/clipboard/releases/latest", false).is_ok());
        assert!(validate_url("https://github.com/maprisma/clipboard/releases/tag/v0.3.1", false).is_ok());
        assert!(validate_url("https://objects.githubusercontent.com/file", false).is_err());
        assert!(validate_url("https://objects.githubusercontent.com/file", true).is_ok());
        assert!(validate_url("https://release-assets.githubusercontent.com/file", true).is_ok());

        // Malicious / disallowed cases.
        assert!(validate_url("http://maprisma.com/api/releases.php", true).is_err());
        assert!(validate_url("file:///etc/passwd", true).is_err());
        assert!(validate_url("https://evil.com/payload", true).is_err());
        assert!(validate_url("https://maprisma.com.evil.com/api", true).is_err());
        assert!(validate_url("https://maprisma.com@evil.com/api", true).is_err());
        assert!(validate_url("https://maprisma.com:8443/api", true).is_err());
        assert!(validate_url("https://maprisma.com/a\nb", true).is_err());

        // Redirect header validation rejects hijack to untrusted host.
        let bad_hdr = b"HTTP/2 302\r\nlocation: https://evil.example/a.AppImage\r\n\r\n";
        let err = parse_curl_headers_and_validate(
            bad_hdr,
            b"MAPRISMA_META 200 https://evil.example/a.AppImage\n",
            true,
        )
        .unwrap_err();
        assert_eq!(err.code, "disallowed-host");

        // Good redirect to githubusercontent succeeds.
        let good_hdr = b"HTTP/2 302\r\nlocation: https://objects.githubusercontent.com/abc\r\n\r\nHTTP/2 200\r\netag: \"v1\"\r\n\r\n";
        let ok = parse_curl_headers_and_validate(
            good_hdr,
            b"MAPRISMA_META 200 https://objects.githubusercontent.com/abc\n",
            true,
        )
        .unwrap();
        assert_eq!(ok.status, 200);
        assert_eq!(ok.etag.as_deref(), Some("\"v1\""));

        // Protocol-relative //host redirects are rejected.
        let proto_rel = b"HTTP/2 302\r\nlocation: //evil.example/a.AppImage\r\n\r\n";
        assert!(
            parse_curl_headers_and_validate(
                proto_rel,
                b"MAPRISMA_META 200 https://objects.githubusercontent.com/abc\n",
                true,
            )
            .is_err()
        );
        let proto_rel_gh = b"HTTP/2 302\r\nlocation: //github.com/maprisma/clipboard\r\n\r\n";
        assert!(
            parse_curl_headers_and_validate(
                proto_rel_gh,
                b"MAPRISMA_META 200 https://github.com/maprisma/clipboard\n",
                true,
            )
            .is_err()
        );
    }

    #[test]
    fn sha256_file_strict_parsing() {
        let digest = sha256_of(b"appimage-bytes");
        let hex = hex_of(&digest);
        let name = "maprisma-clipboard-0.3.1-x86_64.AppImage";

        let ok = parse_sha256_file(&format!("{hex}  {name}\n"), name).unwrap();
        assert!(ct_eq_32(&ok, &digest));

        // Binary mode asterisk accepted.
        let ok2 = parse_sha256_file(&format!("{hex} *{name}\n"), name).unwrap();
        assert!(ct_eq_32(&ok2, &digest));

        // Multiple lines rejected.
        assert!(parse_sha256_file(&format!("{hex}  {name}\n{hex}  {name}\n"), name).is_err());
        // Wrong filename rejected.
        assert!(parse_sha256_file(&format!("{hex}  other.AppImage\n"), name).is_err());
        // Bad hex rejected.
        assert!(parse_sha256_file(&format!("zzzz  {name}\n"), name).is_err());
    }

    #[test]
    fn appimage_atomic_swap_security_and_happy_path() {
        let root = scratch("swap");
        let app_dir = root.join("Applications");
        std::fs::create_dir_all(&app_dir).unwrap();
        std::fs::set_permissions(&app_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let euid = unsafe { libc::geteuid() };

        let ai_path = app_dir.join("maprisma-clipboard-0.3.0-x86_64.AppImage");
        std::fs::write(&ai_path, b"OLD_BINARY").unwrap();
        std::fs::set_permissions(&ai_path, std::fs::Permissions::from_mode(0o755)).unwrap();
        let fake_mount_dir = PathBuf::from(format!("/tmp/.mount_maprisma_test_{}", unique_suffix()));
        std::fs::create_dir_all(&fake_mount_dir).unwrap();
        let fake_mount_exe = fake_mount_dir.join("usr/bin/maprisma-clipboard");

        // 1. Happy path swap.
        let new_bytes = b"NEW_APPIMAGE_PAYLOAD_V031";
        let expected = sha256_of(new_bytes);
        let mut stages = Vec::new();
        atomic_swap_appimage(
            &ai_path,
            Some(&fake_mount_dir),
            Some(&fake_mount_exe),
            Some("maprisma-clipboard"),
            euid,
            &expected,
            |f, _| {
                f.write_all(new_bytes).unwrap();
                Ok(sha256_of(new_bytes))
            },
            |p| stages.push(p),
            || {},
        )
        .unwrap();
        assert_eq!(std::fs::read(&ai_path).unwrap(), new_bytes);
        assert_eq!(
            std::fs::metadata(&ai_path).unwrap().permissions().mode() & 0o777,
            0o755
        );
        assert!(stages.contains(&Progress::Verifying));
        assert!(stages.contains(&Progress::Installing));

        // 2. SHA-256 mismatch leaves original untouched and cleans up staged file.
        let bad_expected = sha256_of(b"DIFFERENT");
        let err = atomic_swap_appimage(
            &ai_path,
            Some(&fake_mount_dir),
            Some(&fake_mount_exe),
            Some("maprisma-clipboard"),
            euid,
            &bad_expected,
            |f, _| {
                f.write_all(b"CORRUPT").unwrap();
                Ok(sha256_of(b"CORRUPT"))
            },
            |_| {},
            || {},
        )
        .unwrap_err();
        assert_eq!(err.code, "checksum-mismatch");
        assert_eq!(std::fs::read(&ai_path).unwrap(), new_bytes);
        // No leftover .update-* file.
        let leftovers: Vec<_> = std::fs::read_dir(&app_dir)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains(".update-"))
            .collect();
        assert!(leftovers.is_empty(), "staged temp file must be unlinked on error");

        // 3. Symlink target refused.
        let link_path = app_dir.join("maprisma-clipboard-symlink.AppImage");
        symlink(&ai_path, &link_path).unwrap();
        let err = atomic_swap_appimage(
            &link_path,
            Some(&fake_mount_dir),
            Some(&fake_mount_exe),
            Some("maprisma-clipboard"),
            euid,
            &expected,
            |f, _| {
                f.write_all(new_bytes).unwrap();
                Ok(expected)
            },
            |_| {},
            || {},
        )
        .unwrap_err();
        assert_eq!(err.code, "appimage-not-canonical");

        // 4. World-writable parent dir refused.
        let bad_dir = root.join("world_writable");
        std::fs::create_dir_all(&bad_dir).unwrap();
        std::fs::set_permissions(&bad_dir, std::fs::Permissions::from_mode(0o777)).unwrap();
        let ww_ai = bad_dir.join("maprisma-clipboard-0.3.0.AppImage");
        std::fs::write(&ww_ai, b"OLD").unwrap();
        let err = atomic_swap_appimage(
            &ww_ai,
            Some(&fake_mount_dir),
            Some(&fake_mount_exe),
            Some("maprisma-clipboard"),
            euid,
            &expected,
            |f, _| {
                f.write_all(new_bytes).unwrap();
                Ok(expected)
            },
            |_| {},
            || {},
        )
        .unwrap_err();
        assert_eq!(err.code, "appimage-parent-unsafe");

        // 5. Concurrent inode swap aborts before renameat.
        let raced_ai = app_dir.join("maprisma-clipboard-raced.AppImage");
        std::fs::write(&raced_ai, b"BEFORE_RACE").unwrap();
        let err = atomic_swap_appimage(
            &raced_ai,
            Some(&fake_mount_dir),
            Some(&fake_mount_exe),
            Some("maprisma-clipboard"),
            euid,
            &expected,
            |f, _| {
                f.write_all(new_bytes).unwrap();
                Ok(expected)
            },
            |_| {},
            || {
                // Replace raced_ai with a brand new inode right before swap.
                let replacement = app_dir.join("intruder");
                std::fs::write(&replacement, b"INTRUDER").unwrap();
                std::fs::rename(&replacement, &raced_ai).unwrap();
            },
        )
        .unwrap_err();
        assert_eq!(err.code, "target-changed");
        assert_eq!(std::fs::read(&raced_ai).unwrap(), b"INTRUDER");

        // 6. Wrong asset_prefix or exe outside $APPDIR refused.
        let other_ai = app_dir.join("other-app-1.0.0.AppImage");
        std::fs::write(&other_ai, b"OTHER").unwrap();
        let err = atomic_swap_appimage(
            &other_ai,
            Some(&fake_mount_dir),
            Some(&fake_mount_exe),
            Some("maprisma-clipboard"),
            euid,
            &expected,
            |f, _| {
                f.write_all(new_bytes).unwrap();
                Ok(expected)
            },
            |_| {},
            || {},
        )
        .unwrap_err();
        assert_eq!(err.code, "appimage-prefix-mismatch");

        let err = atomic_swap_appimage(
            &ai_path,
            Some(&fake_mount_dir),
            Some(Path::new("/tmp/.mount_other_app/usr/bin/maprisma-clipboard")),
            Some("maprisma-clipboard"),
            euid,
            &expected,
            |f, _| {
                f.write_all(new_bytes).unwrap();
                Ok(expected)
            },
            |_| {},
            || {},
        )
        .unwrap_err();
        assert_eq!(err.code, "appimage-exe-mismatch");

        let _ = std::fs::remove_dir_all(&fake_mount_dir);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn install_mode_and_loop_guard() {
        let root = scratch("mode");
        let euid = unsafe { libc::geteuid() };

        // Dev build via MAPRISMA_DEV=1.
        let dev_env = InstallEnv {
            dev_env: true,
            appimage: None,
            appdir: None,
            exe: Some(PathBuf::from("/usr/bin/maprisma-clipboard")),
            euid,
            home: Some(root.clone()),
        };
        assert_eq!(detect_install_mode_with(&TEST_APP, &dev_env), InstallMode::Dev);

        // Dev build via target/ path.
        let target_env = InstallEnv {
            dev_env: false,
            appimage: None,
            appdir: None,
            exe: Some(root.join("target/debug/maprisma-clipboard")),
            euid,
            home: Some(root.clone()),
        };
        assert_eq!(detect_install_mode_with(&TEST_APP, &target_env), InstallMode::Dev);

        // System install under /usr.
        let sys_env = InstallEnv {
            dev_env: false,
            appimage: None,
            appdir: None,
            exe: Some(PathBuf::from("/usr/bin/maprisma-clipboard")),
            euid,
            home: Some(root.clone()),
        };
        assert_eq!(detect_install_mode_with(&TEST_APP, &sys_env), InstallMode::System);

        // User tarball under ~/.local/bin, even when $HOME has a dotfiles `.git` directory!
        std::fs::create_dir_all(root.join(".git")).unwrap();
        let local_bin = root.join(".local/bin");
        std::fs::create_dir_all(&local_bin).unwrap();
        let local_exe = local_bin.join("maprisma-clipboard");
        std::fs::write(&local_exe, b"bin").unwrap();
        let tar_env = InstallEnv {
            dev_env: false,
            appimage: None,
            appdir: None,
            exe: Some(local_exe.clone()),
            euid,
            home: Some(root.clone()),
        };
        assert_eq!(detect_install_mode_with(&TEST_APP, &tar_env), InstallMode::UserTarball);

        // M1: Inherited $APPIMAGE from another launcher AppImage must be ignored and fall through
        // to UserTarball / System detection rather than returning Unknown or AppImage!
        let apps_dir = root.join("Applications");
        std::fs::create_dir_all(&apps_dir).unwrap();
        std::fs::set_permissions(&apps_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let other_ai = apps_dir.join("some-launcher-1.0.0-x86_64.AppImage");
        std::fs::write(&other_ai, b"launcher").unwrap();
        let fake_mount_dir = PathBuf::from(format!("/tmp/.mount_launcher_{}", unique_suffix()));
        std::fs::create_dir_all(&fake_mount_dir).unwrap();

        let inherited_tar = InstallEnv {
            dev_env: false,
            appimage: Some(other_ai.clone()),
            appdir: Some(fake_mount_dir.clone()),
            exe: Some(local_exe.clone()),
            euid,
            home: Some(root.clone()),
        };
        assert_eq!(
            detect_install_mode_with(&TEST_APP, &inherited_tar),
            InstallMode::UserTarball
        );

        let inherited_sys = InstallEnv {
            dev_env: false,
            appimage: Some(other_ai.clone()),
            appdir: Some(fake_mount_dir.clone()),
            exe: Some(PathBuf::from("/usr/bin/maprisma-clipboard")),
            euid,
            home: Some(root.clone()),
        };
        assert_eq!(
            detect_install_mode_with(&TEST_APP, &inherited_sys),
            InstallMode::System
        );

        // Matching $APPIMAGE + $APPDIR + exe inside $APPDIR => InstallMode::AppImage.
        let own_ai = apps_dir.join("maprisma-clipboard-0.3.0-x86_64.AppImage");
        std::fs::write(&own_ai, b"own").unwrap();
        let own_env = InstallEnv {
            dev_env: false,
            appimage: Some(own_ai),
            appdir: Some(fake_mount_dir.clone()),
            exe: Some(fake_mount_dir.join("usr/bin/maprisma-clipboard")),
            euid,
            home: Some(root.clone()),
        };
        assert_eq!(
            detect_install_mode_with(&TEST_APP, &own_env),
            InstallMode::AppImage
        );
        let _ = std::fs::remove_dir_all(&fake_mount_dir);

        // Startup loop guard (M2+M3): wrong MAPRISMA_UPDATE_JOB is ignored.
        let paths = UpdatePaths {
            config_dir: root.join("config/maprisma"),
            cache_dir: root.join("cache/maprisma/updates"),
        };
        let mut init_cache = AppCache {
            latest: Some("0.3.1".into()),
            ..Default::default()
        };
        save_app_cache(&TEST_APP, &paths, &init_cache).unwrap();

        assert!(!apply_startup_loop_guard_with(
            &TEST_APP,
            &paths,
            Some("0.3.0"),
            Some("com.maprisma.OtherApp"),
            1_700_000_000,
        ));
        assert!(!apply_startup_loop_guard_with(
            &TEST_APP,
            &paths,
            Some("0.3.0"),
            None,
            1_700_000_000,
        ));
        assert!(load_app_cache(&TEST_APP, &paths).last_attempt.is_none());

        // Matching MAPRISMA_UPDATE_JOB == app.id records failed:not-applied on 2 launches
        // and degrades Action::UpdateNow -> OpenReleasePage.
        assert!(apply_startup_loop_guard_with(
            &TEST_APP,
            &paths,
            Some("0.3.0"),
            Some(TEST_APP.id),
            1_700_000_000,
        ));
        assert!(apply_startup_loop_guard_with(
            &TEST_APP,
            &paths,
            Some("0.3.0"),
            Some(TEST_APP.id),
            1_700_000_100,
        ));
        let cache = load_app_cache(&TEST_APP, &paths);
        let la = cache.last_attempt.as_ref().unwrap();
        assert_eq!(la.version, "0.3.1");
        assert_eq!(la.result, "failed:not-applied");
        assert_eq!(la.count, 2);

        let rel = Release {
            version: "0.3.1".into(),
            release_url: "https://github.com/maprisma/clipboard/releases/tag/v0.3.1".into(),
            assets: Vec::new(),
        };
        let act = decide_action(
            &TEST_APP,
            InstallMode::AppImage,
            Some(&rel),
            None,
            &Compat::default(),
            cache.last_attempt.as_ref(),
            false,
        );
        assert_eq!(act, Action::OpenReleasePage);

        // pending_from in <id>.json provides loop protection for tray/applet restarts without env vars.
        init_cache.pending_from = Some("0.3.0".into());
        init_cache.last_attempt = Some(LastAttempt {
            version: "0.3.1".into(),
            result: "ok".into(),
            at: format_utc(1_700_000_150),
            count: 1,
        });
        save_app_cache(&TEST_APP, &paths, &init_cache).unwrap();
        assert!(apply_startup_loop_guard_with(
            &TEST_APP,
            &paths,
            None,
            None,
            1_700_000_200,
        ));
        let after_tray_fail = load_app_cache(&TEST_APP, &paths);
        assert!(after_tray_fail.pending_from.is_none());
        let la_tray = after_tray_fail.last_attempt.as_ref().unwrap();
        assert_eq!(la_tray.result, "failed:not-applied");
        assert_eq!(la_tray.count, 1);

        // Success branch (mirroring Dart): upgraded app records ok (count 1) and clears stale latest/skipped.
        let upgraded_app = UpdateApp::new(
            "com.maprisma.Clipboard",
            Some("maprisma/clipboard"),
            "maprisma-clipboard",
            "0.3.1",
        );
        let pre_ok = AppCache {
            latest: Some("0.3.1".into()),
            release_url: Some("https://github.com/maprisma/clipboard/releases/tag/v0.3.1".into()),
            skipped: Some("0.3.1".into()),
            pending_from: Some("0.3.0".into()),
            ..Default::default()
        };
        save_app_cache(&upgraded_app, &paths, &pre_ok).unwrap();
        assert!(!apply_startup_loop_guard_with(
            &upgraded_app,
            &paths,
            Some("0.3.0"),
            Some(upgraded_app.id),
            1_700_000_300,
        ));
        let post_ok = load_app_cache(&upgraded_app, &paths);
        assert!(post_ok.pending_from.is_none());
        assert!(post_ok.latest.is_none());
        assert!(post_ok.release_url.is_none());
        assert!(post_ok.skipped.is_none());
        let ok_la = post_ok.last_attempt.as_ref().unwrap();
        assert_eq!(ok_la.version, "0.3.1");
        assert_eq!(ok_la.result, "ok");
        assert_eq!(ok_la.count, 1);

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn releases_php_and_github_parsing() {
        let php = json!({
            "ok": true,
            "repos": {
                "maprisma/clipboard": {
                    "version": "v0.3.1",
                    "releaseUrl": "https://github.com/maprisma/clipboard/releases/tag/v0.3.1",
                    "assets": [
                        {
                            "name": "maprisma-clipboard-0.3.1-x86_64.AppImage",
                            "size": 123456,
                            "url": "https://github.com/maprisma/clipboard/releases/download/v0.3.1/maprisma-clipboard-0.3.1-x86_64.AppImage",
                            "sha256": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
                        }
                    ]
                }
            }
        });
        let rel = parse_release_from_releases_php(&php, "maprisma/clipboard").unwrap();
        assert_eq!(rel.version, "0.3.1");
        assert_eq!(rel.assets.len(), 1);
        assert_eq!(rel.assets[0].size, 123456);
        assert!(rel.assets[0].sha256.is_some());

        let gh_pre = json!({
            "tag_name": "v0.3.2-rc1",
            "prerelease": true,
            "html_url": "https://github.com/maprisma/clipboard/releases/tag/v0.3.2-rc1",
            "assets": []
        });
        assert!(parse_release_from_github(&gh_pre, "maprisma/clipboard").is_none());
    }

    #[test]
    fn single_flight_lock_relaunch_tray_backoff_and_open_url_validation() {
        let root = scratch("misc");
        let lock_path = root.join("cache/app.lock");
        let l1 = FileLock::try_exclusive(&lock_path).unwrap();
        assert!(l1.is_some());
        let l2 = FileLock::try_exclusive(&lock_path).unwrap();
        assert!(l2.is_none(), "second lock must see EWOULDBLOCK");
        drop(l1);
        // A process spawned by a parallel test holds a copy of the descriptor between its fork
        // and exec (`O_CLOEXEC` closes it only at exec), so the lock may linger for a moment.
        let deadline = Instant::now() + Duration::from_secs(2);
        let l3 = loop {
            let l = FileLock::try_exclusive(&lock_path).unwrap();
            if l.is_some() || Instant::now() >= deadline {
                break l;
            }
            std::thread::sleep(Duration::from_millis(5));
        };
        assert!(l3.is_some());
        drop(l3);

        // Tray relaunch is a no-op (panel restarts applet).
        let tray_restart = Restart {
            app_id: TEST_APP.id.into(),
            exe: PathBuf::from("/nonexistent/appimage"),
            old_version: "0.3.0".into(),
            new_version: "0.3.1".into(),
            is_tray: true,
        };
        assert!(relaunch(&tray_restart).is_ok());

        // open_url rejects disallowed hosts and schemes before spawning.
        assert!(open_url("http://maprisma.com").is_err());
        assert!(open_url("https://evil.example/x").is_err());

        // 429 Retry-After & X-RateLimit-Reset backoff parsing.
        let now = 1_700_000_000;
        let r1 = HttpResponse {
            status: 429,
            url_effective: "https://api.github.com/repos/maprisma/clipboard/releases/latest".into(),
            etag: None,
            retry_after: Some("180".into()),
            ratelimit_reset: None,
        };
        assert_eq!(parse_backoff_until(&r1, now), now + 180);

        let r2 = HttpResponse {
            status: 403,
            url_effective: "https://api.github.com/repos/maprisma/clipboard/releases/latest".into(),
            etag: None,
            retry_after: None,
            ratelimit_reset: Some((now + 900).to_string()),
        };
        assert_eq!(parse_backoff_until(&r2, now), now + 900);

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn h1_github_url_pinning_and_no_php_only_fallback() {
        let repo = "maprisma/clipboard";
        let ver = "0.3.1";
        let name = "maprisma-clipboard-0.3.1-x86_64.AppImage";
        let sha_name = "maprisma-clipboard-0.3.1-x86_64.AppImage.sha256";

        // Allowed pinned GitHub release URLs (case-insensitive repo match + API asset id).
        assert!(is_pinned_github_asset_url(
            "https://github.com/maprisma/clipboard/releases/download/v0.3.1/maprisma-clipboard-0.3.1-x86_64.AppImage",
            repo,
            ver,
            name,
        ));
        assert!(is_pinned_github_asset_url(
            "https://github.com/Maprisma/Clipboard/releases/download/v0.3.1/maprisma-clipboard-0.3.1-x86_64.AppImage.sha256",
            repo,
            ver,
            sha_name,
        ));
        assert!(is_pinned_github_asset_url(
            "https://api.github.com/repos/maprisma/clipboard/releases/assets/123456789",
            repo,
            ver,
            name,
        ));
        assert!(is_pinned_github_asset_url(
            "https://api.github.com/repos/Maprisma/Clipboard/releases/assets/987654321",
            repo,
            ver,
            sha_name,
        ));

        // Attacker repo on github.com or wrong host/version/name/query rejected.
        assert!(!is_pinned_github_asset_url(
            "https://github.com/attacker/clipboard/releases/download/v0.3.1/maprisma-clipboard-0.3.1-x86_64.AppImage",
            repo,
            ver,
            name,
        ));
        assert!(!is_pinned_github_asset_url(
            "https://api.github.com/repos/attacker/clipboard/releases/assets/12345",
            repo,
            ver,
            name,
        ));
        assert!(!is_pinned_github_asset_url(
            "https://github.com/maprisma/clipboard/releases/download/v0.3.2/maprisma-clipboard-0.3.1-x86_64.AppImage",
            repo,
            ver,
            name,
        ));
        assert!(!is_pinned_github_asset_url(
            "https://github.com/maprisma/clipboard/releases/download/v0.3.1/maprisma-clipboard-0.3.1-x86_64.AppImage?evil=1",
            repo,
            ver,
            name,
        ));
        assert!(!is_pinned_github_asset_url(
            "https://maprisma.com/downloads/maprisma-clipboard-0.3.1-x86_64.AppImage",
            repo,
            ver,
            name,
        ));
        assert!(!is_pinned_github_asset_url(
            "https://api.github.com/repos/maprisma/clipboard/releases/assets/abc",
            repo,
            ver,
            name,
        ));

        // Never fall back to releases.php alone when GitHub returns no release.
        let php_rel = Release {
            version: "0.3.1".into(),
            release_url: "https://github.com/maprisma/clipboard/releases/tag/v0.3.1".into(),
            assets: vec![ReleaseAsset {
                name: name.into(),
                size: 100,
                url: "https://github.com/attacker/x/releases/download/v0.3.1/evil.AppImage".into(),
                sha256: None,
            }],
        };
        let err = select_verified_update_release(Some(php_rel.clone()), None).unwrap_err();
        assert_eq!(err.code, "no-release");

        // Even if GitHub release has empty assets, never substitute releases.php assets.
        let gh_empty = Release {
            version: "0.3.1".into(),
            release_url: "https://github.com/maprisma/clipboard/releases/tag/v0.3.1".into(),
            assets: Vec::new(),
        };
        let selected = select_verified_update_release(Some(php_rel.clone()), Some(gh_empty)).unwrap();
        assert!(selected.assets.is_empty());

        // Version mismatch between releases.php and GitHub is rejected.
        let gh_other = Release {
            version: "0.3.2".into(),
            release_url: "https://github.com/maprisma/clipboard/releases/tag/v0.3.2".into(),
            assets: Vec::new(),
        };
        let err = select_verified_update_release(Some(php_rel), Some(gh_other)).unwrap_err();
        assert_eq!(err.code, "version-mismatch");
    }

    #[test]
    fn sanitized_child_env_strips_appimage_and_appdir_entries() {
        let input = vec![
            (OsString::from("HOME"), OsString::from("/home/uwe")),
            (OsString::from("APPIMAGE"), OsString::from("/home/uwe/Applications/app.AppImage")),
            (OsString::from("APPDIR"), OsString::from("/tmp/.mount_abc123")),
            (OsString::from("ARGV0"), OsString::from("app")),
            (OsString::from("OWD"), OsString::from("/home/uwe")),
            (OsString::from("MAPRISMA_UPDATED_FROM"), OsString::from("0.3.0")),
            (OsString::from("MAPRISMA_UPDATE_JOB"), OsString::from("com.maprisma.Clipboard")),
            (
                OsString::from("LD_LIBRARY_PATH"),
                OsString::from("/tmp/.mount_abc123/usr/lib:/usr/local/lib"),
            ),
            (
                OsString::from("PATH"),
                OsString::from("/tmp/.mount_abc123/usr/bin:/usr/bin:/bin"),
            ),
            (
                OsString::from("XDG_DATA_DIRS"),
                OsString::from("/tmp/.mount_abc123/usr/share:/usr/share"),
            ),
            (
                OsString::from("GSETTINGS_SCHEMA_DIR"),
                OsString::from("/tmp/.mount_abc123/usr/share/glib-2.0/schemas"),
            ),
            (
                OsString::from("GDK_PIXBUF_MODULE_FILE"),
                OsString::from("/tmp/.mount_abc123/usr/lib/gdk-pixbuf-2.0/loaders.cache"),
            ),
            (
                OsString::from("QT_PLUGIN_PATH"),
                OsString::from("/tmp/.mount_abc123/usr/plugins:/usr/lib/qt6/plugins"),
            ),
        ];

        let cleaned: BTreeMap<String, String> = sanitized_child_env_from(input)
            .into_iter()
            .map(|(k, v)| (k.to_string_lossy().into_owned(), v.to_string_lossy().into_owned()))
            .collect();

        assert_eq!(cleaned.get("HOME").map(String::as_str), Some("/home/uwe"));
        assert!(!cleaned.contains_key("APPIMAGE"));
        assert!(!cleaned.contains_key("APPDIR"));
        assert!(!cleaned.contains_key("ARGV0"));
        assert!(!cleaned.contains_key("OWD"));
        assert!(!cleaned.contains_key("MAPRISMA_UPDATED_FROM"));
        assert!(!cleaned.contains_key("MAPRISMA_UPDATE_JOB"));
        assert_eq!(cleaned.get("LD_LIBRARY_PATH").map(String::as_str), Some("/usr/local/lib"));
        assert_eq!(cleaned.get("PATH").map(String::as_str), Some("/usr/bin:/bin"));
        assert_eq!(cleaned.get("XDG_DATA_DIRS").map(String::as_str), Some("/usr/share"));
        assert!(!cleaned.contains_key("GSETTINGS_SCHEMA_DIR"));
        assert!(!cleaned.contains_key("GDK_PIXBUF_MODULE_FILE"));
        assert_eq!(
            cleaned.get("QT_PLUGIN_PATH").map(String::as_str),
            Some("/usr/lib/qt6/plugins")
        );
    }

    #[test]
    fn shared_feed_1mib_limit_compact_write_and_future_timestamp() {
        let root = scratch("feed");
        let feed_path = root.join("cache/_releases.json");

        // Create a payload > 256 KiB (previous local limit) and < 1 MiB (new shared feed limit).
        let big_str = "x".repeat(300 * 1024);
        let body = json!({ "ok": true, "blob": big_str });
        let now = 1_700_000_000;
        write_shared_feed(&feed_path, now, Some("\"etag1\""), &body).unwrap();

        // Compact write has no pretty-print indentation newlines inside the JSON body.
        let raw_bytes = std::fs::read(&feed_path).unwrap();
        assert!(raw_bytes.len() > MAX_LOCAL_JSON_BYTES);
        assert!(raw_bytes.len() < MAX_SHARED_FEED_BYTES);
        let line_count = raw_bytes.iter().filter(|&&b| b == b'\n').count();
        assert_eq!(line_count, 1, "shared feed should be written compactly");

        // Must read back successfully under the 1 MiB shared feed cap.
        let loaded = read_shared_feed(&feed_path).expect("300 KiB shared feed must load");
        assert_eq!(loaded.fetched_at, now);
        assert_eq!(loaded.etag.as_deref(), Some("\"etag1\""));

        // Oversized (> 1 MiB) is rejected.
        std::fs::write(&feed_path, vec![b' '; MAX_SHARED_FEED_BYTES + 16]).unwrap();
        assert!(read_shared_feed(&feed_path).is_none());

        // Freshness rejects future timestamps.
        assert!(is_shared_feed_fresh(now - 10, now));
        assert!(is_shared_feed_fresh(now, now));
        assert!(!is_shared_feed_fresh(now - SHARED_CACHE_TTL_SECS, now));
        assert!(!is_shared_feed_fresh(now + 60, now));

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn low_fixes_status_skipped_preserve_cache_which_and_lock_timeout() {
        let root = scratch("low");

        // 1. Binary/sidecar downloads reject 304/403/429; JSON feeds allow them.
        assert!(validate_http_status(200, true, false).is_ok());
        assert!(validate_http_status(304, true, false).is_err());
        assert_eq!(validate_http_status(403, false, false).unwrap_err().code, "rate-limited");
        assert_eq!(validate_http_status(429, false, false).unwrap_err().code, "rate-limited");
        assert!(validate_http_status(304, true, true).is_ok());
        assert!(validate_http_status(403, false, true).is_ok());
        assert!(validate_http_status(429, false, true).is_ok());

        // 2. Failed check preserves cached latest/assets instead of wiping them out.
        let mut cache = AppCache {
            latest: Some("0.3.1".into()),
            release_url: Some("https://github.com/maprisma/clipboard/releases/tag/v0.3.1".into()),
            assets: vec![ReleaseAsset {
                name: "maprisma-clipboard-0.3.1-x86_64.AppImage".into(),
                size: 42,
                url: "https://github.com/maprisma/clipboard/releases/download/v0.3.1/maprisma-clipboard-0.3.1-x86_64.AppImage".into(),
                sha256: None,
            }],
            ..Default::default()
        };
        let preserved = merge_check_release(&TEST_APP, &mut cache, None).unwrap();
        assert_eq!(preserved.version, "0.3.1");
        assert_eq!(preserved.assets.len(), 1);
        assert_eq!(cache.latest.as_deref(), Some("0.3.1"));
        assert_eq!(cache.assets.len(), 1);

        // Definitive check with no newer release clears cached latest.
        assert!(merge_check_release(&TEST_APP, &mut cache, Some(None)).is_none());
        assert!(cache.latest.is_none());
        assert!(cache.assets.is_empty());

        // 3. Skipped version honored in has_update and decide_action.
        let rel = Release {
            version: "0.3.1".into(),
            release_url: "https://github.com/maprisma/clipboard/releases/tag/v0.3.1".into(),
            assets: Vec::new(),
        };
        assert_eq!(
            decide_action(
                &TEST_APP,
                InstallMode::AppImage,
                Some(&rel),
                Some("0.3.1"),
                &Compat::default(),
                None,
                false,
            ),
            Action::None
        );
        // Compat UpdateNeeded overrides skipped so broken apps still offer update.
        let compat_needed = Compat {
            state: CompatState::UpdateNeeded,
            ..Default::default()
        };
        assert_eq!(
            decide_action(
                &TEST_APP,
                InstallMode::AppImage,
                Some(&rel),
                Some("0.3.1"),
                &compat_needed,
                None,
                false,
            ),
            Action::UpdateNow
        );

        // 4. which_in_path_with ignores empty/relative PATH entries and non-executable files.
        let abs_bin_dir = root.join("bin");
        std::fs::create_dir_all(&abs_bin_dir).unwrap();
        let non_exec = abs_bin_dir.join("mytool");
        std::fs::write(&non_exec, b"#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&non_exec, std::fs::Permissions::from_mode(0o644)).unwrap();

        let rel_path = OsString::from(format!(":.:relative/dir:{}", abs_bin_dir.display()));
        assert!(which_in_path_with("mytool", Some(&rel_path), None).is_none());

        std::fs::set_permissions(&non_exec, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            which_in_path_with("mytool", Some(&rel_path), None),
            Some(non_exec)
        );
        // Relative PATH alone never matches even if file exists in cwd.
        assert!(which_in_path_with("Cargo.toml", Some(OsStr::new(".:")), None).is_none());

        // 5. FileLock::exclusive_with_timeout times out promptly when contended.
        let lock_path = root.join("cache/contended.lock");
        let held = FileLock::try_exclusive(&lock_path).unwrap().unwrap();
        let start = Instant::now();
        let err = FileLock::exclusive_with_timeout(&lock_path, Duration::from_millis(80))
            .err()
            .expect("contended lock must time out");
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert!(start.elapsed() < Duration::from_secs(2));
        drop(held);
        assert!(FileLock::exclusive_with_timeout(&lock_path, Duration::from_millis(80)).is_ok());

        // 6. format_local_hm produces YYYY-MM-DD HH:MM.
        let hm = format_local_hm(1_700_000_000);
        assert_eq!(hm.len(), 16);
        assert_eq!(&hm[4..5], "-");
        assert_eq!(&hm[10..11], " ");
        assert_eq!(&hm[13..14], ":");

        let _ = std::fs::remove_dir_all(root);
    }
}
