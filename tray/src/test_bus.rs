//! A private dbus-daemon for the bus tests, ended when dropped (also when a test fails).

pub struct Bus(std::process::Child);

impl Drop for Bus {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// The daemon and its address; `None` (the test is skipped, with a note) without dbus-daemon.
pub fn private_bus() -> Option<(Bus, String)> {
    let started = std::process::Command::new("dbus-daemon")
        .args(["--session", "--nofork", "--print-address"])
        .stdout(std::process::Stdio::piped())
        .spawn();
    let Ok(mut daemon) = started else {
        eprintln!("dbus-daemon not available: bus test skipped");
        return None;
    };
    let stdout = daemon.stdout.take();
    let bus = Bus(daemon);
    let mut address = String::new();
    std::io::BufRead::read_line(&mut std::io::BufReader::new(stdout?), &mut address).ok()?;
    Some((bus, address.trim().to_string()))
}
