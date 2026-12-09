//! Files a bar icon looks at every few seconds (the settings for the language, the window's
//! state) are read again only when they changed: a stat per look, a read per change.
use std::path::Path;
use std::time::SystemTime;

/// What tells a file's versions apart: its modification time, size and inode (a file written
/// anew and renamed into place gets a new inode). None: no such file.
pub type Stamp = Option<(SystemTime, u64, u64)>;

pub fn stamp(path: &Path) -> Stamp {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.modified().ok()?, meta.len(), meta.ino()))
}

/// Remembers a file's last stamp.
#[derive(Clone, Debug, Default)]
pub struct Watch(Option<Stamp>);

impl Watch {
    /// True the first time and whenever the file changed, appeared or went away since.
    pub fn changed(&mut self, path: &Path) -> bool {
        let now = stamp(path);
        let changed = self.0 != Some(now);
        self.0 = Some(now);
        changed
    }
}

/// A value made from a file, made again only when the file changed.
#[derive(Clone, Debug)]
pub struct Cached<T> {
    watch: Watch,
    value: Option<T>,
}

impl<T> Default for Cached<T> {
    fn default() -> Self {
        Cached { watch: Watch::default(), value: None }
    }
}

impl<T> Cached<T> {
    /// The value made from `path`, made again (by `make`) when the file changed since the last
    /// call, and the first time.
    pub fn get(&mut self, path: &Path, make: impl FnOnce(&Path) -> T) -> &T {
        if self.watch.changed(path) || self.value.is_none() {
            self.value = Some(make(path));
        }
        self.value.as_ref().expect("just made")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notices_changes_only() {
        let dir = std::env::temp_dir().join(format!("kit-applet-stamp-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("settings.json");
        let mut w = Watch::default();
        assert!(w.changed(&file), "the first look counts, even without a file");
        assert!(!w.changed(&file));
        std::fs::write(&file, "{}").unwrap();
        assert!(w.changed(&file), "appeared");
        assert!(!w.changed(&file), "unchanged");
        std::fs::write(&file, "{\"a\":1}").unwrap();
        assert!(w.changed(&file), "rewritten");
        let other = dir.join("new.json");
        std::fs::write(&other, "{\"a\":2}").unwrap();
        std::fs::rename(&other, &file).unwrap();
        assert!(w.changed(&file), "replaced by a rename");
        std::fs::remove_file(&file).unwrap();
        assert!(w.changed(&file), "gone");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn cached_value_is_made_again_on_change() {
        let dir = std::env::temp_dir().join(format!("kit-applet-cached-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("state");
        let mut made = 0;
        let mut c = Cached::default();
        let read = |c: &mut Cached<String>, made: &mut i32| {
            c.get(&file, |p| {
                *made += 1;
                std::fs::read_to_string(p).unwrap_or_default()
            })
            .clone()
        };
        assert_eq!(read(&mut c, &mut made), "");
        assert_eq!(read(&mut c, &mut made), "");
        assert_eq!(made, 1);
        std::fs::write(&file, "a").unwrap();
        assert_eq!(read(&mut c, &mut made), "a");
        assert_eq!(read(&mut c, &mut made), "a");
        assert_eq!(made, 2);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
