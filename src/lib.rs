//! Shared desktop integration library for the Maprisma Rust / `libcosmic` app family.
//!
//! Modules are feature-gated so tray binaries and lightweight tools only compile what they need:
//!
//! - [`cmd`] *(always available, std-only)*: Bounded, timed synchronous subprocess execution and
//!   streaming file-output helpers.
//! - [`desktop`] *(always available, std-only)*: Unified desktop environment detection (COSMIC,
//!   Hyprland, KDE, other) and live Hyprland socket validation.
//! - [`look`] (`look`): Desktop colour palettes, interface/monospace fonts, window corner radius,
//!   text scaling, and cached themes.
//! - [`corners`] (`corners`): Settings › Corners presets (`"desktop"`, `"slight"`, `"rounded"`,
//!   `"square"`), cached sizes/themes, and `libcosmic` widget/app theming helpers.
//! - [`window_size`] (`window-size`): Window size clamping, JSON persistence, resize debouncing,
//!   and Hyprland floating window position save/restore.
//! - [`shot`] (`shot`, `shot-ui`): Safe `0700` / `O_NOFOLLOW` / `O_EXCL` / `0600` F12 PNG
//!   screenshot and optional `.txt` note saving, plus optional `libcosmic` shortcut & overlay UI.
//! - [`present`] (`present`): Raises and un-minimizes an already-open Wayland window on Hyprland
//!   or KDE from a tray helper.
//! - [`voice`] (`voice`): Shared `maprisma-voice` discovery, status queries, dictation event
//!   sessions, and perceptual microphone level / 5-bar waveform helpers.
//! - [`skin`] (`skin`, `skin-applet`): The six App Skins (Native, Synthwave, Cozy, Terminal,
//!   Disco, Zen): colours, themes, card/sub-card/pill styles, swatches, applet popups.
//! - [`update`] (`update`): Shared self-update, desktop compatibility ("Update needed"), and
//!   atomic AppImage replacement without `libcosmic` or third-party TLS stacks.
//! - [`update_ui`] (`update-ui`): `libcosmic` header badge, menu, settings section, and progress
//!   view for [`update`].

use std::borrow::Cow;
use std::path::PathBuf;

pub mod cmd;
pub mod desktop;
#[cfg(feature = "corners")]
pub mod corners;
#[cfg(feature = "look")]
pub mod look;
#[cfg(feature = "present")]
pub mod present;
#[cfg(feature = "shot")]
pub mod shot;
#[cfg(feature = "skin")]
pub mod skin;
#[cfg(feature = "update")]
pub mod update;
#[cfg(feature = "update-ui")]
pub mod update_ui;
#[cfg(feature = "voice")]
pub mod voice;
#[cfg(feature = "window-size")]
pub mod window_size;

/// Identity and optional directory overrides for a Maprisma application.
///
/// Passed explicitly to shared helpers (such as [`shot`]) so `maprisma-kit`
/// never hardcodes an application ID, display name, or screenshot folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppInfo {
    /// Reverse-DNS application ID (e.g. `"io.github.ubruckhaus.CosmicMaprismaBluetoothMonitor"`).
    pub id: Cow<'static, str>,
    /// Human-readable application display name used for `~/Pictures/<name>/`.
    pub name: Cow<'static, str>,
    /// Optional explicit filename prefix for screenshots. When `None`, derived from `name`.
    pub file_prefix: Option<Cow<'static, str>>,
    /// Optional override for the base pictures directory instead of XDG `user-dirs.dirs` / `~/Pictures`.
    /// Must be an absolute path; non-absolute overrides are rejected by [`shot::save_picture_for`]
    /// and [`shot::save_note_for`], and ignored by [`shot::pictures_dir_for`].
    pub pictures_dir_override: Option<PathBuf>,
}

impl AppInfo {
    /// Creates an [`AppInfo`] from static string literals (usable in `const` / `static` items).
    pub const fn new(id: &'static str, name: &'static str) -> Self {
        Self {
            id: Cow::Borrowed(id),
            name: Cow::Borrowed(name),
            file_prefix: None,
            pictures_dir_override: None,
        }
    }

    /// Creates an [`AppInfo`] with a static ID, display name, and explicit screenshot filename prefix
    /// (usable in `const` / `static` items).
    pub const fn with_prefix(id: &'static str, name: &'static str, prefix: &'static str) -> Self {
        Self {
            id: Cow::Borrowed(id),
            name: Cow::Borrowed(name),
            file_prefix: Some(Cow::Borrowed(prefix)),
            pictures_dir_override: None,
        }
    }

    /// Creates an [`AppInfo`] from owned strings.
    pub fn from_owned(id: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            id: Cow::Owned(id.into()),
            name: Cow::Owned(name.into()),
            file_prefix: None,
            pictures_dir_override: None,
        }
    }

    /// Sets an explicit filename prefix for screenshots.
    pub fn with_file_prefix(mut self, prefix: impl Into<Cow<'static, str>>) -> Self {
        self.file_prefix = Some(prefix.into());
        self
    }

    /// Overrides the base pictures directory (primarily useful for custom paths or tests).
    pub fn with_pictures_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.pictures_dir_override = Some(dir.into());
        self
    }

    /// Application ID.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Display name, also used as the screenshot subfolder name under Pictures.
    pub fn name(&self) -> &str {
        &self.name
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_info_builders() {
        const STATIC_APP: AppInfo =
            AppInfo::with_prefix("io.github.ubruckhaus.TestApp", "Maprisma Test", "test-app");
        assert_eq!(STATIC_APP.id(), "io.github.ubruckhaus.TestApp");
        assert_eq!(STATIC_APP.name(), "Maprisma Test");
        assert_eq!(STATIC_APP.file_prefix.as_deref(), Some("test-app"));
        assert_eq!(STATIC_APP.pictures_dir_override, None);

        let owned = AppInfo::from_owned("id.owned", "Owned App")
            .with_file_prefix(String::from("owned"))
            .with_pictures_dir("/tmp/pics");
        assert_eq!(owned.id(), "id.owned");
        assert_eq!(owned.name(), "Owned App");
        assert_eq!(owned.file_prefix.as_deref(), Some("owned"));
        assert_eq!(owned.pictures_dir_override.as_deref(), Some(std::path::Path::new("/tmp/pics")));
    }
}
