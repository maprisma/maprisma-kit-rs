//! The desktop's look for libcosmic windows: colours, fonts, text scale, and corner radius,
//! outside COSMIC too.
//!
//! - COSMIC: libcosmic's own theme (COSMIC Settings), nothing to do here.
//! - Hyprland: Maprisma Shell's colour scheme, written by Maprisma Theme
//!   (`$XDG_STATE_HOME/maprisma-shell/scheme.json`, Material names, hex without `'#'`), and
//!   Hyprland's `decoration:rounding` for the corners.
//! - KDE: Plasma's colour scheme (`~/.config/kdeglobals`), corners 8.
//! - anything else: libcosmic's theme as it loads.
//!
//! Fonts (Maprisma Theme's Font & effects sets them on all three): the interface family for all
//! text, the monospace one for code, logs and commands ([`mono_font`]). COSMIC: libcosmic's own
//! (`CosmicTk`). KDE: `kdeglobals` `[General] font` / `fixed`. Hyprland and others: `gsettings`
//! `font-name` / `monospace-font-name` (the Pango size dropped). Outside COSMIC the families go
//! into libcosmic's in-memory toolkit config (never its files), so `text::body`, the headings and
//! `cosmic::font::*` follow; [`keep_fonts`] at the top of `view` / `view_window` puts them back
//! after libcosmic re-reads `CosmicTk` (it does at start and on every change of COSMIC's config).
//!
//! Desktop detection is shared via [`crate::desktop`] and re-exported here for convenience.

use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

pub use crate::desktop::{
    Desktop, SessionHints, desktop, desktop_from, desktop_in, hyprland_socket_in, session_desktop,
};

const CMD_TIMEOUT: Duration = Duration::from_secs(2);
const HYPRCTL_MAX_BYTES: usize = 64 * 1024;
const GSETTINGS_MAX_BYTES: usize = 4 * 1024;

/// The desktop's colours as RGB; a missing one keeps libcosmic's.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Palette {
    pub accent: Option<[u8; 3]>,
    pub background: Option<[u8; 3]>,
    pub foreground: Option<[u8; 3]>,
    pub red: Option<[u8; 3]>,
    pub yellow: Option<[u8; 3]>,
    pub green: Option<[u8; 3]>,
}

impl Palette {
    pub fn is_empty(&self) -> bool {
        self.accent.is_none() && self.background.is_none() && self.foreground.is_none()
    }

    /// Dark when the background is (dark when unknown).
    pub fn is_dark(&self) -> bool {
        self.background.map(|c| luminance(c) < 0.5).unwrap_or(true)
    }
}

fn luminance([r, g, b]: [u8; 3]) -> f32 {
    (0.2126 * r as f32 + 0.7152 * g as f32 + 0.0722 * b as f32) / 255.0
}

/// Reads a small regular file safely: opens with `O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC`, checks
/// `fstat` (`File::metadata`) on the opened descriptor, and reads at most `max` bytes.
fn read_small(path: &Path, max: u64) -> Option<String> {
    read_small_with(path, max, libc::O_NOFOLLOW)
}

/// [`read_small`] with extra open `flags` (`O_NOFOLLOW`, or none to follow links); the
/// non-blocking open, regular-file check and size cap always apply.
fn read_small_with(path: &Path, max: u64, flags: libc::c_int) -> Option<String> {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(flags | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
        .ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > max {
        return None;
    }
    // Sized from `fstat` (the file may still grow by a little; `take` bounds it).
    let mut buf = Vec::with_capacity(meta.len().saturating_add(1) as usize);
    file.take(max.saturating_add(1)).read_to_end(&mut buf).ok()?;
    if buf.len() as u64 > max {
        return None;
    }
    Some(String::from_utf8_lossy(&buf).into_owned())
}

fn home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default()
}

fn xdg(var: &str, fallback: &str) -> PathBuf {
    match std::env::var_os(var).map(PathBuf::from) {
        Some(p) if p.is_absolute() => p,
        _ => home().join(fallback),
    }
}

fn hex(value: &serde_json::Value) -> Option<[u8; 3]> {
    let s = value.as_str()?.trim_start_matches('#');
    if s.len() != 6 || !s.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let v = u32::from_str_radix(s, 16).ok()?;
    Some([(v >> 16) as u8, (v >> 8) as u8, v as u8])
}

/// Maprisma Shell's `scheme.json` (as Maprisma Manager reads it).
pub fn shell_palette(text: &str) -> Palette {
    let Ok(data) = serde_json::from_str::<serde_json::Value>(text) else {
        return Palette::default();
    };
    let colours = &data["colours"];
    let c = |key: &str| hex(&colours[key]);
    Palette {
        accent: c("primary"),
        background: c("surface").or_else(|| c("background")),
        foreground: c("onSurface"),
        red: c("error").or_else(|| c("red")),
        yellow: c("yellow"),
        green: c("green"),
    }
}

/// The `kdeglobals` keys Maprisma reads, as `(group, key)`.
const KDE_KEYS: [(&str, &str); 10] = [
    ("General", "AccentColor"),
    ("Colors:View", "DecorationFocus"),
    ("Colors:Selection", "BackgroundNormal"),
    ("Colors:Window", "BackgroundNormal"),
    ("Colors:Window", "ForegroundNormal"),
    ("Colors:View", "ForegroundNegative"),
    ("Colors:View", "ForegroundNeutral"),
    ("Colors:View", "ForegroundPositive"),
    ("General", "font"),
    ("General", "fixed"),
];

/// The values of `keys` in INI `text`, all in one pass over the text (the last one of a key wins,
/// as before).
fn ini_many<'t, const N: usize>(text: &'t str, keys: &[(&str, &str); N]) -> [Option<&'t str>; N] {
    let mut found = [None; N];
    let mut current: Option<&str> = None;
    for line in text.lines().map(str::trim) {
        if line.starts_with('[') && line.ends_with(']') {
            current = Some(&line[1..line.len() - 1]);
            continue;
        }
        let Some(group) = current else {
            continue;
        };
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let k = k.trim();
        for (slot, (g, key)) in found.iter_mut().zip(keys.iter()) {
            if *g == group && *key == k {
                *slot = Some(v.trim());
            }
        }
    }
    found
}

fn kde_color(value: Option<&str>) -> Option<[u8; 3]> {
    let mut parts = [0u8; 4];
    let mut count = 0;
    for v in value?.split(',') {
        if count == 4 {
            return None;
        }
        parts[count] = v.trim().parse::<u8>().ok()?;
        count += 1;
    }
    (count == 3 || count == 4).then_some([parts[0], parts[1], parts[2]])
}

/// Plasma's palette and `(interface, fixed)` font families from `kdeglobals`, parsed in one pass
/// (what [`kde_palette`] and [`kde_fonts`] give, together).
pub fn kde_look(text: &str) -> (Palette, FontPair) {
    let [accent, focus, selection, bg, fg, negative, neutral, positive, font, fixed] =
        ini_many(text, &KDE_KEYS);
    let palette = Palette {
        accent: kde_color(accent)
            .or_else(|| kde_color(focus))
            .or_else(|| kde_color(selection)),
        background: kde_color(bg),
        foreground: kde_color(fg),
        red: kde_color(negative),
        yellow: kde_color(neutral),
        green: kde_color(positive),
    };
    let family = |v: Option<&str>| v.and_then(|v| v.split(',').next().map(str::to_string));
    (palette, (family(font), family(fixed)))
}

/// Plasma's `kdeglobals` (as Maprisma Manager reads it).
pub fn kde_palette(text: &str) -> Palette {
    kde_look(text).0
}

/// The desktop's palette, `None` on COSMIC (libcosmic has it) and where nothing is known.
pub fn read_palette(desktop: Desktop) -> Option<Palette> {
    let palette = match desktop {
        Desktop::Hyprland => shell_palette(&read_small(
            &xdg("XDG_STATE_HOME", ".local/state").join("maprisma-shell/scheme.json"),
            256 * 1024,
        )?),
        Desktop::Kde => kde_palette(&read_small(
            &xdg("XDG_CONFIG_HOME", ".config").join("kdeglobals"),
            1024 * 1024,
        )?),
        Desktop::Cosmic | Desktop::Gnome | Desktop::Other => return None,
    };
    (!palette.is_empty()).then_some(palette)
}

/// The windows' corner radius where libcosmic doesn't know it: Hyprland's rounding, KDE's 8.
pub fn read_window_radius(desktop: Desktop) -> Option<f32> {
    match desktop {
        Desktop::Hyprland => hyprland_rounding_socket().or_else(|| {
            let stdout = crate::cmd::run_bounded(
                "hyprctl",
                &["-j", "getoption", "decoration:rounding"],
                CMD_TIMEOUT,
                HYPRCTL_MAX_BYTES,
            )?;
            parse_rounding(&stdout)
        }),
        Desktop::Kde => Some(8.0),
        Desktop::Cosmic | Desktop::Gnome | Desktop::Other => None,
    }
}

/// `getoption decoration:rounding` JSON (`{"int": 10, ...}`) as a radius, `0..=64` only.
fn parse_rounding(json: &[u8]) -> Option<f32> {
    let v: serde_json::Value = serde_json::from_slice(json).ok()?;
    v["int"]
        .as_i64()
        .filter(|r| (0..=64).contains(r))
        .map(|r| r as f32)
}

/// Hyprland's rounding straight from its request socket (what `hyprctl` does, without a process);
/// `None` when the socket isn't there or the answer is unusable (then `hyprctl` is asked).
fn hyprland_rounding_socket() -> Option<f32> {
    use std::io::Write;
    use std::os::unix::net::UnixStream;
    let runtime = std::env::var_os("XDG_RUNTIME_DIR")?;
    let signature = std::env::var("HYPRLAND_INSTANCE_SIGNATURE").ok()?;
    let runtime = Path::new(&runtime);
    if !runtime.is_absolute() || !crate::desktop::hyprland_socket_in(runtime, &signature) {
        return None;
    }
    let path = runtime.join("hypr").join(&signature).join(".socket.sock");
    let mut stream = UnixStream::connect(path).ok()?;
    stream.set_read_timeout(Some(CMD_TIMEOUT)).ok()?;
    stream.set_write_timeout(Some(CMD_TIMEOUT)).ok()?;
    stream.write_all(b"j/getoption decoration:rounding").ok()?;
    let mut buf = Vec::new();
    stream
        .take(HYPRCTL_MAX_BYTES as u64 + 1)
        .read_to_end(&mut buf)
        .ok()?;
    if buf.len() > HYPRCTL_MAX_BYTES {
        return None;
    }
    parse_rounding(&buf)
}

/// The desktop's `(interface, monospace)` font families; each `None` where libcosmic's is right
/// (COSMIC) or nothing is known.
pub type FontPair = (Option<String>, Option<String>);

/// A Pango font description without its size: `"Noto Sans  10"` → `"Noto Sans"`, `"Hack, 10.5"` →
/// `"Hack"` (as Maprisma Manager's `pangoFamily`).
pub fn pango_family(font: &str) -> String {
    let font = font.trim();
    let number = font.trim_end_matches(|c: char| c.is_ascii_digit() || c == '.');
    let size = &font[number.len()..];
    let is_size = !size.is_empty()
        && size.split('.').count() <= 2
        && size
            .split('.')
            .all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()));
    if !is_size || !number.ends_with(char::is_whitespace) {
        return font.to_string();
    }
    let rest = number.trim_end();
    rest.strip_suffix(',').unwrap_or(rest).trim().to_string()
}

/// A family from `gsettings get` output (`"'Noto Sans  10'\n"`); `None` when it isn't a quoted string.
pub fn gsettings_family(out: &str) -> Option<String> {
    let out = out.trim();
    let inner = out.strip_prefix('\'')?.strip_suffix('\'')?;
    Some(pango_family(inner))
}

/// Plasma's interface and fixed families from `kdeglobals` (the first comma field of
/// `[General] font` / `fixed`).
pub fn kde_fonts(text: &str) -> FontPair {
    kde_look(text).1
}

fn clean_family(family: Option<String>) -> Option<String> {
    let family = family?.trim().to_string();
    (!family.is_empty()
        && family.chars().count() <= 100
        && !family.chars().any(char::is_control))
    .then_some(family)
}

/// The desktop's fonts from `kdeglobals` (KDE) or `gsettings(key)` (the raw output of `gsettings
/// get org.gnome.desktop.interface <key>`, Hyprland and others); none on COSMIC.
pub fn fonts_in(
    desktop: Desktop,
    kdeglobals: &Path,
    gsettings: impl Fn(&str) -> Option<String>,
) -> FontPair {
    let (ui, mono) = match desktop {
        Desktop::Cosmic => return (None, None),
        Desktop::Kde => read_small(kdeglobals, 1024 * 1024)
            .map(|t| kde_fonts(&t))
            .unwrap_or_default(),
        Desktop::Hyprland | Desktop::Gnome | Desktop::Other => {
            let family = |key: &str| gsettings(key).as_deref().and_then(gsettings_family);
            (family("font-name"), family("monospace-font-name"))
        }
    };
    (clean_family(ui), clean_family(mono))
}

fn gsettings(key: &str) -> Option<String> {
    let stdout = crate::cmd::run_bounded(
        "gsettings",
        &["get", "org.gnome.desktop.interface", key],
        CMD_TIMEOUT,
        GSETTINGS_MAX_BYTES,
    )?;
    Some(String::from_utf8_lossy(&stdout).into_owned())
}

/// The running desktop's `(interface, monospace)` font families, read now; `(None, None)` on
/// COSMIC (libcosmic reads `CosmicTk` itself) and in unit tests.
pub fn desktop_fonts() -> FontPair {
    if cfg!(test) {
        return (None, None);
    }
    fonts_in(
        desktop(),
        &xdg("XDG_CONFIG_HOME", ".config").join("kdeglobals"),
        gsettings,
    )
}

/// A family name for `iced::font::Family::Name` (kept for the process, each name once).
fn static_family(family: &str) -> &'static str {
    static NAMES: std::sync::Mutex<std::collections::BTreeSet<&'static str>> =
        std::sync::Mutex::new(std::collections::BTreeSet::new());
    let mut names = NAMES.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(name) = names.get(family) {
        return name;
    }
    let name: &'static str = family.to_string().leak();
    names.insert(name);
    name
}

/// `base` in `family` (weight, stretch and style stay `base`'s); `base` itself without one.
pub fn font_in(family: Option<&str>, base: cosmic::font::Font) -> cosmic::font::Font {
    match family {
        Some(f) => cosmic::font::Font {
            family: cosmic::iced::font::Family::Name(static_family(f)),
            ..base
        },
        None => base,
    }
}

/// The interface font for `cosmic::app::Settings::default_font`: the desktop's family outside
/// COSMIC, libcosmic's otherwise.
pub fn default_font() -> cosmic::font::Font {
    keep_fonts();
    with_state(|s| font_in(s.fonts.0.as_deref(), cosmic::font::default()))
}

/// The monospace font for code, logs and commands: the desktop's family outside COSMIC,
/// libcosmic's (`cosmic::font::mono()`) otherwise.
pub fn mono_font() -> cosmic::font::Font {
    with_state(|s| font_in(s.fonts.1.as_deref(), cosmic::font::mono()))
}

/// The desktop's families into libcosmic's in-memory toolkit config (outside COSMIC, where they
/// are known); nothing is written to disk. Cheap when they are in already: called at start and at
/// the top of every `view` / `view_window`.
pub fn keep_fonts() {
    // Compare in place under the read locks; clone the families only when they must go in.
    let wanted = with_state(|s| {
        let (ui, mono) = (&s.fonts.0, &s.fonts.1);
        if ui.is_none() && mono.is_none() {
            return None;
        }
        let differs = |tk: &cosmic::config::CosmicTk| {
            ui.as_ref().is_some_and(|f| tk.interface_font.family != *f)
                || mono.as_ref().is_some_and(|f| tk.monospace_font.family != *f)
        };
        cosmic::config::COSMIC_TK
            .read()
            .map(|tk| differs(&tk))
            .unwrap_or(false)
            .then(|| (ui.clone(), mono.clone()))
    });
    let Some((ui, mono)) = wanted else {
        return;
    };
    if let Ok(mut tk) = cosmic::config::COSMIC_TK.write() {
        if let Some(f) = ui {
            tk.interface_font.family = f;
        }
        if let Some(f) = mono {
            tk.monospace_font.family = f;
        }
    }
}

fn srgb([r, g, b]: [u8; 3]) -> cosmic::cosmic_theme::palette::Srgb {
    cosmic::cosmic_theme::palette::Srgb::new(r as f32 / 255.0, g as f32 / 255.0, b as f32 / 255.0)
}

pub(crate) fn corner_radii_for_radius(radius: f32) -> cosmic::cosmic_theme::CornerRadii {
    let radius = radius.max(0.0);
    let control = radius.min(8.0);
    let small = radius.min(4.0);
    let pill = if radius > 0.0 { 999.0 } else { 0.0 };
    cosmic::cosmic_theme::CornerRadii {
        radius_0: [0.0; 4],
        radius_xs: [small; 4],
        radius_s: [control; 4],
        radius_m: [radius; 4],
        radius_l: [radius; 4],
        radius_xl: [pill; 4],
    }
}

/// A libcosmic theme in these colours (libcosmic derives the containers, text and states).
pub fn theme_from(palette: &Palette, radius: Option<f32>) -> cosmic::Theme {
    use cosmic::cosmic_theme::{ThemeBuilder, palette::Srgba};
    let mut builder = if palette.is_dark() {
        ThemeBuilder::dark()
    } else {
        ThemeBuilder::light()
    };
    if let Some(c) = palette.accent {
        builder = builder.accent(srgb(c));
    }
    if let Some(c) = palette.background {
        let c = srgb(c);
        builder = builder.bg_color(Srgba::new(c.red, c.green, c.blue, 1.0));
    }
    if let Some(c) = palette.foreground {
        builder = builder.text_tint(srgb(c));
    }
    if let Some(c) = palette.green {
        builder = builder.success(srgb(c));
    }
    if let Some(c) = palette.yellow {
        builder = builder.warning(srgb(c));
    }
    if let Some(c) = palette.red {
        builder = builder.destructive(srgb(c));
    }
    if let Some(r) = radius {
        builder = builder.corner_radii(corner_radii_for_radius(r));
    }
    let mut theme = cosmic::Theme::dark();
    theme.theme_type = cosmic::theme::ThemeType::Custom(Arc::new(builder.build()));
    theme
}

/// How often [`refresh`] looks at the desktop (cheap `stat` calls only, see [`is_refresh_due`]).
const CHECK_EVERY: Duration = Duration::from_secs(5);
/// Hyprland's rounding is asked at most this often (no file tells when it changes).
const RADIUS_EVERY: Duration = Duration::from_secs(30);
/// A file whose stamp looks unchanged is read again after this long anyway (coarse timestamps).
const SAFETY_EVERY: Duration = Duration::from_secs(60);

/// What tells one version of a file from the next: device, inode (an atomic replace), size and
/// modification / change times (nanoseconds). `None` stamps a missing file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileStamp {
    dev: u64,
    ino: u64,
    len: u64,
    mtime: (i64, i64),
    ctime: (i64, i64),
}

/// The stamp of `path` itself (a colour file is read without following a link, so a link is
/// stamped as such).
fn file_stamp(path: &Path) -> Option<FileStamp> {
    stamp_of(std::fs::symlink_metadata(path).ok()?)
}

/// The stamp of what `path` points to (dconf's database may be linked from a dotfile setup;
/// dconf replaces the target, never the link).
fn target_stamp(path: &Path) -> Option<FileStamp> {
    stamp_of(std::fs::metadata(path).ok()?)
}

fn stamp_of(m: std::fs::Metadata) -> Option<FileStamp> {
    use std::os::unix::fs::MetadataExt;
    Some(FileStamp {
        dev: m.dev(),
        ino: m.ino(),
        len: m.len(),
        mtime: (m.mtime(), m.mtime_nsec()),
        ctime: (m.ctime(), m.ctime_nsec()),
    })
}

/// When a source was last read and the stamp of its file then.
#[derive(Debug, Clone, Copy, Default)]
struct Probe {
    stamp: Option<FileStamp>,
    read_at: Option<Instant>,
}

impl Probe {
    /// Read again: never read, the file's stamp changed, or `safety` passed since the last read.
    fn due(&self, stamp: Option<FileStamp>, now: Instant, safety: Duration) -> bool {
        match self.read_at {
            None => true,
            Some(at) => stamp != self.stamp || now.saturating_duration_since(at) >= safety,
        }
    }

    fn read(stamp: Option<FileStamp>, now: Instant) -> Self {
        Self {
            stamp,
            read_at: Some(now),
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct Probes {
    /// The colour file (`scheme.json` on Hyprland, `kdeglobals` on KDE; KDE's fonts too).
    colour: Probe,
    /// The dconf database: GTK's text size everywhere, the fonts on Hyprland and others.
    dconf: Probe,
    radius_at: Option<Instant>,
}

/// Where a refresh reads from (the live desktop, or files and fakes in tests).
struct Sources<'a> {
    colour_file: Option<PathBuf>,
    dconf_db: PathBuf,
    /// Raw `gsettings get org.gnome.desktop.interface <key>` output.
    gsettings: &'a dyn Fn(&str) -> Option<String>,
    radius: &'a dyn Fn() -> Option<f32>,
    /// Whether to take the fonts (not in unit tests, where libcosmic's stay).
    fonts: bool,
    /// `MAPRISMA_TEXT_SCALE` (off-screen checks set the text size without touching the desktop).
    scale_override: Option<f32>,
}

/// The colour file for `desktop`, if it has one.
fn colour_file(desktop: Desktop) -> Option<PathBuf> {
    match desktop {
        Desktop::Hyprland => {
            Some(xdg("XDG_STATE_HOME", ".local/state").join("maprisma-shell/scheme.json"))
        }
        Desktop::Kde => Some(xdg("XDG_CONFIG_HOME", ".config").join("kdeglobals")),
        Desktop::Cosmic | Desktop::Gnome | Desktop::Other => None,
    }
}

/// The file GSettings keeps the user's values in (`$XDG_CONFIG_HOME/dconf/user`): dconf
/// replaces it on every change of a key, so its stamp tells when `gsettings` is worth asking.
/// Resolved once per process (the environment doesn't change).
fn dconf_db() -> PathBuf {
    static DB: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    DB.get_or_init(|| {
        let backend = std::env::var("GSETTINGS_BACKEND").ok();
        let profile = std::env::var("DCONF_PROFILE").ok();
        gsettings_db_in(
            &xdg("XDG_CONFIG_HOME", ".config"),
            backend.as_deref(),
            profile.as_deref(),
            read_profile,
        )
    })
    .clone()
}

/// A dconf profile file (small; links followed, as on NixOS or in dotfile setups).
fn read_profile(path: &Path) -> Option<String> {
    read_small_with(path, 64 * 1024, 0)
}

/// [`dconf_db`] for `config` (`$XDG_CONFIG_HOME`), `GSETTINGS_BACKEND` and `DCONF_PROFILE`:
/// the keyfile backend's `glib-2.0/settings/keyfile`; with a profile, its `user-db:NAME` when
/// NAME is a plain file name; else `dconf/user` (anything else — memory backend, odd profiles —
/// falls back to the 60 s safety re-read).
fn gsettings_db_in(
    config: &Path,
    backend: Option<&str>,
    profile: Option<&str>,
    read: impl Fn(&Path) -> Option<String>,
) -> PathBuf {
    if backend == Some("keyfile") {
        return config.join("glib-2.0/settings/keyfile");
    }
    let user_db = profile
        .filter(|p| !p.is_empty())
        .and_then(|p| {
            let path = if p.starts_with('/') {
                PathBuf::from(p)
            } else if !p.contains('/') {
                Path::new("/etc/dconf/profile").join(p)
            } else {
                return None;
            };
            read(&path)
        })
        .and_then(|text| {
            text.lines()
                .find_map(|l| l.trim().strip_prefix("user-db:").map(|n| n.trim().to_string()))
        })
        .filter(|n| {
            !n.is_empty() && n != "." && n != ".." && !n.contains('/') && !n.contains('\0')
        });
    config.join("dconf").join(user_db.as_deref().unwrap_or("user"))
}

fn live_gsettings(key: &str) -> Option<String> {
    if cfg!(test) { None } else { gsettings(key) }
}

/// What one refresh read; each part `None` when it wasn't due.
#[derive(Debug, Default, Clone)]
struct Sample {
    /// The colour file's stamp, its palette, and (KDE) its fonts.
    colour: Option<(Option<FileStamp>, Option<Palette>, Option<FontPair>)>,
    /// The dconf database's stamp, the text scale, and (Hyprland and others) the fonts.
    dconf: Option<(Option<FileStamp>, f32, Option<FontPair>)>,
    radius: Option<Option<f32>>,
}

/// Reads what is due for `desktop` given the last reads in `probes`: a colour file only when its
/// stamp changed, `gsettings` only when dconf's database did (or after [`SAFETY_EVERY`]),
/// Hyprland's rounding every [`RADIUS_EVERY`].
fn sample(desktop: Desktop, probes: &Probes, src: &Sources<'_>, now: Instant) -> Sample {
    let mut out = Sample::default();

    let colour_stamp = src.colour_file.as_deref().and_then(file_stamp);
    if probes.colour.due(colour_stamp, now, SAFETY_EVERY) {
        let text = src.colour_file.as_deref().and_then(|path| {
            let max = if desktop == Desktop::Kde { 1024 * 1024 } else { 256 * 1024 };
            read_small(path, max)
        });
        let (palette, fonts) = match (desktop, text) {
            (Desktop::Kde, Some(t)) => {
                let (p, (ui, mono)) = kde_look(&t);
                (p, Some((clean_family(ui), clean_family(mono))))
            }
            (Desktop::Kde, None) => (Palette::default(), Some((None, None))),
            (Desktop::Hyprland, Some(t)) => (shell_palette(&t), None),
            _ => (Palette::default(), None),
        };
        let fonts = fonts.filter(|_| src.fonts);
        out.colour = Some((colour_stamp, (!palette.is_empty()).then_some(palette), fonts));
    }

    let dconf_stamp = target_stamp(&src.dconf_db);
    if probes.dconf.due(dconf_stamp, now, SAFETY_EVERY) {
        let scale = match src.scale_override {
            Some(scale) => scale,
            None => (src.gsettings)("text-scaling-factor").map_or(1.0, |s| parse_text_scale(&s)),
        };
        let fonts = match desktop {
            Desktop::Hyprland | Desktop::Gnome | Desktop::Other if src.fonts => {
                let family = |key: &str| (src.gsettings)(key).as_deref().and_then(gsettings_family);
                Some((
                    clean_family(family("font-name")),
                    clean_family(family("monospace-font-name")),
                ))
            }
            Desktop::Cosmic if src.fonts => Some((None, None)),
            _ => None,
        };
        out.dconf = Some((dconf_stamp, scale, fonts));
    }

    if probes
        .radius_at
        .is_none_or(|at| now.saturating_duration_since(at) >= RADIUS_EVERY)
    {
        out.radius = Some((src.radius)());
    }
    out
}

/// [`sample`] of the running desktop and its live sources.
fn live_sample(probes: &Probes, now: Instant) -> Sample {
    let d = desktop();
    let radius = move || read_window_radius(d);
    let src = Sources {
        colour_file: colour_file(d),
        dconf_db: dconf_db(),
        gsettings: &live_gsettings,
        radius: &radius,
        fonts: !cfg!(test),
        scale_override: if cfg!(test) {
            Some(1.0)
        } else {
            std::env::var("MAPRISMA_TEXT_SCALE").ok().map(|v| parse_text_scale(&v))
        },
    };
    sample(d, probes, &src, now)
}

struct State {
    palette: Option<Palette>,
    radius: Option<f32>,
    fonts: FontPair,
    /// When [`refresh`] last looked (see [`is_refresh_due`]).
    read: Instant,
    probes: Probes,
    /// The desktop's text size as a factor (see [`text_scale`]).
    scale: f32,
    /// Cached libcosmic theme built from `(palette, radius)` (rebuilt only when they change).
    cached_theme: Option<cosmic::Theme>,
}

impl State {
    /// Takes `s` in; `(changed, fonts_changed)`. The theme is not touched.
    fn apply(&mut self, s: Sample, now: Instant) -> (bool, bool) {
        let (mut changed, mut fonts_changed) = (false, false);
        self.read = now;
        if let Some((stamp, palette, fonts)) = s.colour {
            self.probes.colour = Probe::read(stamp, now);
            changed |= self.palette != palette;
            self.palette = palette;
            if let Some(fonts) = fonts {
                fonts_changed |= self.fonts != fonts;
                self.fonts = fonts;
            }
        }
        if let Some((stamp, scale, fonts)) = s.dconf {
            self.probes.dconf = Probe::read(stamp, now);
            changed |= self.scale != scale;
            self.scale = scale;
            if let Some(fonts) = fonts {
                fonts_changed |= self.fonts != fonts;
                self.fonts = fonts;
            }
        }
        if let Some(radius) = s.radius {
            self.probes.radius_at = Some(now);
            changed |= self.radius != radius;
            self.radius = radius;
        }
        (changed, fonts_changed)
    }
}

static STATE: RwLock<Option<State>> = RwLock::new(None);

/// Clears cached global desktop-look state. Intended for isolating unit tests.
#[doc(hidden)]
pub fn reset_for_tests() {
    let mut state = STATE.write().unwrap_or_else(|e| e.into_inner());
    *state = None;
}

/// Reads the desktop's look again now (everything, whatever the stamps say); `true` when it
/// changed.
pub fn reload() -> bool {
    let now = Instant::now();
    let sample = live_sample(&Probes::default(), now);
    let mut fresh = State {
        palette: None,
        radius: None,
        fonts: (None, None),
        read: now,
        probes: Probes::default(),
        scale: 1.0,
        cached_theme: None,
    };
    fresh.apply(sample, now);

    // Reuse the previous theme when its inputs are the same, so theme_from runs lock-free.
    let reused_theme = {
        let guard = STATE.read().unwrap_or_else(|e| e.into_inner());
        guard.as_ref().and_then(|s| {
            (s.palette == fresh.palette && s.radius == fresh.radius)
                .then(|| s.cached_theme.clone())
                .flatten()
        })
    };
    fresh.cached_theme = match (&fresh.palette, reused_theme) {
        (Some(_), Some(cached)) => Some(cached),
        (Some(p), None) => Some(theme_from(p, fresh.radius)),
        (None, _) => None,
    };

    let changed = {
        let mut state = STATE.write().unwrap_or_else(|e| e.into_inner());
        let changed = state.as_ref().is_none_or(|s| {
            s.palette != fresh.palette
                || s.radius != fresh.radius
                || s.fonts != fresh.fonts
                || s.scale != fresh.scale
        });
        *state = Some(fresh);
        changed
    };
    keep_fonts();
    changed
}

/// Cheaply reports whether [`refresh`] is due (never spawns processes or reads files).
pub fn is_refresh_due() -> bool {
    let guard = STATE.read().unwrap_or_else(|e| e.into_inner());
    guard
        .as_ref()
        .map(|s| s.read.elapsed() >= CHECK_EVERY)
        .unwrap_or(true)
}

/// [`reload`] for a periodic tick (where the app re-reads its settings); `true` when something
/// changed. Cheap: every 5 s it `stat`s the colour file and dconf's database and reads only what
/// changed (`gsettings` only when dconf's database did, or once a minute); Hyprland's rounding
/// every 30 s. It still does blocking I/O on the calling thread, so apps should prefer
/// [`refresh_task`] / [`refresh_async`], which run it on a background thread.
pub fn refresh() -> bool {
    // Snapshot the probes under a short read lock so all I/O, subprocesses, and `theme_from`
    // happen outside any lock.
    let snapshot = {
        let guard = STATE.read().unwrap_or_else(|e| e.into_inner());
        guard
            .as_ref()
            .map(|s| (s.read.elapsed() >= CHECK_EVERY, s.probes, s.palette.clone(), s.radius))
    };
    let Some((due, probes, prev_palette, prev_radius)) = snapshot else {
        return reload();
    };
    if !due {
        return false;
    }

    let now = Instant::now();
    let sample = live_sample(&probes, now);

    // Prebuild the theme lock-free when its inputs change.
    let target_palette = sample
        .colour
        .as_ref()
        .map_or(prev_palette.as_ref(), |(_, p, _)| p.as_ref());
    let target_radius = sample.radius.unwrap_or(prev_radius);
    let prebuilt = (target_palette != prev_palette.as_ref() || target_radius != prev_radius)
        .then(|| {
            (
                target_palette.cloned(),
                target_radius,
                target_palette.map(|p| theme_from(p, target_radius)),
            )
        });

    let (changed, fonts_changed) = {
        let mut guard = STATE.write().unwrap_or_else(|e| e.into_inner());
        let Some(state) = guard.as_mut() else {
            drop(guard);
            return reload();
        };
        let before = (state.palette.clone(), state.radius);
        let result = state.apply(sample, now);
        if (state.palette.clone(), state.radius) != before {
            state.cached_theme = match prebuilt {
                Some((p, r, built)) if p == state.palette && r == state.radius => built,
                // Another refresh got in between (rare): build it here.
                _ => state.palette.as_ref().map(|p| theme_from(p, state.radius)),
            };
        }
        result
    };

    if fonts_changed {
        keep_fonts();
    }
    changed || fonts_changed
}

/// A refresh on a background thread is running (see [`refresh_task`]).
static REFRESHING: AtomicBool = AtomicBool::new(false);

/// Clears [`REFRESHING`] when the background refresh ends (also when it panics).
struct RefreshingGuard;

impl Drop for RefreshingGuard {
    fn drop(&mut self) {
        REFRESHING.store(false, Ordering::Release);
    }
}

/// [`refresh`] on a dedicated background thread, so the UI thread never waits for a file or
/// a process. Resolves to `true` when the look changed; `false` at once when another background
/// refresh is still running. Use it with `cosmic::Task::perform`, or use [`refresh_task`].
pub fn refresh_async() -> impl std::future::Future<Output = bool> + Send + 'static {
    let receiver = if REFRESHING
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_ok()
    {
        let (sender, receiver) = cosmic::iced::futures::channel::oneshot::channel();
        let spawned = std::thread::Builder::new()
            .name("maprisma-look".into())
            .spawn(move || {
                let changed = {
                    let _guard = RefreshingGuard;
                    refresh()
                };
                let _ = sender.send(changed);
            });
        if spawned.is_err() {
            REFRESHING.store(false, Ordering::Release);
        }
        spawned.ok().map(|_| receiver)
    } else {
        None
    };
    async move {
        match receiver {
            Some(r) => r.await.unwrap_or(false),
            None => false,
        }
    }
}

/// A task for the app's periodic tick that runs [`refresh`] off the UI thread when it is due
/// ([`is_refresh_due`]) and no other background refresh is running; then `done(changed)` comes
/// back as a message. `Task::none()` when nothing is due. Works with the app's
/// `cosmic::app::Task<Message>` directly (`Message: Into<cosmic::Action<Message>>`).
pub fn refresh_task<M, Y>(done: impl FnOnce(bool) -> M + Send + 'static) -> cosmic::Task<Y>
where
    M: Into<Y> + Send + 'static,
    Y: Send + 'static,
{
    if !is_refresh_due() || REFRESHING.load(Ordering::Acquire) {
        return cosmic::Task::none();
    }
    let refresh = refresh_async();
    cosmic::task::future(async move { done(refresh.await) })
}

fn with_state<T>(f: impl FnOnce(&State) -> T) -> T {
    let needs_init = STATE.read().unwrap_or_else(|e| e.into_inner()).is_none();
    if needs_init {
        reload();
    }
    let guard = STATE.read().unwrap_or_else(|e| e.into_inner());
    if let Some(state) = guard.as_ref() {
        return f(state);
    }
    drop(guard);
    reload();
    let guard = STATE.read().unwrap_or_else(|e| e.into_inner());
    f(guard
        .as_ref()
        .expect("look state initialized by reload"))
}

/// GTK's `text-scaling-factor` (`"1.25"`), clamped to `0.5..=3.0`; anything else `1.0`.
pub fn parse_text_scale(value: &str) -> f32 {
    value
        .trim()
        .trim_matches('\'')
        .parse::<f32>()
        .ok()
        .filter(|f| f.is_finite() && *f > 0.0)
        .map_or(1.0, |f| f.clamp(0.5, 3.0))
}

/// How much a Maprisma window zooms to follow the desktop's text size (`corners::set_app_theme`
/// applies it to `--window` windows; applets in the panel keep their size).
pub fn text_scale() -> f32 {
    with_state(|s| s.scale)
}

/// The windows' corner radius, `None` where libcosmic's theme has it.
pub fn window_radius() -> Option<f32> {
    with_state(|s| s.radius)
}

/// The desktop's theme for this window, `None` where libcosmic's own is right (COSMIC).
pub fn theme() -> Option<cosmic::Theme> {
    with_state(|s| s.cached_theme.clone())
}

/// A window's background in the theme's colour (for `--window` mode; an applet popup's container
/// draws its own).
pub fn window_background(theme: &cosmic::Theme) -> cosmic::iced::Background {
    cosmic::iced::Background::Color(theme.cosmic().bg_color().into())
}

/// Maprisma's windows and panel popups stay opaque, also when the COSMIC theme has frosted windows
/// or applets on: libcosmic would draw its see-through background then. Called at the start of
/// every app's `init`.
pub fn solid(core: &mut cosmic::app::Core) {
    core.set_auto_blur(Default::default());
}

#[cfg(test)]
pub(crate) static STATE_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::symlink;

    #[test]
    fn desktops() {
        assert_eq!(desktop_from(None, "Hyprland"), Desktop::Hyprland);
        assert_eq!(desktop_from(None, "COSMIC"), Desktop::Cosmic);
        assert_eq!(desktop_from(None, "KDE"), Desktop::Kde);
        assert_eq!(desktop_from(None, "ubuntu:GNOME"), Desktop::Gnome);
        assert_eq!(desktop_from(Some("kde"), "Hyprland"), Desktop::Kde);
        assert_eq!(desktop_from(Some("bogus"), "COSMIC"), Desktop::Cosmic);
    }

    #[test]
    fn read_small_is_bounded_nofollow_and_nonblocking() {
        let dir = std::env::temp_dir().join(format!("look-read-small-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let ok = dir.join("ok.txt");
        std::fs::write(&ok, "hello").unwrap();
        assert_eq!(read_small(&ok, 5).as_deref(), Some("hello"));
        assert_eq!(read_small(&ok, 4), None, "over size limit must return None");

        let link = dir.join("link.txt");
        symlink(&ok, &link).unwrap();
        assert_eq!(read_small(&link, 64), None, "symlinks must not be followed");

        let fifo = dir.join("fifo");
        let fifo_c = CString::new(fifo.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(fifo_c.as_ptr(), 0o600) }, 0);
        assert_eq!(read_small(&fifo, 64), None, "FIFOs must not block or succeed");

        assert_eq!(read_small(&dir, 64), None, "directories must be rejected");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn shell_scheme() {
        let p = shell_palette(
            r##"{"colours":{"primary":"e78a4e","surface":"231a13","onSurface":"e8d5b7","error":"ea6962","green":"a9b665","yellow":"#d8a657"}}"##,
        );
        assert_eq!(p.accent, Some([0xe7, 0x8a, 0x4e]));
        assert_eq!(p.background, Some([0x23, 0x1a, 0x13]));
        assert_eq!(p.foreground, Some([0xe8, 0xd5, 0xb7]));
        assert_eq!(p.red, Some([0xea, 0x69, 0x62]));
        assert_eq!(p.yellow, Some([0xd8, 0xa6, 0x57]));
        assert!(p.is_dark());
        assert!(shell_palette("not json").is_empty());
        assert!(shell_palette(r#"{"colours":{"primary":"zzzzzz"}}"#).is_empty());
    }

    #[test]
    fn kde_globals() {
        let p = kde_palette(
            "[Colors:Window]\nBackgroundNormal=239,240,241\nForegroundNormal=35,38,41\n\
             [Colors:Selection]\nBackgroundNormal=61,174,233\n[Colors:View]\nForegroundNegative=218,68,83\n",
        );
        assert_eq!(p.accent, Some([61, 174, 233]));
        assert_eq!(p.background, Some([239, 240, 241]));
        assert_eq!(p.red, Some([218, 68, 83]));
        assert!(!p.is_dark());
        let p = kde_palette(
            "[General]\nAccentColor=1,2,3\n[Colors:Selection]\nBackgroundNormal=61,174,233\n",
        );
        assert_eq!(p.accent, Some([1, 2, 3]));
        assert_eq!(
            kde_palette("[Colors:Window]\nBackgroundNormal=300,0,0\n").background,
            None
        );
    }

    #[test]
    fn kdeglobals_in_one_pass() {
        let text = "[General]\nAccentColor=1,2,3\nfont=Inter,10,-1\nfixed=Fira Code,9\n\
                    [Colors:Window]\nBackgroundNormal=239,240,241\nForegroundNormal=35,38,41\n\
                    [Colors:View]\nForegroundNegative=218,68,83\nForegroundNeutral=246,116,0\n\
                    ForegroundPositive=39,174,96,255\n[Colors:Window]\n BackgroundNormal = 10,20,30 \n\
                    [WM]\nfont=Other,10\n";
        let (palette, fonts) = kde_look(text);
        assert_eq!(palette.accent, Some([1, 2, 3]));
        // A key repeated later (also in a repeated group) wins, as before.
        assert_eq!(palette.background, Some([10, 20, 30]));
        assert_eq!(palette.foreground, Some([35, 38, 41]));
        assert_eq!(palette.yellow, Some([246, 116, 0]));
        assert_eq!(palette.green, Some([39, 174, 96]));
        assert_eq!(fonts, (Some("Inter".into()), Some("Fira Code".into())));
        assert_eq!(palette, kde_palette(text));
        assert_eq!(fonts, kde_fonts(text));
        assert_eq!(kde_color(Some("1,2,3,4,5")), None);
        assert_eq!(kde_color(Some("1,2")), None);
        assert_eq!(kde_color(Some("")), None);
        assert_eq!(kde_color(Some(" 1, 2 ,3")), Some([1, 2, 3]));
    }

    struct Fixture {
        dir: PathBuf,
        colour: PathBuf,
        dconf: PathBuf,
    }

    impl Fixture {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("look-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(dir.join("dconf")).unwrap();
            Self {
                colour: dir.join("kdeglobals"),
                dconf: dir.join("dconf/user"),
                dir,
            }
        }

        /// Replaces `path` atomically (as dconf and Maprisma Theme do).
        fn replace(&self, path: &Path, text: &str) {
            let tmp = self.dir.join("tmp");
            std::fs::write(&tmp, text).unwrap();
            std::fs::rename(&tmp, path).unwrap();
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    /// Runs [`sample`] and takes it into `state` (as [`refresh`] does).
    fn step(state: &mut State, d: Desktop, src: &Sources<'_>, now: Instant) -> (Sample, bool) {
        let s = sample(d, &state.probes, src, now);
        let summary = s.clone();
        let (changed, fonts_changed) = state.apply(s, now);
        (summary, changed || fonts_changed)
    }

    fn blank_state(now: Instant) -> State {
        State {
            palette: None,
            radius: None,
            fonts: (None, None),
            read: now,
            probes: Probes::default(),
            scale: 1.0,
            cached_theme: None,
        }
    }

    #[test]
    fn colour_file_read_only_when_its_stamp_changes() {
        let fx = Fixture::new("colour-gate");
        fx.replace(&fx.colour, "[Colors:Window]\nBackgroundNormal=239,240,241\n[General]\nfont=Inter,10\n");
        let radius = || Some(8.0);
        let src = Sources {
            colour_file: Some(fx.colour.clone()),
            dconf_db: fx.dconf.clone(),
            gsettings: &|_| None,
            radius: &radius,
            fonts: true,
            scale_override: None,
        };
        let t0 = Instant::now();
        let mut state = blank_state(t0);
        let (s, changed) = step(&mut state, Desktop::Kde, &src, t0);
        assert!(s.colour.is_some() && changed);
        assert_eq!(state.palette.as_ref().unwrap().background, Some([239, 240, 241]));
        assert_eq!(state.fonts.0.as_deref(), Some("Inter"));

        // Unchanged file: not read again within the safety interval.
        let (s, changed) = step(&mut state, Desktop::Kde, &src, t0 + Duration::from_secs(5));
        assert!(s.colour.is_none(), "unchanged colour file must not be re-read");
        assert!(!changed);

        // Replaced (new inode, other size): read at the next check.
        fx.replace(&fx.colour, "[Colors:Window]\nBackgroundNormal=10,20,30\n[General]\nfont=Noto Sans,10\n");
        let (s, changed) = step(&mut state, Desktop::Kde, &src, t0 + Duration::from_secs(10));
        assert!(s.colour.is_some() && changed);
        assert_eq!(state.palette.as_ref().unwrap().background, Some([10, 20, 30]));
        assert_eq!(state.fonts.0.as_deref(), Some("Noto Sans"));

        // Same content rewritten in place still changes mtime/ctime.
        std::thread::sleep(Duration::from_millis(20));
        std::fs::write(&fx.colour, "[Colors:Window]\nBackgroundNormal=10,20,31\n[General]\nfont=Noto Sans,10\n").unwrap();
        let (s, _) = step(&mut state, Desktop::Kde, &src, t0 + Duration::from_secs(15));
        assert!(s.colour.is_some(), "in-place rewrite must be noticed");

        // After the safety interval it is read anyway.
        let (s, _) = step(&mut state, Desktop::Kde, &src, t0 + Duration::from_secs(20));
        assert!(s.colour.is_none());
        let (s, _) = step(&mut state, Desktop::Kde, &src, t0 + Duration::from_secs(80));
        assert!(s.colour.is_some(), "safety re-read");

        // Removed: the palette goes.
        std::fs::remove_file(&fx.colour).unwrap();
        let (s, changed) = step(&mut state, Desktop::Kde, &src, t0 + Duration::from_secs(85));
        assert!(s.colour.is_some() && changed);
        assert_eq!(state.palette, None);
    }

    #[test]
    fn gsettings_only_when_dconf_changes() {
        let fx = Fixture::new("dconf-gate");
        fx.replace(&fx.dconf, "db-1");
        let calls = std::cell::RefCell::new(Vec::<String>::new());
        let scale = std::cell::Cell::new("1.25");
        let gsettings = |key: &str| {
            calls.borrow_mut().push(key.to_string());
            match key {
                "text-scaling-factor" => Some(format!("{}\n", scale.get())),
                "font-name" => Some("'Noto Sans 10'\n".into()),
                "monospace-font-name" => Some("'Hack 10'\n".into()),
                _ => None,
            }
        };
        let radius = || Some(10.0);
        let src = Sources {
            colour_file: Some(fx.dir.join("scheme.json")),
            dconf_db: fx.dconf.clone(),
            gsettings: &gsettings,
            radius: &radius,
            fonts: true,
            scale_override: None,
        };
        let t0 = Instant::now();
        let mut state = blank_state(t0);
        step(&mut state, Desktop::Hyprland, &src, t0);
        assert_eq!(
            *calls.borrow(),
            ["text-scaling-factor", "font-name", "monospace-font-name"]
        );
        assert_eq!(state.scale, 1.25);
        assert_eq!(state.fonts, (Some("Noto Sans".into()), Some("Hack".into())));
        assert_eq!(state.radius, Some(10.0));

        // Nothing changed: no process for 5 s ticks, until the safety interval.
        for secs in [5, 10, 30, 55] {
            let (s, _) = step(&mut state, Desktop::Hyprland, &src, t0 + Duration::from_secs(secs));
            assert!(s.dconf.is_none(), "{secs}s: dconf unchanged, gsettings must not run");
        }
        assert_eq!(calls.borrow().len(), 3);
        // The radius comes every 30 s (no file tells when it changes).
        assert!(state.probes.radius_at.is_some_and(|at| at > t0));

        // dconf replaced its database: asked again, change seen.
        scale.set("1.5");
        fx.replace(&fx.dconf, "db-2-longer");
        let (s, changed) = step(&mut state, Desktop::Hyprland, &src, t0 + Duration::from_secs(58));
        assert!(s.dconf.is_some() && changed);
        assert_eq!(state.scale, 1.5);
        assert_eq!(calls.borrow().len(), 6);

        // KDE and COSMIC: the text size still comes from gsettings (Maprisma Display sets it
        // everywhere), the fonts don't.
        calls.borrow_mut().clear();
        let mut kde = blank_state(t0);
        step(&mut kde, Desktop::Kde, &src, t0);
        let mut cosmic = blank_state(t0);
        step(&mut cosmic, Desktop::Cosmic, &src, t0);
        assert_eq!(*calls.borrow(), ["text-scaling-factor", "text-scaling-factor"]);
        assert_eq!(kde.scale, 1.5);
        assert_eq!(cosmic.scale, 1.5);

        // No dconf database at all: only the safety interval asks.
        calls.borrow_mut().clear();
        let src = Sources {
            dconf_db: fx.dir.join("missing"),
            ..src
        };
        let mut st = blank_state(t0);
        step(&mut st, Desktop::Cosmic, &src, t0);
        step(&mut st, Desktop::Cosmic, &src, t0 + Duration::from_secs(30));
        assert_eq!(calls.borrow().len(), 1);
        step(&mut st, Desktop::Cosmic, &src, t0 + Duration::from_secs(61));
        assert_eq!(calls.borrow().len(), 2);
    }

    #[test]
    fn dconf_database_behind_a_symlink() {
        // Dotfile setups link `dconf/user` elsewhere; dconf replaces the target, not the link.
        let fx = Fixture::new("dconf-link");
        let real = fx.dir.join("real-user");
        fx.replace(&real, "db-1");
        symlink(&real, &fx.dconf).unwrap();
        let calls = std::cell::Cell::new(0);
        let gsettings = |_: &str| {
            calls.set(calls.get() + 1);
            Some("1.0\n".to_string())
        };
        let src = Sources {
            colour_file: None,
            dconf_db: fx.dconf.clone(),
            gsettings: &gsettings,
            radius: &|| None,
            fonts: false,
            scale_override: None,
        };
        let t0 = Instant::now();
        let mut state = blank_state(t0);
        step(&mut state, Desktop::Kde, &src, t0);
        assert_eq!(calls.get(), 1);
        step(&mut state, Desktop::Kde, &src, t0 + Duration::from_secs(5));
        assert_eq!(calls.get(), 1);
        fx.replace(&real, "db-2-longer");
        step(&mut state, Desktop::Kde, &src, t0 + Duration::from_secs(10));
        assert_eq!(calls.get(), 2, "a change behind the link must be seen");
    }

    #[test]
    fn gsettings_database_per_backend_and_profile() {
        let config = Path::new("/home/u/.config");
        let none = |_: &Path| None;
        assert_eq!(gsettings_db_in(config, None, None, none), config.join("dconf/user"));
        assert_eq!(
            gsettings_db_in(config, Some("keyfile"), None, none),
            config.join("glib-2.0/settings/keyfile")
        );
        assert_eq!(gsettings_db_in(config, Some("dconf"), None, none), config.join("dconf/user"));
        let profile = |p: &Path| {
            (p == Path::new("/etc/dconf/profile/work"))
                .then(|| "# comment\nuser-db:work\nsystem-db:site\n".to_string())
        };
        assert_eq!(
            gsettings_db_in(config, None, Some("work"), profile),
            config.join("dconf/work")
        );
        let odd = |_: &Path| Some("user-db:../../etc/passwd\n".to_string());
        assert_eq!(gsettings_db_in(config, None, Some("x"), odd), config.join("dconf/user"));
        assert_eq!(gsettings_db_in(config, None, Some("missing"), none), config.join("dconf/user"));
        let abs = |p: &Path| (p == Path::new("/opt/p")).then(|| "user-db:mine".to_string());
        assert_eq!(gsettings_db_in(config, None, Some("/opt/p"), abs), config.join("dconf/mine"));
    }

    #[test]
    fn dconf_profile_behind_a_symlink() {
        let fx = Fixture::new("dconf-profile");
        let real = fx.dir.join("profile-real");
        std::fs::write(&real, "user-db:work\nsystem-db:site\n").unwrap();
        let link = fx.dir.join("profile");
        symlink(&real, &link).unwrap();
        assert_eq!(
            gsettings_db_in(Path::new("/c"), None, link.to_str(), read_profile),
            Path::new("/c/dconf/work")
        );
        // Still only small regular files, and never blocking on a FIFO.
        let fifo = fx.dir.join("fifo");
        let fifo_c = CString::new(fifo.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(fifo_c.as_ptr(), 0o600) }, 0);
        assert_eq!(read_profile(&fifo), None);
        let fifo_link = fx.dir.join("fifo-link");
        symlink(&fifo, &fifo_link).unwrap();
        assert_eq!(read_profile(&fifo_link), None);
        assert_eq!(read_profile(&fx.dir), None);
        let big = fx.dir.join("big");
        std::fs::write(&big, vec![b'x'; 64 * 1024 + 1]).unwrap();
        assert_eq!(read_profile(&big), None);
    }

    #[test]
    fn rounding_json() {
        assert_eq!(parse_rounding(br#"{"option":"decoration:rounding","int":10,"set":true}"#), Some(10.0));
        assert_eq!(parse_rounding(br#"{"int":99}"#), None);
        assert_eq!(parse_rounding(b"no"), None);
    }

    #[test]
    fn pango_sizes_dropped() {
        assert_eq!(pango_family("Noto Sans  10"), "Noto Sans");
        assert_eq!(pango_family("Hack, 10.5"), "Hack");
        assert_eq!(pango_family("Cantarell 11"), "Cantarell");
        assert_eq!(pango_family("  JetBrains Mono Bold 12 "), "JetBrains Mono Bold");
        assert_eq!(pango_family("Cantarell"), "Cantarell");
        assert_eq!(pango_family("Font10"), "Font10");
        assert_eq!(pango_family("Source Code Pro 3D"), "Source Code Pro 3D");
        assert_eq!(pango_family("Weird 1.2.3"), "Weird 1.2.3");
        assert_eq!(gsettings_family("'Noto Sans  10'\n"), Some("Noto Sans".into()));
        assert_eq!(gsettings_family("'Hack, 10.5'"), Some("Hack".into()));
        assert_eq!(gsettings_family("No such key \"font-name\""), None);
        assert_eq!(gsettings_family(""), None);
    }

    #[test]
    fn kde_font_families() {
        let text = "[General]\nfixed=Hack,10,-1,5,400,0,0,0,0,0,0,0,0,0,0,1\nfont=Noto Sans,10,-1,5,400,0,0,0,0,0,0,0,0,0,0,1\n\
                    [WM]\nfont=Other,10\n";
        assert_eq!(kde_fonts(text), (Some("Noto Sans".into()), Some("Hack".into())));
        assert_eq!(kde_fonts("[WM]\nfont=Other,10\n"), (None, None));
    }

    #[test]
    fn fonts_per_desktop() {
        let dir = std::env::temp_dir().join(format!("look-fonts-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let kdeglobals = dir.join("kdeglobals");
        std::fs::write(&kdeglobals, "[General]\nfont=Inter,10,-1\nfixed=Fira Code,9\n").unwrap();
        let gtk = |key: &str| match key {
            "font-name" => Some("'Noto Sans  10'\n".to_string()),
            "monospace-font-name" => Some("'Hack, 10.5'\n".to_string()),
            _ => None,
        };
        let asked = std::cell::Cell::new(false);
        let gtk_asked = |key: &str| {
            asked.set(true);
            gtk(key)
        };
        assert_eq!(fonts_in(Desktop::Cosmic, &kdeglobals, gtk_asked), (None, None));
        assert!(!asked.get(), "COSMIC: libcosmic reads its own fonts");
        assert_eq!(
            fonts_in(Desktop::Kde, &kdeglobals, gtk_asked),
            (Some("Inter".into()), Some("Fira Code".into()))
        );
        assert!(!asked.get(), "KDE: kdeglobals, not gsettings");
        assert_eq!(fonts_in(Desktop::Kde, &dir.join("missing"), gtk), (None, None));
        assert_eq!(
            fonts_in(Desktop::Hyprland, &kdeglobals, gtk),
            (Some("Noto Sans".into()), Some("Hack".into()))
        );
        assert_eq!(
            fonts_in(Desktop::Other, &kdeglobals, gtk),
            (Some("Noto Sans".into()), Some("Hack".into()))
        );
        assert_eq!(fonts_in(Desktop::Hyprland, &kdeglobals, |_| None), (None, None));
        assert_eq!(
            fonts_in(Desktop::Hyprland, &kdeglobals, |_| Some("''".into())),
            (None, None)
        );
        std::fs::write(&kdeglobals, "[General]\nfont= ,10\n").unwrap();
        assert_eq!(fonts_in(Desktop::Kde, &kdeglobals, gtk), (None, None));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fonts_take_the_family() {
        let base = cosmic::font::Font {
            weight: cosmic::iced::font::Weight::Bold,
            ..cosmic::font::Font::DEFAULT
        };
        let f = font_in(Some("Inter"), base);
        assert_eq!(f.family, cosmic::iced::font::Family::Name("Inter"));
        assert_eq!(f.weight, cosmic::iced::font::Weight::Bold);
        assert_eq!(font_in(None, base), base);
        assert!(std::ptr::eq(static_family("Inter"), static_family("Inter")));
        // Unit tests know no desktop: libcosmic's fonts stay.
        assert_eq!(desktop_fonts(), (None, None));
    }

    #[test]
    fn theme_takes_the_colours() {
        let p = Palette {
            accent: Some([0xe7, 0x8a, 0x4e]),
            background: Some([0x23, 0x1a, 0x13]),
            ..Default::default()
        };
        let t = theme_from(&p, Some(15.0));
        let bg: cosmic::iced::Color = t.cosmic().bg_color().into();
        assert!(
            (bg.r - 0x23 as f32 / 255.0).abs() < 0.01 && (bg.b - 0x13 as f32 / 255.0).abs() < 0.01
        );
        assert!(t.cosmic().is_dark);
        assert_eq!(t.cosmic().corner_radii.radius_m, [15.0; 4]);
        assert_eq!(t.cosmic().corner_radii.radius_s, [8.0; 4]);
    }

    #[test]
    fn text_scale_is_gtks_factor_within_bounds() {
        assert_eq!(parse_text_scale("1.25\n"), 1.25);
        assert_eq!(parse_text_scale("1.0"), 1.0);
        assert_eq!(parse_text_scale("9"), 3.0);
        assert_eq!(parse_text_scale("0.1"), 0.5);
        assert_eq!(parse_text_scale("nonsense"), 1.0);
        assert_eq!(parse_text_scale("-2"), 1.0);
    }

    #[test]
    fn refresh_off_thread() {
        let _guard = STATE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset_for_tests();
        let caller = std::thread::current().id();
        // The first refresh initialises the state on the background thread.
        let _ = cosmic::iced::futures::executor::block_on(refresh_async());
        assert!(STATE.read().unwrap().is_some());
        assert!(!REFRESHING.load(Ordering::Acquire), "flag cleared after the run");
        assert_eq!(std::thread::current().id(), caller);
        // Not due right after: no change.
        assert!(!cosmic::iced::futures::executor::block_on(refresh_async()));

        // One at a time: while one runs, another resolves to `false` at once.
        REFRESHING.store(true, Ordering::Release);
        assert!(!cosmic::iced::futures::executor::block_on(refresh_async()));
        REFRESHING.store(false, Ordering::Release);

        // Fits an app's `cosmic::app::Task<Message>` as it is.
        #[derive(Debug)]
        enum Message {
            LookRefreshed(#[allow(dead_code)] bool),
        }
        let _task: cosmic::app::Task<Message> = refresh_task(Message::LookRefreshed);
        reset_for_tests();
    }

    #[test]
    fn refresh_due_and_theme_cache() {
        let _guard = STATE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        // Right after reload(), refresh is not due and cached_theme is reused across theme() calls.
        let _ = reload();
        assert!(!is_refresh_due());
        assert!(!refresh());

        let p = Palette {
            accent: Some([0xe7, 0x8a, 0x4e]),
            background: Some([0x23, 0x1a, 0x13]),
            ..Default::default()
        };
        let built = theme_from(&p, None);
        if let Ok(mut guard) = STATE.write()
            && let Some(state) = guard.as_mut()
        {
            state.palette = Some(p);
            state.cached_theme = Some(built);
        }
        let t1 = theme().expect("cached theme");
        let t2 = theme().expect("cached theme");
        assert!(std::ptr::eq(t1.cosmic(), t2.cosmic()), "theme() must reuse cached Arc");
        // Restore test state so other tests see Desktop::Other's None palette.
        reset_for_tests();
        assert!(is_refresh_due());
        let _ = reload();
        assert!(theme().is_none());
    }
}
