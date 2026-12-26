//! A real child process of a test, which is ended also when the test fails.

#![expect(
    clippy::disallowed_methods,
    reason = "tests exercise real OS clocks, threads, or subprocess fixtures"
)]

use core::sync::atomic::{AtomicU64, Ordering};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const LIMIT: Duration = Duration::from_secs(10);

/// A test that takes longer proves nothing, because a child ends by itself after 60 s.
pub const PROVES_NOTHING_AFTER: Duration = Duration::from_secs(30);

static MADE: AtomicU64 = AtomicU64::new(0);

/// The process id that the child wrote, and its end also when an assert fails.
///
/// The name of its folder is used only here, and is in the command line of the child. So this
/// tells the child from another process that got its number later.
pub struct Child {
    folder: PathBuf,
    name: String,
    pid: Option<String>,
}

impl Child {
    /// Make a new folder for the process id, so that no old file can be read.
    pub fn new() -> Option<Self> {
        let since_epoch = SystemTime::now().duration_since(UNIX_EPOCH).ok()?;
        // The clock can show the same time twice.
        let nth = MADE.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let name = format!("symbiote-real-child-{pid}-{}-{nth}-end", since_epoch.as_nanos());
        let folder = std::env::temp_dir().join(&name);
        std::fs::create_dir(&folder).ok()?;
        // From here on the folder is removed, also if the link can't be made.
        let child = Self { folder, name, pid: None };
        std::os::unix::fs::symlink("/bin/sleep", child.sleep()).ok()?;
        Some(child)
    }

    pub fn pid_file(&self) -> PathBuf {
        self.folder.join("pid")
    }

    /// A `sleep` whose command line has the name of the folder.
    pub fn sleep(&self) -> PathBuf {
        self.folder.join("sleep")
    }

    /// Wait until the child has written its whole process id.
    pub fn wait_for_pid(&mut self) -> bool {
        let started = Instant::now();
        while self.pid.is_none() && started.elapsed() < LIMIT {
            self.pid = std::fs::read_to_string(self.pid_file())
                .ok()
                .and_then(|text| text.strip_suffix('\n').map(str::to_owned));
            std::thread::sleep(Duration::from_millis(1));
        }
        self.pid.is_some()
    }

    /// Return the state that `ps` shows for the process, which is empty when it is gone.
    pub fn state(&self) -> Option<String> {
        let shown = Command::new("/bin/ps")
            .args(["-o", "stat=", "-p", self.pid.as_ref()?])
            .output()
            .ok()?;
        let state = String::from_utf8_lossy(&shown.stdout).trim().to_owned();
        (shown.status.success() || (shown.status.code() == Some(1) && state.is_empty()))
            .then_some(state)
    }

    /// Return the whole command line that `ps` shows for the process.
    fn command(&self) -> Option<String> {
        let shown = Command::new("/bin/ps")
            .args(["-ww", "-o", "command=", "-p", self.pid.as_ref()?])
            .output()
            .ok()?;
        Some(String::from_utf8_lossy(&shown.stdout).into_owned())
    }

    /// Return `true` once the process runs the `sleep` of this child, and not its shell any more.
    pub fn sleeps(&self) -> bool {
        let sleep = self.sleep();
        self.command().is_some_and(|command| command.starts_with(sleep.to_string_lossy().as_ref()))
    }

    /// Return `true` when `ps` runs and does not find the process any more.
    pub fn is_gone(&self) -> bool {
        self.state().is_some_and(|state| state.is_empty())
    }
}

impl Drop for Child {
    fn drop(&mut self) {
        // The number may belong to another process by now, so its command line is read first. A
        // child whose number was never learned ends by itself.
        if let Some(pid) = &self.pid
            && self.command().is_some_and(|command| command.contains(&self.name))
        {
            drop(
                Command::new("/bin/kill")
                    .args(["-s", "KILL", "--", pid])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status(),
            );
        }
        drop(std::fs::remove_dir_all(&self.folder));
    }
}
