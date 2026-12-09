# maprisma-kit-rs

Shared Rust library crate (`maprisma-kit`) for the Maprisma desktop app family on Linux (COSMIC, Hyprland, KDE Plasma, and other desktops).

## Modules & Cargo Features

`maprisma_kit::AppInfo` and `maprisma_kit::desktop` are always available (std-only, zero extra dependencies). All other modules are enabled by default and individually feature-gated:

| Feature | Module | Dependencies | Description |
| --- | --- | --- | --- |
| *(always on)* | `maprisma_kit::desktop` | `std` only | Unified desktop detection (`COSMIC`, `Hyprland`, `KDE`, `Other`), `XDG_CURRENT_DESKTOP` + session fallbacks, and live Hyprland socket validation. |
| `look` *(default)* | `maprisma_kit::look` | `libcosmic`, `libc`, `serde_json` | Desktop colour palettes, interface/monospace fonts, window corner radius, GTK text scaling, bounded no-follow config reads, timed `hyprctl`/`gsettings` queries gated on file stamps, an off-thread `refresh_task` / `refresh_async`, and cached `libcosmic` themes. |
| `corners` *(default)* | `maprisma_kit::corners` | `look` | Corner radius presets (`"desktop"`, `"slight"`, `"rounded"`, `"square"`), cached `Sizes` and themes, `system_theme_update`, and `apply` / `apply_window` / `set_app_theme` helpers. |
| `window-size` *(default)* | `maprisma_kit::window_size` | `serde_json` | Window size clamping, JSON persistence, `Debounce` with Hyprland `moved()` / `saved_position()`, and timed Hyprland floating window position save/restore. |
| `shot` *(default)* | `maprisma_kit::shot` | `libc`, `png` | Safe F12 PNG screenshot and optional `.txt` note persistence (`0700` private dir, `O_NOFOLLOW`, `O_EXCL`, `0600`, `fsync`, `AlreadyExists` retry, bounded `user-dirs.dirs` read, premultiplied-alpha PNG encoding), parameterized by `AppInfo` and `ShotLabels`. |
| `shot-ui` *(default)* | `maprisma_kit::shot` | `shot`, `libcosmic` | `is_shot_key` F12 shortcut matcher and `note_overlay` widget builder using caller-supplied `ShotLabels` and callbacks (no hardcoded translations). |
| `present` *(default)* | `maprisma_kit::present` | `zbus`, `tokio` | Raises and un-minimizes an already-open Wayland window on Hyprland (`hyprctl`) or KDE (one-off KWin script over D-Bus) from a tray helper. |
| `voice` *(default)* | `maprisma_kit::voice` | `serde_json`, `tokio` | Shared `maprisma-voice` discovery, bounded `status --json` queries, `dictate --events` streaming sessions, and perceptual mic level / 5-bar waveform helpers. |
| `skin` | `maprisma_kit::skin` | `corners` | The six App Skins (`native`, `synthwave`, `cozy`, `terminal`, `disco`, `zen`; key `"skin"`): `normalize`, `style` colours + `palette`, `label` through the app's own `tr`, `theme` / `set_app_theme` / `apply_window`, `card` / `sub_card` / `pill` styles and their colours, `swatch` with `SwatchShape::{Pill, Round, Small}`. |
| `skin-applet` | `maprisma_kit::skin::apply_popup` | `skin`, `libcosmic/applet` | Applet popups in the skin or corners theme. |

`maprisma_kit::AppInfo` lets callers pass app identity (`id`, `name`, optional `file_prefix`, optional absolute `pictures_dir_override`) explicitly.

## Usage in Maprisma Apps

### Standard app dependency

```toml
[dependencies]
maprisma-kit = { git = "https://github.com/maprisma/maprisma-kit-rs", tag = "v0.6.0" }
```

```rust
use maprisma_kit::{AppInfo, corners, desktop, look, present, shot, voice, window_size};
```

### Tray icon (`maprisma-kit-tray`)

```toml
[dependencies]
maprisma-kit-tray = { git = "https://github.com/maprisma/maprisma-kit-rs", tag = "v0.6.0" }
# without the window helper's raising (no libcosmic): default-features = false
```

```rust
use maprisma_kit_tray::{Event, Kind, Look, MenuItem, Status, start, window::AppWindow};

let look = Look { id: "maprisma-app".into(), title: "App".into(), icon_name: "app".into(),
    menu: MenuItem::root(vec![MenuItem::item(1, "Open"), MenuItem::item(2, "Quit")]), ..Default::default() };
let Some((tray, mut events)) = start("com.maprisma.App.Tray", look).await? else { return Ok(()) };
while let Some(event) = events.recv().await {
    match event {
        Event::Activate { .. } => { /* toggle the window */ }
        Event::Menu(2) => break,
        _ => {}
    }
}
```

Give each menu id one meaning in every menu state: a click is resolved after the menu may have
changed.

### COSMIC panel applet (`maprisma-kit-applet`)

The small family applets (one icon, a tooltip, a click that runs `<app> --toggle`, a loop that
follows the app's files) share `maprisma-kit-applet` (folder `applet/`, same tag). Each app keeps
its own applet binary, its state rules and its translations.

```toml
[dependencies]
maprisma-kit-applet = { git = "https://github.com/maprisma/maprisma-kit-rs", tag = "v0.6.0" }
# a bar crate shared with an SNI tray: default-features = false (std helpers only), and the
# app's `applet` feature turns on "maprisma-kit-applet/applet"; "multi-window" if the app had it.

# cosmic-panel-config asks for pop-os' cosmic-config: build the fork's only.
[patch."https://github.com/pop-os/libcosmic"]
cosmic-config = { git = "https://github.com/maprisma/libcosmic", rev = "40d534c5d5a463cc473e0c9f01ad2da068b11bcd" }
```

```rust
use maprisma_kit_applet::bar::{self, Bar, Face, Still};

struct Settings;
impl Bar for Settings {
    const APP_ID: &'static str = "io.github.ubruckhaus.CosmicMaprismaManager";
    const AUTOSIZE_ID: &'static str = "manager-autosize";
    const KEEP_FONTS: bool = true;
    type State = ();
    type Watch = Still<()>;
    fn face(_: &()) -> Face { Face::symbolic("io.github.ubruckhaus.CosmicMaprismaManager-symbolic") }
    fn click(_: &()) { /* programs::Command::new(..., &["--toggle"]).spawn() */ }
}

fn main() -> cosmic::iced::Result { bar::run::<Settings>() }
```

A changing icon gives a `bar::Watch` (built in the subscription; `PERIOD`, `language_changed`
via `watch::Language::check`, async `read`); the loop sends a state only when it or the language
changed. Std helpers (no libcosmic): `stamp`, `files` (`Xdg`, `read_regular_file`,
`language_in`), `pidfile`, `programs`, `toggle` (the 2 s start-wait click rule), `i18n`
(`Catalogs` over the app's `include_str!` catalogs), `watch`.

### COSMIC theme updates (`corners::system_theme_update`)

Apps using `corners` **must** forward `cosmic::Application::system_theme_update` to `corners::system_theme_update`:

```rust
fn system_theme_update(
    &mut self,
    _keys: &[&'static str],
    new_theme: &cosmic::cosmic_theme::Theme,
) -> cosmic::Task<cosmic::Action<Message>> {
    corners::system_theme_update(&self.corners, new_theme, self.window_mode)
}
```

On COSMIC, `corners` caches the system desktop corner radius (`SYSTEM_RADIUS`) and derived themes (`THEME_CACHE`). Forwarding `system_theme_update` is what invalidates those caches when the user changes COSMIC Settings' corner radius, light/dark mode, or accent colour.

### Desktop look refresh off the UI thread (`look::refresh_task`)

`look::refresh()` is cheap since 0.3.1 (it `stat`s the colour file and dconf's database every 5 s and only reads or asks `gsettings` when they changed), but it still does blocking I/O on the calling thread. In a periodic tick, prefer `look::refresh_task`, which runs the refresh on a background thread when it is due and sends the result back as a message:

```rust
Message::Tick => {
    // was: if look::refresh() { self.restyle() }
    return look::refresh_task(Message::LookRefreshed);
}
Message::LookRefreshed(changed) => if changed { return self.restyle(); }
```

`refresh_task` returns `Task::none()` when nothing is due or a background refresh is still running. `look::refresh_async()` is the same as a plain future (`impl Future<Output = bool> + Send`).

### Lightweight tray-only crate (no `libcosmic`)

```toml
[dependencies]
maprisma-kit = { git = "https://github.com/maprisma/maprisma-kit-rs", tag = "v0.3.1", default-features = false, features = ["present"] }
```

> **Note:** Cargo unifies feature flags across all binaries within a single Cargo package, so per-binary feature stripping (such as compiling a tray binary without `libcosmic`) only takes effect when the tray lives in its own Cargo package (for example, a separate `tray` member crate in a Cargo workspace).

## Local Development Workflow

While developing `maprisma-kit-rs` alongside an app, add a local override in the app's `.cargo/config.toml` (keep `.cargo/config.toml` untracked or out of release commits):

```toml
[patch."https://github.com/maprisma/maprisma-kit-rs"]
maprisma-kit = { path = "../maprisma-kit-rs" }
```

## Avoiding Duplicate `libcosmic` Builds

`maprisma-kit` pins the exact Maprisma `libcosmic` fork and revision:

```toml
git = "https://github.com/maprisma/libcosmic"
rev = "40d534c5d5a463cc473e0c9f01ad2da068b11bcd"
```

If an app (or a transitive dependency) still references `https://github.com/pop-os/libcosmic`, Cargo will build two separate copies of `libcosmic` (which fails type unification and doubles compile times). Unify it in the app's `Cargo.toml` with:

```toml
[patch."https://github.com/pop-os/libcosmic"]
libcosmic = { git = "https://github.com/maprisma/libcosmic", rev = "40d534c5d5a463cc473e0c9f01ad2da068b11bcd" }
```

Always verify a single `libcosmic` instance in downstream apps:

```bash
cargo tree -d | grep libcosmic
```

This command should produce no output.

> **Note:** `Cargo.lock` is committed in this repository solely so standalone `cargo test` / `cargo clippy` runs stay reproducible against `maprisma/libcosmic@40d534c` (whose unpinned transitive dependency `pop-os/dbus-settings-bindings` renamed `cosmic-settings-daemon` after `85502fb`). Cargo ignores `Cargo.lock` when `maprisma-kit` is consumed as a dependency.

## Maintainer tools (`tools/`)

Every command is a dry run until `--write` (or `--yes`) is given; nothing is ever pushed.

- `tools/bump-kit.py release X.Y.Z` — all three crate versions, the internal path-dependency
  version pins, this `Cargo.lock`, the README examples and a CHANGELOG stub (refuses a downgrade).
- `tools/bump-kit.py tag X.Y.Z [-m summary]` — annotated tag `vX.Y.Z` on HEAD after checking a clean
  tree, matching versions/pins/lock and a filled-in CHANGELOG section.
- `tools/bump-kit.py consumers X.Y.Z <repo>...` — every `maprisma-kit*` git dependency
  `tag = "vA.B.C"` in the repos' `Cargo.toml` files (not in `target/`, `dist/`, `vendor/`) moves to
  `vX.Y.Z`, comments and layout kept; then `cargo update --workspace` refreshes only the kit
  packages in `Cargo.lock` (cargo runs in the app's folder), offline unless `--online`. Path dependencies on the kit are refused
  (use a dev override); while one is active the lock is left alone. `cargo update -p maprisma-kit`
  is not used: it re-resolves libcosmic's unpinned `dbus-settings-bindings` (see the note above).
- `tools/appimage.py` — the shared AppImage core (pinned appimagetool + runtime check, AppDir top
  files, AppRun, appimagetool, `.sha256`): `from-tarball` for apps with a release tarball, `build`
  for a prepared `usr/` tree, `check-tools`. Apps carry a byte-identical copy as
  `packaging/appimage.py`; their `packaging/build-appimage.py` is a thin caller with the app's own
  values (it imports the copy next to it).
- `tools/check-appimage.py <app repos…>` — reports per app whether `packaging/appimage.py` is there
  and byte-identical to `tools/appimage.py` (exit 1 on a difference, a symlink, or a missing copy in
  an app that has `packaging/build-appimage.py`); `--write` copies the kit's file over first.
- `tools/prune-build.sh [--yes]` — optional: shows the size of the shared debug build cache
  (`/mnt/Data/Build/cargo/debug`) and empties it only with `--yes` while no cargo/rustc runs,
  holding and keeping cargo's `.cargo-build-lock`.

Tests: `python3 -m unittest discover -s tools -p 'test_*.py'` (needs `cargo` and `git`).

## License

MIT — see [LICENSE](LICENSE).
