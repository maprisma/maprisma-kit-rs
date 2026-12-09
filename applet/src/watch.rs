//! The two decisions of every bar icon's watch loop: has the language setting changed (then the
//! texts change and the state is sent again even when it didn't), and is the state worth sending
//! (only when it changed, and only what was delivered counts as sent).
use crate::stamp::Watch;
use std::path::{Path, PathBuf};

/// Follows the language in an app's settings file: the file is looked at with one `stat` per
/// call and read (by the caller's `apply`) only on the first call and after each change.
#[derive(Clone, Debug)]
pub struct Language {
    settings: PathBuf,
    watch: Watch,
}

impl Language {
    pub fn new(settings: impl Into<PathBuf>) -> Self {
        Language { settings: settings.into(), watch: Watch::default() }
    }

    /// The settings file it follows.
    pub fn settings(&self) -> &Path {
        &self.settings
    }

    /// True (after running `apply`, which sets the language from the file) the first time and
    /// whenever the file changed, appeared or went away since the last call.
    pub fn check(&mut self, apply: impl FnOnce(&Path)) -> bool {
        let changed = self.watch.changed(&self.settings);
        if changed {
            apply(&self.settings);
        }
        changed
    }
}

/// What a watch loop last delivered to the applet, and whether a language change still has to
/// be delivered.
#[derive(Clone, Debug)]
pub struct Dedup<S> {
    last: Option<S>,
    /// A language change was seen but its state not yet delivered (the send failed).
    pending: bool,
}

impl<S> Default for Dedup<S> {
    fn default() -> Self {
        Dedup { last: None, pending: false }
    }
}

impl<S: PartialEq> Dedup<S> {
    /// Whether `now` should be sent: the language changed now or earlier without being delivered
    /// since (the texts did), or `now` differs from what was delivered last (the first state
    /// always does).
    pub fn due(&mut self, language_changed: bool, now: &S) -> bool {
        self.pending |= language_changed;
        self.pending || self.last.as_ref() != Some(now)
    }

    /// `now` was delivered (call it only when the send succeeded, so a full channel retries, a
    /// language change included).
    pub fn sent(&mut self, now: S) {
        self.last = Some(now);
        self.pending = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn language_follows_the_file() {
        let dir = std::env::temp_dir().join(format!("kit-applet-lang-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("settings.json");
        let mut lang = Language::new(&file);
        assert_eq!(lang.settings(), file);
        let mut applied = 0;
        assert!(lang.check(|p| {
            assert_eq!(p, file);
            applied += 1
        }), "the first look sets the language, even without a file");
        assert!(!lang.check(|_| applied += 1));
        std::fs::write(&file, r#"{"language": "de"}"#).unwrap();
        assert!(lang.check(|_| applied += 1), "appeared");
        assert!(!lang.check(|_| applied += 1));
        std::fs::write(&file, r#"{"language": "fr", "x": 1}"#).unwrap();
        assert!(lang.check(|_| applied += 1), "rewritten");
        std::fs::remove_file(&file).unwrap();
        assert!(lang.check(|_| applied += 1), "gone: back to auto");
        assert_eq!(applied, 4);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn sends_only_changes() {
        let mut d = Dedup::default();
        assert!(d.due(false, &1), "the first state");
        // a failed send isn't remembered: the next tick tries again
        assert!(d.due(false, &1));
        d.sent(1);
        assert!(!d.due(false, &1));
        assert!(d.due(true, &1), "the language changed: the texts did");
        d.sent(1);
        assert!(!d.due(false, &1));
        assert!(d.due(false, &2));
        d.sent(2);
        assert!(!d.due(false, &2));
    }

    #[test]
    fn a_language_change_whose_send_failed_is_retried() {
        let mut d = Dedup::default();
        assert!(d.due(false, &1));
        d.sent(1);
        // the language changes, the state doesn't; the channel is full: no sent()
        assert!(d.due(true, &1));
        // next tick: the settings file is unchanged now, the state too: still due
        assert!(d.due(false, &1), "the language change was never delivered");
        assert!(d.due(false, &1));
        d.sent(1);
        assert!(!d.due(false, &1), "delivered: done");
    }
}
