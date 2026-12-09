//! A click on the bar icon toggles the window (`<app> --toggle`: shown → hidden, else shown and
//! raised). A click while the window is still starting (the last click opened it less
//! than 2 s ago and it isn't shown yet) waits for it to appear, at most until those 2 s are up,
//! and then toggles, so it closes the window once it is there instead of being lost or showing a
//! half-started one (the maprisma-app toggle rule).
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// How long a starting window is waited for.
pub const START_WAIT: Duration = Duration::from_secs(2);
/// How often a starting window is looked for.
const POLL: Duration = Duration::from_millis(50);

/// Until when this click waits for the window opened by the last one: the last click opened it
/// at `opened`, it isn't `shown` yet and the 2 s aren't up at `now`. None: toggle right away.
pub fn wait_until(opened: Option<Instant>, shown: bool, now: Instant) -> Option<Instant> {
    let deadline = opened? + START_WAIT;
    (!shown && now < deadline).then_some(deadline)
}

/// Remembers when a click last opened the window. One per bar process.
#[derive(Default)]
pub struct Toggler {
    opened: Mutex<Option<Instant>>,
}

impl Toggler {
    pub const fn new() -> Self {
        Toggler { opened: Mutex::new(None) }
    }

    /// One click: `shown` tells whether the window is shown now, `send` runs the toggle. Blocks
    /// for up to [`START_WAIT`] (run it off the UI thread); clicks in the meantime queue behind it.
    pub fn click(&self, shown: impl Fn() -> bool, send: impl FnOnce()) {
        let mut opened = self.opened.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(deadline) = wait_until(*opened, shown(), Instant::now()) {
            while Instant::now() < deadline && !shown() {
                std::thread::sleep(POLL);
            }
            // the window is up (or didn't come in time): this click closes it
            *opened = None;
        } else {
            *opened = if shown() { None } else { Some(Instant::now()) };
        }
        send();
    }

    /// [`Toggler::click`] on a thread of its own (a click from the panel must not block it).
    pub fn click_detached(
        &'static self,
        shown: impl Fn() -> bool + Send + 'static,
        send: impl FnOnce() + Send + 'static,
    ) {
        std::thread::spawn(move || self.click(shown, send));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Arc;

    #[test]
    fn deciding() {
        let t = Instant::now();
        assert_eq!(wait_until(None, false, t), None, "nothing was opened: toggle now");
        assert_eq!(wait_until(Some(t), false, t + Duration::from_millis(300)), Some(t + START_WAIT), "still starting: wait");
        assert_eq!(wait_until(Some(t), true, t + Duration::from_millis(300)), None, "it is up: toggle now");
        assert_eq!(wait_until(Some(t), false, t + START_WAIT), None, "the 2 s are up");
    }

    #[test]
    fn clicks() {
        let toggler = Toggler::new();
        let sent = AtomicUsize::new(0);
        // hidden: the first click opens it and doesn't wait
        let started = Instant::now();
        toggler.click(|| false, || {
            sent.fetch_add(1, Ordering::Relaxed);
        });
        assert_eq!(sent.load(Ordering::Relaxed), 1);
        assert!(started.elapsed() < Duration::from_millis(200));
        // a second click while it starts: waits until the window is shown, then toggles
        let shown = Arc::new(AtomicBool::new(false));
        let s = shown.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            s.store(true, Ordering::Relaxed);
        });
        let started = Instant::now();
        toggler.click(|| shown.load(Ordering::Relaxed), || {
            sent.fetch_add(1, Ordering::Relaxed);
        });
        assert_eq!(sent.load(Ordering::Relaxed), 2);
        let waited = started.elapsed();
        assert!(waited >= Duration::from_millis(150) && waited < Duration::from_millis(1500), "{waited:?}");
        assert_eq!(*toggler.opened.lock().unwrap(), None, "that click closed it: the start is forgotten");
        // shown: closes right away and forgets the start
        toggler.click(|| true, || {
            sent.fetch_add(1, Ordering::Relaxed);
        });
        assert_eq!(*toggler.opened.lock().unwrap(), None);
        // a window that never comes: the wait ends after START_WAIT
        *toggler.opened.lock().unwrap() = Some(Instant::now() - Duration::from_millis(1700));
        let started = Instant::now();
        toggler.click(|| false, || {
            sent.fetch_add(1, Ordering::Relaxed);
        });
        let waited = started.elapsed();
        assert!(waited >= Duration::from_millis(250) && waited < Duration::from_millis(1000), "{waited:?}");
        assert_eq!(sent.load(Ordering::Relaxed), 4);
        assert_eq!(*toggler.opened.lock().unwrap(), None, "the wait ended: the start is forgotten");
    }
}
