# maprisma-kit-rs

Shared Rust library crate (`maprisma-kit`) for the Maprisma desktop app family on Linux (COSMIC, Hyprland, KDE Plasma, and other desktops).

## Modules & Cargo Features

All modules are enabled by default, and individually feature-gated so tray binaries and lightweight helpers only compile what they need:

| Feature | Module | Dependencies | Description |
| --- | --- | --- | --- |
| `look` *(default)* | `maprisma_kit::look` | `libcosmic`, `serde_json` | Desktop detection (`COSMIC`, `Hyprland`, `KDE`, `Other`), colour palettes, desktop interface/monospace fonts, window corner radius, GTK text scaling, and cached `libcosmic` themes. |
| `corners` *(default)* | `maprisma_kit::corners` | `look` | Corner radius presets (`"desktop"`, `"slight"`, `"rounded"`, `"square"`), cached `Sizes` and themes, `system_theme_update`, and `apply` / `apply_window` / `set_app_theme` helpers. |
| `window-size` *(default)* | `maprisma_kit::window_size` | `serde_json` | Window size clamping, JSON persistence, `Debounce` with Hyprland `moved()` / `saved_position()`, and Hyprland floating window position save/restore. |
| `shot` *(default)* | `maprisma_kit::shot` | `libc`, `png` | Safe F12 PNG screenshot and optional `.txt` note persistence (`0700` private dir, `O_NOFOLLOW`, `O_EXCL`, `0600`, `fsync`, bounded `user-dirs.dirs` read, premultiplied-alpha PNG encoding), parameterized by `AppInfo` and `ShotLabels`. |
| `shot-ui` *(default)* | `maprisma_kit::shot` | `shot`, `libcosmic` | `is_shot_key` F12 shortcut matcher and `note_overlay` widget builder using caller-supplied `ShotLabels` and callbacks (no hardcoded translations). |
| `present` *(default)* | `maprisma_kit::present` | `zbus`, `tokio` | Raises and un-minimizes an already-open Wayland window on Hyprland (`hyprctl`) or KDE (one-off KWin script over D-Bus) from a tray helper. |

`maprisma_kit::AppInfo` is always available so callers pass app identity (`id`, `name`, optional `file_prefix`, optional `pictures_dir_override`) explicitly.

## Usage in Maprisma Apps

### Standard app dependency

```toml
[dependencies]
maprisma-kit = { git = "https://github.com/maprisma/maprisma-kit-rs", tag = "v0.1.0" }
```

```rust
use maprisma_kit::{AppInfo, corners, look, present, shot, window_size};
```

### Lightweight tray-only crate (no `libcosmic`)

```toml
[dependencies]
maprisma-kit = { git = "https://github.com/maprisma/maprisma-kit-rs", tag = "v0.1.0", default-features = false, features = ["present"] }
```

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

## License

MIT — see [LICENSE](LICENSE).
