//! Cheap bus watching for trays: one `DBusProxy` and a `NameOwnerChanged` signal stream
//! instead of creating a proxy and calling `GetNameOwner` every few seconds; registration with
//! the StatusNotifierWatcher that follows the watcher's restarts; and a file stamp so settings
//! files are only re-read when they actually changed.
use futures_util::StreamExt;
use std::{path::PathBuf, time::Duration, time::SystemTime};
use zbus::{Connection, fdo::DBusProxy};

pub const WATCHER: &str = "org.kde.StatusNotifierWatcher";
/// Pace of the fallback poll (only used if the signal stream cannot be set up or ends) and of
/// retrying a failed registration.
const RETRY: Duration = Duration::from_secs(2);
/// Longest wait for a watcher to answer RegisterStatusNotifierItem (session connections
/// have no method timeout of their own).
const REGISTER_TIMEOUT: Duration = Duration::from_secs(5);

/// Follows the owner of one well-known bus name.
pub struct NameWatch {
    dbus: DBusProxy<'static>,
    name: &'static str,
    changes: Option<zbus::fdo::NameOwnerChangedStream>,
    /// The owner last seen, so the polling fallback reports only real changes.
    last: Option<String>,
}

impl NameWatch {
    /// Subscribes before anyone asks for the current owner, so no change is missed; starts from
    /// the owner at that moment (so `next` reports the first real change, e.g. an open window
    /// closing, without an `owner()` call first).
    pub async fn new(connection: &Connection, name: &'static str) -> zbus::Result<Self> {
        let dbus = DBusProxy::new(connection).await?;
        let changes = dbus
            .receive_name_owner_changed_with_args(&[(0, name)])
            .await
            .ok();
        let mut watch = Self { dbus, name, changes, last: None };
        watch.owner().await; // also drops changes queued before its answer
        Ok(watch)
    }

    /// As if the signal stream could not be set up: the polling fallback.
    #[cfg(test)]
    pub(crate) fn without_signals(mut self) -> Self {
        self.changes = None;
        self
    }

    /// The current owner's unique name (asks the bus).
    pub async fn owner(&mut self) -> Option<String> {
        // Changes queued until the answer are already in it: `next` reports only later ones.
        // Dropping queued ones may drop one newer than the answer, so ask again until none was.
        loop {
            let owner = self.query().await;
            let mut dropped = false;
            if let Some(changes) = self.changes.as_mut() {
                while let Some(Some(_)) = futures_util::FutureExt::now_or_never(changes.next()) {
                    dropped = true;
                }
            }
            if !dropped {
                self.last = owner.clone();
                return owner;
            }
        }
    }

    async fn query(&self) -> Option<String> {
        let name = self.name.try_into().ok()?;
        self.dbus
            .get_name_owner(name)
            .await
            .ok()
            .map(|owner| owner.to_string())
    }

    /// Waits for the next owner change and returns the new owner (`None`: the name is gone).
    /// Without a signal stream it falls back to polling the owner.
    pub async fn next(&mut self) -> Option<String> {
        if let Some(changes) = self.changes.as_mut() {
            while let Some(signal) = changes.next().await {
                if let Ok(args) = signal.args()
                    && args.name().as_str() == self.name
                {
                    let owner = args.new_owner().as_ref().map(|owner| owner.to_string());
                    // A change already seen by `owner()` (queued before it ran) is no change.
                    if owner != self.last {
                        self.last = owner.clone();
                        return owner;
                    }
                }
            }
            self.changes = None; // stream ended: poll from now on
        }
        loop {
            tokio::time::sleep(RETRY).await;
            let owner = self.query().await;
            if owner != self.last {
                self.last = owner.clone();
                return owner;
            }
        }
    }
}

/// Whether the item must (re-)register: a watcher runs and it is not the one we registered with.
pub fn should_register(owner: Option<&str>, registered: Option<&str>) -> bool {
    matches!(owner, Some(owner) if registered != Some(owner))
}

async fn register(connection: &Connection, owner: &str, item: &str) -> bool {
    let Ok(proxy) = zbus::Proxy::new(connection, owner, "/StatusNotifierWatcher", WATCHER).await
    else {
        return false;
    };
    proxy
        .call::<_, _, ()>("RegisterStatusNotifierItem", &(item,))
        .await
        .is_ok()
}

/// Registers `item` with the StatusNotifierWatcher now and again whenever a watcher appears
/// (Plasma started after us, panel/shell restarts). A failed registration is retried.
pub async fn keep_registered(connection: Connection, item: impl Into<String>) {
    let item = item.into();
    let watch = loop {
        match NameWatch::new(&connection, WATCHER).await {
            Ok(watch) => break watch,
            Err(_) => tokio::time::sleep(RETRY).await,
        }
    };
    register_loop(connection, watch, &item).await;
}

async fn register_loop(connection: Connection, mut watch: NameWatch, item: &str) {
    let mut owner = watch.owner().await;
    let mut registered: Option<String> = None;
    loop {
        if owner.is_none() {
            registered = None;
        } else if should_register(owner.as_deref(), registered.as_deref()) {
            let current = owner.clone().unwrap_or_default();
            // A watcher that never answers (stalled, or lost its name but kept its connection)
            // must not hold us: give up after REGISTER_TIMEOUT, or at once when the owner changes.
            tokio::select! {
                done = tokio::time::timeout(REGISTER_TIMEOUT, register(&connection, &current, item)) => {
                    if done == Ok(true) {
                        registered = Some(current);
                    }
                }
                next = watch.next() => {
                    owner = next;
                    continue;
                }
            }
        }
        owner = if should_register(owner.as_deref(), registered.as_deref()) {
            // Retry: ask the bus again, the owner that refused may be gone by now.
            tokio::select! {
                next = watch.next() => next,
                _ = tokio::time::sleep(RETRY) => watch.owner().await,
            }
        } else {
            watch.next().await
        };
    }
}

/// Device, inode, size and modification time (ns) of a file; `None` while it is missing.
type Stamp = Option<(u64, u64, u64, SystemTime)>;

/// Remembers a file's stamp; `changed` is true only after the file changed (appeared,
/// vanished, was written or replaced, also within one clock tick).
pub struct FileStamp {
    path: PathBuf,
    stamp: Stamp,
}

impl FileStamp {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        let stamp = Self::read(&path);
        Self { path, stamp }
    }
    fn read(path: &std::path::Path) -> Stamp {
        use std::os::unix::fs::MetadataExt;
        let meta = std::fs::metadata(path).ok()?;
        Some((meta.dev(), meta.ino(), meta.size(), meta.modified().ok()?))
    }
    pub fn changed(&mut self) -> bool {
        let stamp = Self::read(&self.path);
        if stamp == self.stamp {
            return false;
        }
        self.stamp = stamp;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[test]
    fn registers_only_with_a_new_watcher() {
        assert!(!should_register(None, None));
        assert!(!should_register(None, Some(":1.5")));
        assert!(should_register(Some(":1.5"), None));
        assert!(!should_register(Some(":1.5"), Some(":1.5")));
        assert!(should_register(Some(":1.9"), Some(":1.5")));
    }

    #[test]
    fn file_stamp_sees_writes_only() {
        let dir = std::env::temp_dir().join(format!("tray-stamp-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("settings.json");
        let _ = std::fs::remove_file(&file);
        let mut stamp = FileStamp::new(&file);
        assert!(!stamp.changed());
        std::fs::write(&file, "{}").unwrap();
        assert!(stamp.changed());
        assert!(!stamp.changed());
        let later = SystemTime::now() + Duration::from_secs(5);
        std::fs::File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(later)
            .unwrap();
        assert!(stamp.changed());
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(stamp.changed());
    }

    struct FakeWatcher(Arc<Mutex<Vec<String>>>);
    #[zbus::interface(name = "org.kde.StatusNotifierWatcher")]
    impl FakeWatcher {
        fn register_status_notifier_item(&self, item: String) {
            self.0.lock().unwrap().push(item);
        }
    }

    async fn start_watcher(address: &str, seen: Arc<Mutex<Vec<String>>>) -> Connection {
        zbus::connection::Builder::address(address)
            .unwrap()
            .serve_at("/StatusNotifierWatcher", FakeWatcher(seen))
            .unwrap()
            .name(WATCHER)
            .unwrap()
            .build()
            .await
            .unwrap()
    }

    async fn wait_for(seen: &Arc<Mutex<Vec<String>>>, count: usize) -> bool {
        for _ in 0..100 {
            if seen.lock().unwrap().len() >= count {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        false
    }

    use crate::test_bus::private_bus;

    async fn plain(address: &str) -> Connection {
        zbus::connection::Builder::address(address).unwrap().build().await.unwrap()
    }

    /// Polling fallback: a watcher name whose owner dies before the registration (here one
    /// that never answers it) must not keep the tray retrying that dead owner for good.
    #[tokio::test(flavor = "current_thread")]
    async fn fallback_registers_with_the_next_watcher() {
        let Some((_bus, address)) = private_bus() else { return };
        let dead = plain(&address).await;
        dead.request_name(WATCHER).await.unwrap();
        let tray = plain(&address).await;
        let watch = NameWatch::new(&tray, WATCHER).await.unwrap().without_signals();
        let task = tokio::spawn(register_loop(tray, watch, "test.Tray"));
        tokio::time::sleep(Duration::from_millis(300)).await;
        dead.close().await.unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let _watcher = start_watcher(&address, seen.clone()).await;
        let mut ok = false;
        for _ in 0..80 {
            if !seen.lock().unwrap().is_empty() {
                ok = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        task.abort();
        assert!(ok, "never registered with the new watcher");
    }

    /// Polling fallback: `next` returns only when the owner really changed.
    #[tokio::test(flavor = "current_thread")]
    async fn fallback_next_waits_for_a_change() {
        let Some((_bus, address)) = private_bus() else { return };
        let me = plain(&address).await;
        let mut watch = NameWatch::new(&me, "test.Window").await.unwrap().without_signals();
        assert_eq!(watch.owner().await, None);
        let quiet = tokio::time::timeout(Duration::from_secs(5), watch.next()).await;
        assert!(quiet.is_err(), "woke up without a change: {quiet:?}");
        let window = plain(&address).await;
        window.request_name("test.Window").await.unwrap();
        let owner = tokio::time::timeout(Duration::from_secs(5), watch.next()).await;
        assert_eq!(owner.unwrap(), window.unique_name().map(|n| n.to_string()));
    }

    #[test]
    fn file_stamp_sees_a_replacement_with_the_same_mtime() {
        let dir = std::env::temp_dir().join(format!("tray-stamp-same-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("settings.json");
        std::fs::write(&file, "{}").unwrap();
        let mut stamp = FileStamp::new(&file);
        let modified = std::fs::metadata(&file).unwrap().modified().unwrap();
        // Atomic save within the same clock tick: new inode and size, same mtime.
        let temp = dir.join("settings.json.tmp");
        std::fs::write(&temp, "{\"language\":\"de\"}").unwrap();
        std::fs::File::options().write(true).open(&temp).unwrap().set_modified(modified).unwrap();
        std::fs::rename(&temp, &file).unwrap();
        let changed = stamp.changed();
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(changed, "same-mtime replacement missed");
    }

    struct StalledWatcher;
    #[zbus::interface(name = "org.kde.StatusNotifierWatcher")]
    impl StalledWatcher {
        async fn register_status_notifier_item(&self, _item: String) {
            std::future::pending::<()>().await
        }
    }

    /// A watcher that never answers and then loses its name (its connection stays) must not
    /// keep the tray from registering with the one that replaces it.
    #[tokio::test(flavor = "current_thread")]
    async fn a_stalled_watcher_does_not_block_its_replacement() {
        let Some((_bus, address)) = private_bus() else { return };
        let stalled = zbus::connection::Builder::address(address.as_str())
            .unwrap()
            .serve_at("/StatusNotifierWatcher", StalledWatcher)
            .unwrap()
            .name(WATCHER)
            .unwrap()
            .build()
            .await
            .unwrap();
        let tray = plain(&address).await;
        let task = tokio::spawn(keep_registered(tray, "test.Tray"));
        tokio::time::sleep(Duration::from_millis(300)).await;
        stalled.release_name(WATCHER).await.unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let _watcher = start_watcher(&address, seen.clone()).await;
        let ok = wait_for(&seen, 1).await; // 2 s
        task.abort();
        assert!(ok, "still waiting for the stalled watcher");
    }

    /// Against a private bus: registers with a running watcher, and again after the watcher
    /// is restarted (panel restart), without polling.
    #[tokio::test(flavor = "current_thread")]
    async fn re_registers_when_the_watcher_comes_back() {
        let Some((_bus, address)) = private_bus() else { return };
        let seen = Arc::new(Mutex::new(Vec::new()));
        let watcher = start_watcher(&address, seen.clone()).await;
        let tray = zbus::connection::Builder::address(address.as_str())
            .unwrap()
            .build()
            .await
            .unwrap();
        let task = tokio::spawn(keep_registered(tray, "test.Tray"));
        assert!(wait_for(&seen, 1).await, "first registration");
        watcher.close().await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(seen.lock().unwrap().len(), 1);
        let _watcher = start_watcher(&address, seen.clone()).await;
        assert!(wait_for(&seen, 2).await, "registration after restart");
        assert_eq!(*seen.lock().unwrap(), vec!["test.Tray", "test.Tray"]);
        task.abort();
    }

    /// A change `owner()` already saw (its signal was queued before) is not reported again.
    #[tokio::test(flavor = "current_thread")]
    async fn next_skips_a_change_owner_already_saw() {
        let Some((_bus, address)) = private_bus() else { return };
        let me = plain(&address).await;
        let mut watch = NameWatch::new(&me, "test.Watched").await.unwrap();
        let other = plain(&address).await;
        other.request_name("test.Watched").await.unwrap();
        let seen = watch.owner().await;
        assert!(seen.is_some());
        let next = tokio::time::timeout(Duration::from_millis(500), watch.next()).await;
        assert!(next.is_err(), "reported the seen owner again: {next:?}");
        other.release_name("test.Watched").await.unwrap();
        let gone = tokio::time::timeout(Duration::from_secs(2), watch.next()).await.unwrap();
        assert_eq!(gone, None);
        // Several changes queued before owner() (gone, then a new owner) are not replayed.
        let third = plain(&address).await;
        third.request_name("test.Watched").await.unwrap();
        third.release_name("test.Watched").await.unwrap();
        let fourth = plain(&address).await;
        fourth.request_name("test.Watched").await.unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(watch.owner().await, Some(fourth.unique_name().unwrap().to_string()));
        let next = tokio::time::timeout(Duration::from_millis(500), watch.next()).await;
        assert!(next.is_err(), "replayed an old change: {next:?}");
    }

    /// A watch made while the name is owned reports its owner going away (no owner() first).
    #[tokio::test(flavor = "current_thread")]
    async fn a_new_watch_starts_from_the_current_owner() {
        let Some((_bus, address)) = private_bus() else { return };
        let other = plain(&address).await;
        other.request_name("test.Open").await.unwrap();
        let me = plain(&address).await;
        let mut watch = NameWatch::new(&me, "test.Open").await.unwrap();
        other.release_name("test.Open").await.unwrap();
        let gone = tokio::time::timeout(Duration::from_secs(2), watch.next()).await;
        assert_eq!(gone, Ok(None));
    }
}
