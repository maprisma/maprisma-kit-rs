//! The shared code of the small Maprisma COSMIC panel applets (AI Monitor, Chords, Mail, Price
//! Watch, Radio, My Apps, Playground, Settings, Launcher): one icon, a tooltip, a click that runs
//! `<app> --toggle`, and a loop that follows the app's state files. Each app keeps its own applet
//! binary and its own state rules and translations; the skeleton and the helpers live here.
//!
//! Always built (std only, also for an SNI tray sharing the app's bar crate):
//! - [`stamp`]: re-read a file only after it changed ([`stamp::Watch`], [`stamp::Cached`]).
//! - [`files`]: the session's XDG folders ([`files::Xdg`]), a careful small-file read
//!   ([`files::read_regular_file`]) and the `language` setting ([`files::language_in`]).
//! - [`pidfile`]: whether the window named by `<runtime>/<app>/window.pid` runs.
//! - [`programs`]: find the app's program, start it detached ([`programs::Command`]).
//! - [`toggle`]: the family's click rule (a click while the window starts waits for it).
//! - [`i18n`]: the 8 languages, `auto` from the locale, the app's built-in catalogs.
//! - [`watch`]: the language-change check and send-only-changes of every watch loop.
//!
//! With the `applet` feature (default; libcosmic, the Maprisma fork):
//! - [`bar`]: the applet ([`bar::Bar`], [`bar::Watch`], [`bar::Face`], [`bar::run`]).
//! - [`fonts`]: the desktop's fonts in libcosmic outside COSMIC.
pub mod files;
pub mod i18n;
pub mod pidfile;
pub mod programs;
pub mod stamp;
pub mod toggle;
pub mod watch;

#[cfg(feature = "applet")]
pub mod bar;
#[cfg(feature = "applet")]
pub mod fonts;

/// libcosmic as the kit builds it, for an applet that needs more than [`bar`] gives.
#[cfg(feature = "applet")]
pub use cosmic;
