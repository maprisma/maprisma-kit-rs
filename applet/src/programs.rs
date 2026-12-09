//! The programs a bar icon starts (argv only, never a shell): where to find the app's program,
//! and a started child that is waited for on a thread of its own (no zombie, no blocked panel).
use std::path::{Path, PathBuf};
use std::process::Stdio;

/// The app's program `name`: the one next to the bar's own program (`exe`, a tarball or AppImage
/// install), else `~/.local/bin/<name>` (the link a local install makes), else `name` on PATH.
pub fn find(name: &str, exe: Option<&Path>, home: &Path) -> PathBuf {
    if let Some(sibling) = exe.and_then(Path::parent).map(|dir| dir.join(name))
        && sibling.is_file()
    {
        return sibling;
    }
    let local = home.join(".local/bin").join(name);
    if local.is_file() { local } else { PathBuf::from(name) }
}

/// The app's program for an applet without a sibling (Settings, Playground, Launcher): the path in
/// the environment variable `env_var` when it is set (any value, as given), else the first of
/// `names` that exists in `~/.local/bin` (an older name of the app may follow the current one),
/// else the first name on PATH.
///
/// `env` is the lookup (`|k| std::env::var_os(k)`); `names` must not be empty.
pub fn find_local(
    env_var: &str,
    names: &[&str],
    home: &Path,
    env: impl Fn(&str) -> Option<std::ffi::OsString>,
) -> PathBuf {
    if let Some(path) = env(env_var) {
        return PathBuf::from(path);
    }
    let bin = home.join(".local/bin");
    for name in names {
        if bin.join(name).exists() {
            return bin.join(name);
        }
    }
    PathBuf::from(names.first().copied().unwrap_or_default())
}

/// `HOME` of this process (empty when unset, as the applets always had it).
pub fn home() -> PathBuf {
    PathBuf::from(std::env::var_os("HOME").unwrap_or_default())
}

/// A program with its arguments, started detached from the bar.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Command {
    pub program: PathBuf,
    pub args: Vec<String>,
    /// Also send the child's output nowhere (stdin always is).
    pub quiet: bool,
}

impl Command {
    pub fn new(program: impl Into<PathBuf>, args: &[&str]) -> Self {
        Command { program: program.into(), args: args.iter().map(|a| a.to_string()).collect(), quiet: false }
    }

    /// The same command with its output sent nowhere.
    pub fn quiet(mut self) -> Self {
        self.quiet = true;
        self
    }

    /// Starts it (stdin from /dev/null; stdout and stderr the bar's own unless [`Command::quiet`])
    /// and waits for it on a thread of its own.
    pub fn spawn(&self) -> std::io::Result<()> {
        let mut command = std::process::Command::new(&self.program);
        command.args(&self.args).stdin(Stdio::null());
        if self.quiet {
            command.stdout(Stdio::null()).stderr(Stdio::null());
        }
        let mut child = command.spawn()?;
        std::thread::spawn(move || {
            let _ = child.wait();
        });
        Ok(())
    }

    /// [`Command::spawn`], with a line on stderr when it could not start
    /// (`<who>: could not start <program>: <error>`).
    pub fn spawn_logged(&self, who: &str) {
        if let Err(error) = self.spawn() {
            eprintln!("{who}: could not start {}: {error}", self.program.display());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("kit-applet-programs-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn sibling_then_local_then_path() {
        let root = temp("find");
        let home = root.join("home");
        let bin = root.join("opt/app");
        std::fs::create_dir_all(home.join(".local/bin")).unwrap();
        std::fs::create_dir_all(&bin).unwrap();
        let exe = bin.join("app-applet");
        assert_eq!(find("app", Some(&exe), &home), PathBuf::from("app"));
        std::fs::write(home.join(".local/bin/app"), "").unwrap();
        assert_eq!(find("app", Some(&exe), &home), home.join(".local/bin/app"));
        std::fs::write(bin.join("app"), "").unwrap();
        assert_eq!(find("app", Some(&exe), &home), bin.join("app"));
        assert_eq!(find("app", None, &home), home.join(".local/bin/app"));
        std::fs::create_dir_all(bin.join("dir")).unwrap();
        assert_eq!(find("dir", Some(&exe), &root.join("none")), PathBuf::from("dir"), "a folder is not a program");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn env_then_local_names_then_path() {
        let root = temp("local");
        let no_env = |_: &str| None;
        let names = ["maprisma-settings", "maprisma-manager"];
        assert_eq!(find_local("X", &names, &root, no_env), PathBuf::from("maprisma-settings"));
        std::fs::create_dir_all(root.join(".local/bin")).unwrap();
        std::fs::write(root.join(".local/bin/maprisma-manager"), "").unwrap();
        assert_eq!(find_local("X", &names, &root, no_env), root.join(".local/bin/maprisma-manager"), "the old name");
        std::fs::write(root.join(".local/bin/maprisma-settings"), "").unwrap();
        assert_eq!(find_local("X", &names, &root, no_env), root.join(".local/bin/maprisma-settings"));
        let env = |k: &str| (k == "X").then(|| std::ffi::OsString::from("/opt/s"));
        assert_eq!(find_local("X", &names, &root, env), PathBuf::from("/opt/s"));
        assert_eq!(find_local("X", &[], &root, no_env), PathBuf::from(""));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn commands() {
        let c = Command::new("w", &["--toggle"]);
        assert_eq!(c, Command { program: "w".into(), args: vec!["--toggle".into()], quiet: false });
        assert!(c.clone().quiet().quiet);
        assert!(Command::new("/nonexistent/kit-applet-test", &[]).spawn().is_err());
        Command::new("true", &[]).quiet().spawn().unwrap();
    }
}
