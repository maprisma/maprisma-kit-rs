//! Where a bar icon finds its app's files, and how it reads them: the XDG folders of the session
//! and a careful read of small files (a settings file, a pid file) that never follows a link,
//! never waits on a FIFO and never reads more than a cap.
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

/// Cap for an app's `settings.json` read by [`language_in`] when the app has no own cap.
pub const MAX_SETTINGS_BYTES: u64 = 64 * 1024;

/// Reads a small regular file without following a link (`O_NOFOLLOW`) or waiting on a
/// FIFO/device (`O_NONBLOCK`), checks the opened file itself is regular, and reads at most
/// `max_bytes`; `None` for anything else, a larger file or text that isn't UTF-8.
pub fn read_regular_file(path: &Path, max_bytes: u64) -> Option<String> {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
        .ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > max_bytes {
        return None;
    }
    let mut buf = Vec::new();
    file.take(max_bytes.saturating_add(1)).read_to_end(&mut buf).ok()?;
    if buf.len() as u64 > max_bytes {
        return None; // grew while being read
    }
    String::from_utf8(buf).ok()
}

/// The `language` setting in an app's settings JSON (`{"language": "de", …}`), read with
/// [`read_regular_file`] (at most `max_bytes`); `"auto"` when the file, the key or a string value
/// is missing, or the file isn't one to trust.
pub fn language_in(settings: &Path, max_bytes: u64) -> String {
    read_regular_file(settings, max_bytes)
        .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
        .and_then(|v| v.get("language").and_then(|l| l.as_str()).map(str::to_string))
        .unwrap_or_else(|| "auto".into())
}

/// The session's base folders (XDG Base Directory), each without the app's own sub-folder.
/// A relative `XDG_*` value is ignored (the spec says so), as is an unset or relative
/// `XDG_RUNTIME_DIR` (then there is no runtime folder).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Xdg {
    /// `HOME` (`/` when unset).
    pub home: PathBuf,
    /// `XDG_CONFIG_HOME` or `~/.config`.
    pub config: PathBuf,
    /// `XDG_STATE_HOME` or `~/.local/state`.
    pub state: PathBuf,
    /// `XDG_DATA_HOME` or `~/.local/share`.
    pub data: PathBuf,
    /// `XDG_RUNTIME_DIR`, when set and absolute.
    pub runtime: Option<PathBuf>,
}

impl Xdg {
    /// The folders from `env` (a lookup such as `|k| std::env::var(k).ok()`).
    pub fn from(env: impl Fn(&str) -> Option<String>) -> Self {
        let home = PathBuf::from(env("HOME").unwrap_or_else(|| "/".into()));
        let absolute = |key: &str| env(key).filter(|v| Path::new(v).is_absolute()).map(PathBuf::from);
        Xdg {
            config: absolute("XDG_CONFIG_HOME").unwrap_or_else(|| home.join(".config")),
            state: absolute("XDG_STATE_HOME").unwrap_or_else(|| home.join(".local/state")),
            data: absolute("XDG_DATA_HOME").unwrap_or_else(|| home.join(".local/share")),
            runtime: absolute("XDG_RUNTIME_DIR"),
            home,
        }
    }

    /// The folders of this process's environment.
    pub fn session() -> Self {
        Self::from(|k| std::env::var(k).ok())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xdg_and_defaults() {
        let x = Xdg::from(|k| match k {
            "HOME" => Some("/home/u".into()),
            "XDG_CONFIG_HOME" => Some("relative".into()),
            "XDG_STATE_HOME" => Some("/s".into()),
            "XDG_RUNTIME_DIR" => Some("/run/user/1000".into()),
            _ => None,
        });
        assert_eq!(x.home, PathBuf::from("/home/u"));
        assert_eq!(x.config, PathBuf::from("/home/u/.config"), "relative values are ignored");
        assert_eq!(x.state, PathBuf::from("/s"));
        assert_eq!(x.data, PathBuf::from("/home/u/.local/share"));
        assert_eq!(x.runtime, Some(PathBuf::from("/run/user/1000")));
        let bare = Xdg::from(|k| if k == "XDG_RUNTIME_DIR" { Some("run".into()) } else { None });
        assert_eq!(bare.home, PathBuf::from("/"));
        assert_eq!(bare.config, PathBuf::from("/.config"));
        assert_eq!(bare.runtime, None);
    }

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("kit-applet-files-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn language_from_settings() {
        let dir = temp("lang");
        let settings = dir.join("settings.json");
        assert_eq!(language_in(&settings, MAX_SETTINGS_BYTES), "auto");
        std::fs::write(&settings, r#"{"language": "de", "window_size": [1, 2]}"#).unwrap();
        assert_eq!(language_in(&settings, MAX_SETTINGS_BYTES), "de");
        std::fs::write(&settings, r#"{"language": 3}"#).unwrap();
        assert_eq!(language_in(&settings, MAX_SETTINGS_BYTES), "auto");
        std::fs::write(&settings, "not json").unwrap();
        assert_eq!(language_in(&settings, MAX_SETTINGS_BYTES), "auto");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn hostile_files_are_ignored() {
        let dir = temp("hostile");
        let settings = dir.join("settings.json");
        // oversized: a valid object padded past the cap
        let pad = " ".repeat(MAX_SETTINGS_BYTES as usize);
        std::fs::write(&settings, format!(r#"{{"language": "de"}}{pad}"#)).unwrap();
        assert_eq!(language_in(&settings, MAX_SETTINGS_BYTES), "auto");
        // a link to a valid file
        let real = dir.join("real.json");
        std::fs::write(&real, r#"{"language": "fr"}"#).unwrap();
        std::fs::remove_file(&settings).unwrap();
        std::os::unix::fs::symlink(&real, &settings).unwrap();
        assert_eq!(language_in(&settings, MAX_SETTINGS_BYTES), "auto");
        // a FIFO with no writer must not block
        std::fs::remove_file(&settings).unwrap();
        let name = std::ffi::CString::new(settings.clone().into_os_string().into_encoded_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        assert_eq!(language_in(&settings, MAX_SETTINGS_BYTES), "auto");
        // a folder
        std::fs::remove_file(&settings).unwrap();
        std::fs::create_dir(&settings).unwrap();
        assert_eq!(language_in(&settings, MAX_SETTINGS_BYTES), "auto");
        // the cap itself
        assert_eq!(read_regular_file(&real, 4), None);
        assert_eq!(read_regular_file(&real, 64).as_deref(), Some(r#"{"language": "fr"}"#));
        // not UTF-8
        std::fs::write(&real, [0xff, 0xfe]).unwrap();
        assert_eq!(read_regular_file(&real, 64), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
