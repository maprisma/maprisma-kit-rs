//! The app's own window from its tray: a click opens it, the next click closes it, "Open"
//! brings an open one to the front. The window owns a well-known bus name and serves a
//! `Close` method; the tray talks to the window's unique connection, so a close never reaches
//! a window that took the name meanwhile.
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use zbus::Connection;

/// How the tray reaches the window and starts it.
#[derive(Clone, Debug)]
pub struct AppWindow {
    /// The window's well-known bus name.
    pub bus: String,
    /// Object path and interface of its `Close` method.
    pub path: String,
    pub interface: String,
    /// The program that opens the window, with its arguments (e.g. `--window`).
    pub program: PathBuf,
    pub args: Vec<String>,
    launch: Arc<Mutex<Launch>>,
}

/// The window program this tray started last, while it has not shown up on the bus yet.
#[derive(Debug, Default)]
struct Launch {
    /// Counts starts, so only the matching child's exit clears `running`.
    count: u64,
    running: Option<(u64, Instant)>,
}

impl Launch {
    fn begin(&mut self) -> u64 {
        self.count += 1;
        self.running = Some((self.count, Instant::now()));
        self.count
    }
    /// Start `count`'s program ended: only it clears the record (not an older one's exit).
    fn ended(&mut self, count: u64) {
        if self.running.is_some_and(|(n, _)| n == count) {
            self.running = None;
        }
    }
    /// The window showed up or was closed: the start is over.
    fn settled(&mut self) {
        self.running = None;
    }
    /// Start `count`'s window showed up on the bus: that start is over (not a newer one).
    fn claimed(&mut self, count: u64) {
        self.ended(count);
    }
}

/// How long a window this tray just started gets to claim its name: clicks meanwhile wait for
/// it (at most this long after the start, not after the click).
const CLAIM: Duration = Duration::from_secs(2);
const CLAIM_STEP: Duration = Duration::from_millis(50);
/// A started window that has not claimed its name this long after its start is not started a
/// second time (a slow cold start); after it, a click starts the program again.
const START_LIMIT: Duration = Duration::from_secs(15);
/// How long `Close` may take (zbus calls have no time limit of their own).
const CLOSE_LIMIT: Duration = Duration::from_secs(2);

impl AppWindow {
    /// The window of this app: `program` next to the tray's own program, started with `args`.
    pub fn sibling(bus: &str, path: &str, interface: &str, program: &str, args: &[&str]) -> Self {
        let program = std::env::current_exe()
            .map(|exe| exe.with_file_name(program))
            .unwrap_or_else(|_| PathBuf::from(program));
        Self::new(bus, path, interface, program, args)
    }

    pub fn new(bus: &str, path: &str, interface: &str, program: PathBuf, args: &[&str]) -> Self {
        Self {
            bus: bus.into(),
            path: path.into(),
            interface: interface.into(),
            program,
            args: args.iter().map(|a| a.to_string()).collect(),
            launch: Arc::new(Mutex::new(Launch::default())),
        }
    }

    /// The open window's unique connection. A window this tray just started gets up to
    /// [`CLAIM`] to claim its name, so a second click while it starts closes it instead of
    /// being lost.
    pub async fn owner(&self, connection: &Connection) -> Option<zbus::names::OwnedUniqueName> {
        let dbus = zbus::fdo::DBusProxy::new(connection).await.ok()?;
        let name: zbus::names::BusName<'_> = self.bus.as_str().try_into().ok()?;
        loop {
            if let Ok(owner) = dbus.get_name_owner(name.clone()).await {
                self.lock().settled();
                return Some(owner);
            }
            if !self.started_within(CLAIM) {
                return None;
            }
            tokio::time::sleep(CLAIM_STEP).await;
        }
    }

    /// Whether a window program this tray started is still running and was started at most
    /// `limit` ago.
    fn started_within(&self, limit: Duration) -> bool {
        self.lock().running.is_some_and(|(_, at)| at.elapsed() < limit)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Launch> {
        self.launch.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Whether the window is open (waits for a window this tray just started).
    pub async fn is_open(&self, connection: &Connection) -> bool {
        self.owner(connection).await.is_some()
    }

    /// A tray click: closes an open window, else starts it.
    pub async fn toggle(&self, connection: &Connection) {
        match self.owner(connection).await {
            Some(owner) => self.close_owner(connection, owner.as_str()).await,
            None => self.start(connection),
        }
    }

    /// "Open": brings an open (maybe minimized) window to the front, else starts it.
    pub async fn open(&self, connection: &Connection) {
        match self.owner(connection).await {
            Some(owner) => maprisma_present(connection, owner.as_str()).await,
            None => self.start(connection),
        }
    }

    /// Brings the window with this unique connection to the front (for apps that call the
    /// window themselves first, e.g. a `Show` method, and then raise that same window).
    pub async fn raise(&self, connection: &Connection, owner: &str) {
        maprisma_present(connection, owner).await;
    }

    /// Closes the window when it is open.
    pub async fn close(&self, connection: &Connection) {
        if let Some(owner) = self.owner(connection).await {
            self.close_owner(connection, owner.as_str()).await;
        }
    }

    /// A hanging window must not stop the tray: the call gets [`CLOSE_LIMIT`].
    async fn close_owner(&self, connection: &Connection, owner: &str) {
        self.lock().settled();
        let call = async {
            let proxy = zbus::Proxy::new(connection, owner, self.path.as_str(), self.interface.as_str()).await?;
            proxy.call::<_, _, ()>("Close", &()).await
        };
        let _ = tokio::time::timeout(CLOSE_LIMIT, call).await;
    }

    /// Starts the window's program and reaps it (on tokio, no extra thread). Not again while
    /// the one started last still runs and is younger than [`START_LIMIT`] (a slow start).
    fn start(&self, connection: &Connection) {
        let mut launch = self.lock();
        if launch.running.is_some_and(|(_, at)| at.elapsed() < START_LIMIT) {
            return;
        }
        let Ok(mut child) = tokio::process::Command::new(&self.program)
            .args(&self.args)
            .stdin(std::process::Stdio::null())
            .spawn()
        else {
            return;
        };
        let count = launch.begin();
        drop(launch);
        let shared = self.launch.clone();
        let (connection, bus) = (connection.clone(), self.bus.clone());
        tokio::spawn(async move {
            // The start is over when the window claims its name (however it is closed later)
            // or when its program ends.
            tokio::select! {
                _ = child.wait() => {}
                true = claimed(&connection, &bus) => {
                    shared.lock().unwrap_or_else(|e| e.into_inner()).claimed(count);
                    let _ = child.wait().await;
                }
            }
            shared.lock().unwrap_or_else(|e| e.into_inner()).ended(count);
        });
    }
}

/// Waits (up to [`START_LIMIT`]) until `bus` has an owner; `false` when it never got one.
async fn claimed(connection: &Connection, bus: &str) -> bool {
    let Ok(dbus) = zbus::fdo::DBusProxy::new(connection).await else { return false };
    let Ok(name) = zbus::names::BusName::try_from(bus) else { return false };
    let begun = Instant::now();
    while begun.elapsed() < START_LIMIT {
        if dbus.get_name_owner(name.clone()).await.is_ok() {
            return true;
        }
        tokio::time::sleep(CLAIM_STEP * 2).await;
    }
    false
}

/// Raising a window: the kit's `present` (Hyprland focus, KWin script) when built with it.
#[cfg(feature = "present")]
async fn maprisma_present(connection: &Connection, owner: &str) {
    maprisma_kit::present::present(connection, owner).await;
}

#[cfg(not(feature = "present"))]
async fn maprisma_present(_connection: &Connection, _owner: &str) {}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    struct Window {
        closed: Arc<AtomicBool>,
    }
    #[zbus::interface(name = "test.Window")]
    impl Window {
        fn close(&self) {
            self.closed.store(true, Ordering::Relaxed);
        }
    }

    /// A window whose `Close` never answers.
    struct Stuck;
    #[zbus::interface(name = "test.Window")]
    impl Stuck {
        async fn close(&self) {
            std::future::pending::<()>().await;
        }
    }

    async fn connect(address: &str) -> Connection {
        zbus::connection::Builder::address(address).unwrap().build().await.unwrap()
    }

    async fn serve<T: zbus::object_server::Interface>(address: &str, window: T) -> Connection {
        zbus::connection::Builder::address(address)
            .unwrap()
            .serve_at("/Window", window)
            .unwrap()
            .name("test.App.Window")
            .unwrap()
            .build()
            .await
            .unwrap()
    }

    fn marker(name: &str) -> PathBuf {
        let marker = std::env::temp_dir().join(format!("kit-tray-{name}-{}", std::process::id()));
        let _ = std::fs::remove_file(&marker);
        marker
    }

    #[tokio::test(flavor = "current_thread")]
    async fn toggle_closes_the_open_window_and_starts_a_missing_one() {
        let Some((_bus, address)) = crate::test_bus::private_bus() else { return };
        let tray = connect(&address).await;
        let marker = marker("window");
        let window = AppWindow::new("test.App.Window", "/Window", "test.Window", PathBuf::from("touch"), &[marker.to_str().unwrap()]);
        // Nothing open: toggle starts the program.
        window.toggle(&tray).await;
        for _ in 0..40 {
            if marker.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(marker.exists(), "program not started");
        std::fs::remove_file(&marker).unwrap();
        // An open window: toggle calls its Close.
        let closed = Arc::new(AtomicBool::new(false));
        let _app = serve(&address, Window { closed: closed.clone() }).await;
        assert!(window.is_open(&tray).await);
        window.toggle(&tray).await;
        assert!(closed.load(Ordering::Relaxed));
        assert!(!marker.exists(), "no second start while open");
    }

    /// A window that starts slowly (no name after [`CLAIM`]) is not started a second time.
    #[tokio::test(flavor = "current_thread")]
    async fn a_slow_start_is_not_started_twice() {
        let Some((_bus, address)) = crate::test_bus::private_bus() else { return };
        let tray = connect(&address).await;
        let marker = marker("slow");
        let script = format!("echo x >> '{}'; sleep 3", marker.display());
        let window = AppWindow::new("test.App.Window", "/Window", "test.Window", PathBuf::from("sh"), &["-c", &script]);
        window.toggle(&tray).await;
        window.toggle(&tray).await; // waits out CLAIM, then must not start again
        tokio::time::sleep(Duration::from_millis(200)).await;
        let starts = std::fs::read_to_string(&marker).unwrap_or_default().lines().count();
        let _ = std::fs::remove_file(&marker);
        assert_eq!(starts, 1);
    }

    /// An older start's exit leaves a newer start's record; a window seen on the bus ends it.
    #[test]
    fn only_the_matching_start_is_cleared() {
        let mut launch = Launch::default();
        let first = launch.begin();
        let second = launch.begin();
        launch.ended(first);
        assert_eq!(launch.running.map(|(n, _)| n), Some(second));
        launch.ended(second);
        assert!(launch.running.is_none());
        launch.begin();
        launch.settled();
        assert!(launch.running.is_none());
    }

    /// A click waits for a started window until [`CLAIM`] after the start, not after the click.
    #[tokio::test(flavor = "current_thread")]
    async fn the_claim_wait_counts_from_the_start() {
        let Some((_bus, address)) = crate::test_bus::private_bus() else { return };
        let tray = connect(&address).await;
        let window = AppWindow::new("test.App.Window", "/Window", "test.Window", PathBuf::from("sleep"), &["4"]);
        window.start(&tray);
        tokio::time::sleep(Duration::from_millis(1500)).await;
        let begun = Instant::now();
        assert!(!window.is_open(&tray).await);
        let waited = begun.elapsed();
        assert!(waited < Duration::from_millis(1000), "waited {waited:?}");
        assert!(waited >= Duration::from_millis(300), "did not wait at all: {waited:?}");
    }

    /// A window that showed up and went away again is started anew by the next click, even
    /// while its program still ends.
    #[tokio::test(flavor = "current_thread")]
    async fn a_closed_window_starts_again_while_its_program_ends() {
        let Some((_bus, address)) = crate::test_bus::private_bus() else { return };
        let tray = connect(&address).await;
        let marker = marker("again");
        let script = format!("echo x >> '{}'; sleep 3", marker.display());
        let window = AppWindow::new("test.App.Window", "/Window", "test.Window", PathBuf::from("sh"), &["-c", &script]);
        window.start(&tray);
        let closed = Arc::new(AtomicBool::new(false));
        let app = serve(&address, Window { closed: closed.clone() }).await;
        // The tray doesn't ask meanwhile (the window is closed with its own close button).
        tokio::time::sleep(Duration::from_millis(400)).await;
        drop(app); // the window went away; its program (sleep) still runs
        tokio::time::sleep(Duration::from_millis(200)).await;
        window.toggle(&tray).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        let starts = std::fs::read_to_string(&marker).unwrap_or_default().lines().count();
        let _ = std::fs::remove_file(&marker);
        assert_eq!(starts, 2);
    }

    /// With nothing started, a missing window is reported at once (no [`CLAIM`] wait).
    #[tokio::test(flavor = "current_thread")]
    async fn no_wait_without_a_start() {
        let Some((_bus, address)) = crate::test_bus::private_bus() else { return };
        let tray = connect(&address).await;
        let window = AppWindow::new("test.App.Window", "/Window", "test.Window", PathBuf::from("true"), &[]);
        let begun = Instant::now();
        assert!(!window.is_open(&tray).await);
        assert!(begun.elapsed() < Duration::from_millis(500));
    }

    /// A window that never answers `Close` holds the tray up for [`CLOSE_LIMIT`] at most.
    #[tokio::test(flavor = "current_thread")]
    async fn a_stuck_window_does_not_stop_the_tray() {
        let Some((_bus, address)) = crate::test_bus::private_bus() else { return };
        let tray = connect(&address).await;
        let _app = serve(&address, Stuck).await;
        let window = AppWindow::new("test.App.Window", "/Window", "test.Window", PathBuf::from("true"), &[]);
        let begun = Instant::now();
        tokio::time::timeout(CLOSE_LIMIT * 3, window.close(&tray)).await.expect("close hung");
        assert!(begun.elapsed() >= CLOSE_LIMIT - Duration::from_millis(100));
    }
}
