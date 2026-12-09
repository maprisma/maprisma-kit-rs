//! A bar icon's texts in the family's 8 languages. The catalogs stay the app's own (the same
//! `translations/*.json` its window uses, built in with `include_str!`); the kit holds the
//! machinery: which language a setting means, the lookup and the `{0}` filling.
//!
//! ```ignore
//! static TEXTS: maprisma_kit_applet::i18n::Catalogs = maprisma_kit_applet::i18n::Catalogs::new([
//!     include_str!("../../translations/en.json"),
//!     // … de, fr, es, it, pt, nl, pl in the order of LANGUAGES
//! ]);
//! TEXTS.set_language(&paths.language());
//! let line = TEXTS.tr("Click to open Maprisma Radio");
//! ```
//!
//! A catalog maps the English text to its translation (`{"Open": "Öffnen"}`); a text missing in
//! a catalog shows in English.
use std::collections::HashMap;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};

/// The family's languages, in catalog order.
pub const LANGUAGES: [&str; 8] = ["en", "de", "fr", "es", "it", "pt", "nl", "pl"];

/// The language a setting means, as an index into [`LANGUAGES`]: one of the 8, or (`auto`,
/// anything else) the system's from `env` = `[LC_ALL, LC_MESSAGES, LANG]` (the first one set and
/// not empty; English when it is none of the 8).
pub fn resolve(setting: &str, env: &[Option<String>; 3]) -> usize {
    if let Some(i) = LANGUAGES.iter().position(|l| *l == setting) {
        return i;
    }
    let locale = env.iter().flatten().find(|v| !v.is_empty()).map(String::as_str).unwrap_or("en");
    let code = locale.split(['_', '.', '@', '-', ' ']).next().unwrap_or("en").to_lowercase();
    LANGUAGES.iter().position(|l| *l == code).unwrap_or(0)
}

/// [`resolve`] against this process's `LC_ALL`, `LC_MESSAGES` and `LANG`.
pub fn resolve_session(setting: &str) -> usize {
    let env = ["LC_ALL", "LC_MESSAGES", "LANG"].map(|k| std::env::var(k).ok());
    resolve(setting, &env)
}

/// Fills `{0}`, `{1}`, … in one pass, so a value that contains `{1}` is never expanded again;
/// a slot without a value stays as written.
pub fn fill(template: &str, values: &[&str]) -> String {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(start) = rest.find('{') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        let slot = after
            .find('}')
            .and_then(|end| after[..end].parse::<usize>().ok().map(|i| (i, end)))
            .and_then(|(i, end)| values.get(i).map(|v| (*v, end)));
        match slot {
            Some((v, end)) => {
                out.push_str(v);
                rest = &after[end + 1..];
            }
            None => {
                out.push('{');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

/// An app's 8 built-in catalogs (JSON objects, in [`LANGUAGES`] order) and the language the bar
/// shows now. Meant to be a `static`; parsed on first use; a catalog that isn't a JSON object of
/// strings counts as empty (English).
pub struct Catalogs {
    sources: [&'static str; 8],
    parsed: OnceLock<Vec<HashMap<String, String>>>,
    current: AtomicUsize,
}

impl Catalogs {
    pub const fn new(sources: [&'static str; 8]) -> Self {
        Catalogs { sources, parsed: OnceLock::new(), current: AtomicUsize::new(0) }
    }

    fn catalogs(&self) -> &[HashMap<String, String>] {
        self.parsed.get_or_init(|| self.sources.iter().map(|s| serde_json::from_str(s).unwrap_or_default()).collect())
    }

    /// Shows the language `setting` means from now on ([`resolve_session`]).
    pub fn set_language(&self, setting: &str) {
        self.set_index(resolve_session(setting));
    }

    /// Shows [`LANGUAGES`]`[index]` from now on (English for an index out of range).
    pub fn set_index(&self, index: usize) {
        self.current.store(if index < LANGUAGES.len() { index } else { 0 }, Ordering::Relaxed);
    }

    /// The index of the language shown now.
    pub fn index(&self) -> usize {
        self.current.load(Ordering::Relaxed)
    }

    /// The code of the language shown now ("en", "de", …).
    pub fn current(&self) -> &'static str {
        LANGUAGES[self.index()]
    }

    /// `english` in language `index` (English itself when the catalog lacks it).
    pub fn tr_in(&self, index: usize, english: &str) -> String {
        self.catalogs().get(index).and_then(|c| c.get(english)).cloned().unwrap_or_else(|| english.to_string())
    }

    /// `english` in the language shown now.
    pub fn tr(&self, english: &str) -> String {
        self.tr_in(self.index(), english)
    }

    /// [`Catalogs::tr`] with `{0}`, `{1}`, … filled in ([`fill`]).
    pub fn trf(&self, english: &str, values: &[&str]) -> String {
        fill(&self.tr(english), values)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fill_is_single_pass() {
        assert_eq!(fill("Playing: {0} — {1}", &["A {1} B", "T"]), "Playing: A {1} B — T");
        assert_eq!(fill("{1}/{0}/{2}/{x}/{", &["a", "b"]), "b/a/{2}/{x}/{");
        assert_eq!(fill("{0}", &["{0}{0}"]), "{0}{0}");
        assert_eq!(fill("no slots", &["a"]), "no slots");
    }

    #[test]
    fn languages() {
        let none = [None, None, None];
        assert_eq!(resolve("de", &none), 1);
        assert_eq!(resolve("auto", &[None, None, Some("fr_FR.UTF-8".into())]), 2);
        assert_eq!(resolve("auto", &[Some(String::new()), Some("pl_PL".into()), Some("de_DE".into())]), 7);
        assert_eq!(resolve("auto", &[None, None, Some("ja_JP.UTF-8".into())]), 0);
        assert_eq!(resolve("auto", &[None, None, Some("C".into())]), 0);
        assert_eq!(resolve("bogus", &[Some("nl_NL@euro".into()), None, None]), 6);
        assert_eq!(resolve("auto", &none), 0);
    }

    static TEST: Catalogs = Catalogs::new([
        "{}",
        r#"{"Open": "Öffnen", "Playing: {0} — {1}": "Spielt: {0} — {1}"}"#,
        "not json",
        "{}",
        "{}",
        "{}",
        "{}",
        r#"{"Open": "Otwórz"}"#,
    ]);

    #[test]
    fn catalogs() {
        TEST.set_index(1);
        assert_eq!(TEST.current(), "de");
        assert_eq!(TEST.tr("Open"), "Öffnen");
        assert_eq!(TEST.tr("Missing"), "Missing");
        assert_eq!(TEST.trf("Playing: {0} — {1}", &["A {1}", "B"]), "Spielt: A {1} — B");
        assert_eq!(TEST.tr_in(2, "Open"), "Open", "a broken catalog is English");
        assert_eq!(TEST.tr_in(7, "Open"), "Otwórz");
        assert_eq!(TEST.tr_in(99, "Open"), "Open");
        TEST.set_index(42);
        assert_eq!(TEST.current(), "en");
        TEST.set_language("pl");
        assert_eq!(TEST.tr("Open"), "Otwórz");
    }
}
