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
use std::time::Duration;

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
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
        .ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > max {
        return None;
    }
    let mut buf = Vec::new();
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

fn ini(text: &str, group: &str, key: &str) -> Option<String> {
    let (mut current, mut found) = (None::<&str>, None);
    for line in text.lines().map(str::trim) {
        if line.starts_with('[') && line.ends_with(']') {
            current = Some(&line[1..line.len() - 1]);
        } else if current == Some(group)
            && let Some((k, v)) = line.split_once('=')
            && k.trim() == key
        {
            found = Some(v.trim().to_string());
        }
    }
    found
}

fn kde_color(value: Option<String>) -> Option<[u8; 3]> {
    let parts: Vec<Option<u8>> = value?.split(',').map(|v| v.trim().parse::<u8>().ok()).collect();
    if (parts.len() != 3 && parts.len() != 4) || parts.iter().any(Option::is_none) {
        return None;
    }
    Some([parts[0]?, parts[1]?, parts[2]?])
}

/// Plasma's `kdeglobals` (as Maprisma Manager reads it).
pub fn kde_palette(text: &str) -> Palette {
    let c = |group: &str, key: &str| kde_color(ini(text, group, key));
    Palette {
        accent: c("General", "AccentColor")
            .or_else(|| c("Colors:View", "DecorationFocus"))
            .or_else(|| c("Colors:Selection", "BackgroundNormal")),
        background: c("Colors:Window", "BackgroundNormal"),
        foreground: c("Colors:Window", "ForegroundNormal"),
        red: c("Colors:View", "ForegroundNegative"),
        yellow: c("Colors:View", "ForegroundNeutral"),
        green: c("Colors:View", "ForegroundPositive"),
    }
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
        Desktop::Cosmic | Desktop::Other => return None,
    };
    (!palette.is_empty()).then_some(palette)
}

/// The windows' corner radius where libcosmic doesn't know it: Hyprland's rounding, KDE's 8.
pub fn read_window_radius(desktop: Desktop) -> Option<f32> {
    match desktop {
        Desktop::Hyprland => {
            let stdout = crate::cmd::run_bounded(
                "hyprctl",
                &["-j", "getoption", "decoration:rounding"],
                CMD_TIMEOUT,
                HYPRCTL_MAX_BYTES,
            )?;
            let v: serde_json::Value = serde_json::from_slice(&stdout).ok()?;
            v["int"]
                .as_i64()
                .filter(|r| (0..=64).contains(r))
                .map(|r| r as f32)
        }
        Desktop::Kde => Some(8.0),
        Desktop::Cosmic | Desktop::Other => None,
    }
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
    let family = |key: &str| {
        ini(text, "General", key).and_then(|v| v.split(',').next().map(str::to_string))
    };
    (family("font"), family("fixed"))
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
        Desktop::Hyprland | Desktop::Other => {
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
    let (ui, mono) = with_state(|s| s.fonts.clone());
    if ui.is_none() && mono.is_none() {
        return;
    }
    let differs = |tk: &cosmic::config::CosmicTk| {
        ui.as_ref().is_some_and(|f| tk.interface_font.family != *f)
            || mono.as_ref().is_some_and(|f| tk.monospace_font.family != *f)
    };
    if !cosmic::config::COSMIC_TK
        .read()
        .map(|tk| differs(&tk))
        .unwrap_or(false)
    {
        return;
    }
    if let Ok(mut tk) = cosmic::config::COSMIC_TK.write() {
        if let Some(f) = &ui {
            tk.interface_font.family = f.clone();
        }
        if let Some(f) = &mono {
            tk.monospace_font.family = f.clone();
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

struct State {
    palette: Option<Palette>,
    radius: Option<f32>,
    fonts: FontPair,
    read: std::time::Instant,
    radius_read: std::time::Instant,
    /// The desktop's text size as a factor (see [`text_scale`]).
    scale: f32,
    /// Cached libcosmic theme built from `(palette, radius)` (rebuilt only when they change).
    cached_theme: Option<cosmic::Theme>,
}

static STATE: RwLock<Option<State>> = RwLock::new(None);

/// Clears cached global desktop-look state. Intended for isolating unit tests.
#[doc(hidden)]
pub fn reset_for_tests() {
    let mut state = STATE.write().unwrap_or_else(|e| e.into_inner());
    *state = None;
}

/// Reads the desktop's look again now; `true` when it changed.
pub fn reload() -> bool {
    let d = desktop();
    let now = std::time::Instant::now();
    let palette = read_palette(d);
    let radius = read_window_radius(d);
    let fonts = desktop_fonts();
    let scale = read_text_scale();

    // Snapshot previous theme inputs under a short read lock so theme_from runs lock-free.
    let reused_theme = {
        let guard = STATE.read().unwrap_or_else(|e| e.into_inner());
        guard.as_ref().and_then(|s| {
            (s.palette == palette && s.radius == radius)
                .then(|| s.cached_theme.clone())
                .flatten()
        })
    };
    let cached_theme = match (&palette, reused_theme) {
        (Some(_), Some(cached)) => Some(cached),
        (Some(p), None) => Some(theme_from(p, radius)),
        (None, _) => None,
    };

    let changed = {
        let mut state = STATE.write().unwrap_or_else(|e| e.into_inner());
        let changed = state.as_ref().is_none_or(|s| {
            s.palette != palette || s.radius != radius || s.fonts != fonts || s.scale != scale
        });
        *state = Some(State {
            palette,
            radius,
            fonts,
            read: now,
            radius_read: now,
            scale,
            cached_theme,
        });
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
        .map(|s| s.read.elapsed().as_secs() >= 5)
        .unwrap_or(true)
}

/// [`reload`] for a periodic tick (where the app re-reads its settings): the colour files at most
/// every 5 s, Hyprland's rounding and the fonts (processes) every 30 s; `true` when something
/// changed.
pub fn refresh() -> bool {
    let d = desktop();
    // Snapshot ages and previous theme inputs under a short read lock so all I/O, subprocesses,
    // and `theme_from` construction happen outside any lock.
    let snapshot = {
        let guard = STATE.read().unwrap_or_else(|e| e.into_inner());
        guard.as_ref().map(|s| {
            (
                s.read.elapsed().as_secs() >= 5,
                s.radius_read.elapsed().as_secs() >= 30,
                s.palette.clone(),
                s.radius,
            )
        })
    };
    let Some((due, radius_due, prev_palette, prev_radius)) = snapshot else {
        return reload();
    };
    if !due {
        return false;
    }

    let palette = read_palette(d);
    let scale = read_text_scale();
    let radius_and_fonts = if radius_due {
        Some((read_window_radius(d), desktop_fonts()))
    } else {
        None
    };

    let target_radius = radius_and_fonts
        .as_ref()
        .map(|(r, _)| *r)
        .unwrap_or(prev_radius);
    let mut prebuilt = if palette != prev_palette || target_radius != prev_radius {
        Some((
            target_radius,
            palette.as_ref().map(|p| theme_from(p, target_radius)),
        ))
    } else {
        None
    };

    let (changed, fonts_changed) = loop {
        let mut guard = STATE.write().unwrap_or_else(|e| e.into_inner());
        let Some(state) = guard.as_mut() else {
            drop(guard);
            return reload();
        };
        let effective_radius = radius_and_fonts
            .as_ref()
            .map(|(r, _)| *r)
            .unwrap_or(state.radius);
        let theme_changed = state.palette != palette || state.radius != effective_radius;
        if theme_changed {
            let matches_prebuilt = prebuilt
                .as_ref()
                .is_some_and(|(built_r, _)| *built_r == effective_radius);
            if !matches_prebuilt {
                drop(guard);
                prebuilt = Some((
                    effective_radius,
                    palette.as_ref().map(|p| theme_from(p, effective_radius)),
                ));
                continue;
            }
        }

        let mut changed = theme_changed || state.scale != scale;
        state.palette = palette;
        state.scale = scale;
        state.read = std::time::Instant::now();
        let mut fonts_changed = false;
        if let Some((radius, fonts)) = radius_and_fonts {
            changed |= state.radius != radius;
            fonts_changed = state.fonts != fonts;
            state.radius = radius;
            state.fonts = fonts;
            state.radius_read = state.read;
        }
        if theme_changed && let Some((_, built)) = prebuilt {
            state.cached_theme = built;
        }
        break (changed, fonts_changed);
    };

    if fonts_changed {
        keep_fonts();
    }
    changed || fonts_changed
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

/// The desktop's text size, read with the colours (every 5 s): GTK's `text-scaling-factor`, which
/// Maprisma Display's "Text size" sets on every desktop (GNOME's own setting too). Not in tests.
fn read_text_scale() -> f32 {
    if cfg!(test) {
        return 1.0;
    }
    // Off-screen checks set it without touching the desktop.
    if let Ok(v) = std::env::var("MAPRISMA_TEXT_SCALE") {
        return parse_text_scale(&v);
    }
    gsettings("text-scaling-factor").map_or(1.0, |s| parse_text_scale(&s))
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
        assert_eq!(desktop_from(None, "ubuntu:GNOME"), Desktop::Other);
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
