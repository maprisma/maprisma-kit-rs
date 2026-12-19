# Changelog

All notable changes to this project are documented in this file.
The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project
adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.6.1] - 2026-12-19

### Changed

- `skin`: add global + per-app App Skin support (`FOLLOW`, `APP_SKINS`, `normalize_app`, `read_global_skin`, `write_global_skin`, `resolve_app_skin`, and `Follow Maprisma` label).

## [Unreleased]

### Added

- `tools/check-appimage.py`: checks that each app's `packaging/appimage.py` is a byte-identical
  copy of `tools/appimage.py` (same idea as the Dart kit's `check-runner.py`); exit 1 on a
  difference, a symlink, or a missing copy next to a `packaging/build-appimage.py`; `--write`
  replaces differing, symlinked and missing copies. Tests in `tools/test_check_appimage.py`.

## [0.6.0] - 2026-12-09

All three crates move together with tag `v0.6.0`; `maprisma-kit-tray` and
`maprisma-kit-applet` have no other changes.

### Added

- Maintainer tools: `tools/bump-kit.py` (`release` / `tag` / `consumers`: lockstep versions,
  strict tag checks, consumer `tag = "vX.Y.Z"` rewrites with a kit-only Cargo.lock refresh),
  `tools/appimage.py` (shared AppImage assembly with the pinned appimagetool 1.9.1 and runtime
  20251108; `build` and `from-tarball`), and `tools/prune-build.sh` (optional cleanup of the
  shared cargo debug build folder; refuses while cargo runs).
- `skin` (feature `skin`, not default): the six App Skins shared by the Rust apps (`KEY`,
  `SKINS`, `normalize`, `Style` + `style` + `Style::palette`, `label(skin, tr)`, `alpha`,
  `theme`, `set_app_theme`, `apply_window`, `card` / `sub_card` / `pill` and
  `card_colors` / `sub_card_colors` / `pill_colors`, `swatch` with `SwatchShape`); feature
  `skin-applet` adds `apply_popup`. Colours and alphas are those of Maprisma Lights.

## [0.5.0] - 2026-12-09

All three crates (`maprisma-kit`, `maprisma-kit-tray`, `maprisma-kit-applet`) are 0.5.0 and
move together with tag `v0.5.0`; `maprisma-kit` and `maprisma-kit-tray` have no other changes.

### Added

- New crate `maprisma-kit-applet` (folder `applet/`): the shared code of the small COSMIC
  panel applets (AI Monitor, Chords, Mail, Price Watch, Radio, My Apps, Playground, Settings,
  Launcher). Each app keeps its own binary.
  - `bar` (feature `applet`, default): `Bar` (ids, `Face` = icon/symbolic/accent/badge, tooltip,
    click, `TooltipAt`), `Watch` (period, language check, async read; `Still` for a static
    icon), `run`; libcosmic is the Maprisma fork 40d534c; feature `multi-window`.
  - `fonts` (feature `applet`): the desktop-fonts helper the applets had as identical copies,
    on maprisma-kit's `desktop` detection.
  - Std helpers, also without libcosmic: `stamp`, `files`, `pidfile`, `programs`, `toggle`,
    `i18n`, `watch`.
  - The watch loop (`bar::step`) re-sends a language change whose send failed; `Bar::init`
    returns the first frame's state; file stamps don't follow links (a link in a file's place is a
    change); a zombie or dead process doesn't count as a running window; no `~/.local/bin` probe
    relative to the working folder when HOME is unset; `fonts` reads kdeglobals as `look` does
    (open once, `fstat`, capped, no links, no FIFO wait).
- The workspace patches pop-os' `cosmic-config` to the fork (one cosmic-config in its own builds).

## [0.4.0] - 2026-12-09

### Added

- New crate `maprisma-kit-tray` (folder `tray/`, same repository and tag): the StatusNotifierItem
  tray every Maprisma Rust tray shares, replacing 21 copies of the same D-Bus code.
  - `start(bus_name, look)`: serves `org.kde.StatusNotifierItem` and `com.canonical.dbusmenu`,
    one tray per bus name (`Ok(None)` when another runs), registered with the
    StatusNotifierWatcher and again after a panel restart.
  - `Look` (id, category, title, status, icons and pixmaps, attention icon, tooltip with its own
    icon or pixmap, bundled icon folder, menu) and `Tray::update(|look| ..)`, which sends only the
    signals a change needs (per-submenu `LayoutUpdated`, never crossed between two updates).
  - `MenuItem` / `Kind` (normal, separator, check, radio); labels are plain text (`_` shown
    as written); every dbusmenu property is always sent.
  - `Event` (`#[non_exhaustive]`): clicks, middle click, scroll, menu entries, and one
    `MenuOpened` / `MenuClosed` per opening.
  - `bundled_icons(marker)`: the icon folder of an AppImage or tarball install.
  - `watch::NameWatch`, `watch::keep_registered`, `watch::FileStamp`.
  - `window::AppWindow` (feature `present`, default): toggles, opens, raises and closes the app's
    window from its tray, with a time limit on `Close`, no second start of a slow-starting
    window, and `raise(connection, owner)`.

### Changed

- The repository is a Cargo workspace (`maprisma-kit` and `maprisma-kit-tray`).

## [0.3.1] - 2026-12-08

### Added

- `look::refresh_task(done)`: runs the desktop-look refresh on a background thread when it is due
  and returns `done(changed)` as a message (`Task::none()` when nothing is due or a refresh is
  already running). Fits an app's `cosmic::app::Task<Message>` directly.
- `look::refresh_async()`: the same as a `Send` future resolving to `changed`.
- `look::kde_look(text)`: Plasma's palette and fonts from `kdeglobals` in one pass.
- `update::advisories_may_match(manifest, desktop, installed_apps)`: whether any `compat.json`
  advisory could hit this app.

### Changed

- `look::refresh()` is cheap: the colour file (`scheme.json` / `kdeglobals`) is read only when its
  inode, size or times changed; `gsettings` (text size on every desktop, fonts on Hyprland and
  others) runs only when the GSettings database changed (`$XDG_CONFIG_HOME/dconf/user`, followed
  through a symlink; the keyfile backend's file or a `DCONF_PROFILE` `user-db` when set, the profile read through symlinks), plus a
  60 s safety re-read. Hyprland's rounding is asked over its request socket (no `hyprctl` process;
  `hyprctl` stays the fallback).
- `look::keep_fonts()` no longer clones the font names on every frame.
- `kdeglobals` is parsed in one pass for palette and fonts.
- Bounded reads in `update` and `shot` size their buffer from `fstat` instead of allocating the
  whole limit up front.
- Update check: `pacman -Q` runs only when an advisory could match this app; `ldd` only when the
  pacman database changed since the app started (start placed with the earlier of the first and
  the current boot time, so a wall-clock step either way can't hide an upgrade). The `PATH` scan for Maprisma Settings is cached
  for 60 s.

### Fixed

- `cmd::run_bounded*`: the child runs in its own process group, which is killed on timeout or
  error; reader threads wait with `poll` and a stop flag, so they are always joined and the
  timeout stays a hard bound even when a descendant left the group (`setsid`) and keeps a pipe
  open.
- `update::open_url` / `update::launch_settings_update` reap their child (no zombies).
- `update_ui::run_update_task`: Checking / Verifying / Installing / Restarting / Failed progress
  states are never dropped when the channel is full (only download ticks may be).

## [0.3.0] - 2026-12-07

### Added

- `update` and `update-ui`: shared self-update, desktop compatibility hints ("Update needed") and
  atomic AppImage swap, with header badge, menu, settings section and progress banner.
