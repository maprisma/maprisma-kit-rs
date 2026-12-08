# Changelog

All notable changes to this project are documented in this file.
The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project
adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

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
