//! The app's own window from its tray: a click opens it, the next click closes it, "Open"
//! brings an open one to the front. The window owns a well-known bus name and serves a
//! `Close` method; the tray talks to the window's unique connection, so a close never reaches
//! a window that took the name meanwhile.
use std::path::PathBuf;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;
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
    started: Arc<AtomicBool>,
}

/// How long a window this tray just started gets to claim its name.
const CLAIM: Duration = Duration::from_secs(2);
const CLAIM_STEP: Duration = Duration::from_millis(50);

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
            started: Arc::new(AtomicBool::new(false)),
        }
    }

    /// The open window's unique connection. A window this tray just started gets up to
    /// [`CLAIM`] to claim its name, so a second click while it starts closes it instead of
    /// being lost.
    pub async fn owner(&self, connection: &Connection) -> Option<zbus::names::OwnedUniqueName> {
        let dbus = zbus::fdo::DBusProxy::new(connection).await.ok()?;
        let name: zbus::names::BusName<'_> = self.bus.as_str().try_into().ok()?;
        for _ in 0..(CLAIM.as_millis() / CLAIM_STEP.as_millis()) {
            if let Ok(owner) = dbus.get_name_owner(name.clone()).await {
                return Some(owner);
            }
            if !self.started.load(Ordering::Relaxed) {
                return None;
            }
            tokio::time::sleep(CLAIM_STEP).await;
        }
        None
    }

    /// Whether the window is open (or being started by this tray).
    pub async fn is_open(&self, connection: &Connection) -> bool {
        self.owner(connection).await.is_some()
    }

    /// A tray click: closes an open window, else starts it.
    pub async fn toggle(&self, connection: &Connection) {
        match self.owner(connection).await {
            Some(owner) => self.close_owner(connection, owner.as_str()).await,
            None => self.start(),
        }
    }

    /// "Open": brings an open (maybe minimized) window to the front, else starts it.
    pub async fn open(&self, connection: &Connection) {
        match self.owner(connection).await {
            Some(owner) => maprisma_present(connection, owner.as_str()).await,
            None => self.start(),
        }
    }

    /// Closes the window when it is open.
    pub async fn close(&self, connection: &Connection) {
        if let Some(owner) = self.owner(connection).await {
            self.close_owner(connection, owner.as_str()).await;
        }
    }

    async fn close_owner(&self, connection: &Connection, owner: &str) {
        if let Ok(proxy) = zbus::Proxy::new(connection, owner, self.path.as_str(), self.interface.as_str()).await {
            let _ = proxy.call::<_, _, ()>("Close", &()).await;
        }
    }

    /// Starts the window's program and reaps it (on tokio, no extra thread).
    fn start(&self) {
        let Ok(mut child) = tokio::process::Command::new(&self.program)
            .args(&self.args)
            .stdin(std::process::Stdio::null())
            .spawn()
        else {
            return;
        };
        self.started.store(true, Ordering::Relaxed);
        let started = self.started.clone();
        tokio::spawn(async move {
            let _ = child.wait().await;
            started.store(false, Ordering::Relaxed);
        });
    }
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

    struct Window {
        closed: Arc<AtomicBool>,
    }
    #[zbus::interface(name = "test.Window")]
    impl Window {
        fn close(&self) {
            self.closed.store(true, Ordering::Relaxed);
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn toggle_closes_the_open_window_and_starts_a_missing_one() {
        let Ok(mut daemon) = std::process::Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--print-address"])
            .stdout(std::process::Stdio::piped())
            .spawn()
        else {
            return;
        };
        let mut address = String::new();
        std::io::BufRead::read_line(&mut std::io::BufReader::new(daemon.stdout.take().unwrap()), &mut address).unwrap();
        let connect = || async { zbus::connection::Builder::address(address.trim()).unwrap().build().await.unwrap() };
        let tray = connect().await;
        let marker = std::env::temp_dir().join(format!("kit-tray-window-{}", std::process::id()));
        let _ = std::fs::remove_file(&marker);
        let window = AppWindow::new(
            "test.App.Window",
            "/Window",
            "test.Window",
            PathBuf::from("touch"),
            &[marker.to_str().unwrap()],
        );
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
        let app = zbus::connection::Builder::address(address.trim())
            .unwrap()
            .serve_at("/Window", Window { closed: closed.clone() })
            .unwrap()
            .name("test.App.Window")
            .unwrap()
            .build()
            .await
            .unwrap();
        assert!(window.is_open(&tray).await);
        window.toggle(&tray).await;
        assert!(closed.load(Ordering::Relaxed));
        assert!(!marker.exists(), "no second start while open");
        drop(app);
        let _ = daemon.kill();
        let _ = daemon.wait();
    }
}
