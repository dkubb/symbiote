use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use super::check_no_personal_paths;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);
const MAX_TEMP_DIR_ATTEMPTS: usize = 64;

pub(in super::super) struct TempDir {
    pub(in super::super) path: PathBuf,
}

impl TempDir {
    pub(super) fn new(label: &str) -> Result<Self, String> {
        Self::create_in(&std::env::temp_dir(), label, &TEMP_COUNTER, MAX_TEMP_DIR_ATTEMPTS)
    }

    fn create_in(
        base: &Path,
        label: &str,
        counter: &AtomicU64,
        max_attempts: usize,
    ) -> Result<Self, String> {
        let pid = std::process::id();
        for _ in 0..max_attempts {
            let id = counter.fetch_add(1, Ordering::Relaxed);
            let path = base.join(format!("symbiote-xtask-{label}-{pid}-{id}"));
            match fs::create_dir(&path) {
                Ok(()) => return Ok(Self { path }),
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                Err(err) => {
                    return Err(format!("failed to create temp dir `{}`: {err}", path.display()));
                }
            }
        }
        Err(format!(
            "failed to create exclusive temp dir under `{}` after {max_attempts} attempts",
            base.display()
        ))
    }

    pub(super) fn write(&self, rel: &str, content: &str) -> Result<(), String> {
        self.write_bytes(rel, content.as_bytes())
    }

    pub(super) fn write_bytes(&self, rel: &str, content: &[u8]) -> Result<(), String> {
        let target = self.path.join(rel);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)
                .map_err(|err| format!("failed to create parent `{}`: {err}", parent.display()))?;
        }
        fs::write(&target, content)
            .map_err(|err| format!("failed to write `{}`: {err}", target.display()))
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        drop(fs::remove_dir_all(&self.path));
    }
}

pub(super) fn sample_verin_lockfile(rev: &str) -> String {
    let src = format!("git+https://github.com/dkubb/verin.git?rev={rev}#{rev}");
    format!(
        "version = 4\n\n[[package]]\nname = \"verin\"\nversion = \"0.0.0\"\nsource = \"{src}\"\n\n[[package]]\nname = \"verin-core\"\nversion = \"0.0.0\"\nsource = \"{src}\"\n\n[[package]]\nname = \"verin-macros\"\nversion = \"0.0.0\"\nsource = \"{src}\"\n\n[[package]]\nname = \"verin-macros-impl\"\nversion = \"0.0.0\"\nsource = \"{src}\"\n"
    )
}

pub(super) fn setup_composition_root_fixture(label: &str) -> Result<TempDir, String> {
    let dir = TempDir::new(label)?;
    dir.write("crates/demo-rt/Cargo.toml", "[package]\nname = \"demo-rt\"\n")?;
    dir.write("crates/demo-rt/src/lib.rs", "pub mod clock;\npub use clock::SystemClock;\n")?;
    dir.write(
        "crates/demo-rt/src/clock.rs",
        concat!(
            "pub trait ClockPort { fn now(&self) -> u64; }\n",
            "#[derive(Clone)]\n",
            "pub struct SystemClock;\n",
            "impl SystemClock {\n",
            "    pub fn new() -> Self { SystemClock }\n",
            "    pub fn read_readonly() -> u64 { 0 }\n",
            "}\n",
            "impl ClockPort for SystemClock {\n",
            "    fn now(&self) -> u64 { 0 }\n",
            "}\n",
        ),
    )?;
    dir.write("crates/demo-cli/Cargo.toml", "[package]\nname = \"demo-cli\"\n")?;
    dir.write(
        "crates/demo-cli/src/lib.rs",
        "pub mod runner;\npub use runner::StdProcessRunner;\n",
    )?;
    dir.write(
        "crates/demo-cli/src/runner.rs",
        "pub struct StdProcessRunner;\nimpl StdProcessRunner { pub fn new() -> Self { Self } }\n",
    )?;
    dir.write("crates/demo-core/Cargo.toml", "[package]\nname = \"demo-core\"\n")?;
    dir.write(
        "crates/demo-core/src/lib.rs",
        concat!(
            "use demo_rt::SystemClock;\n",
            "pub struct Service<C = SystemClock>(C);\n",
            "pub fn accept_clock(clock: &SystemClock) -> u64 {\n",
            "    #[cfg(test)]\n",
            "    demo_rt::SystemClock::new();\n",
            "    #[cfg(any())]\n",
            "    demo_cli::StdProcessRunner::new();\n",
            "    match 0u8 {\n",
            "        #[cfg(test)]\n",
            "        1 => { let _ = demo_rt::SystemClock::new(); }\n",
            "        _ => {}\n",
            "    }\n",
            "    let _ = SystemClock::read_readonly();\n",
            "    <SystemClock as demo_rt::clock::ClockPort>::now(clock)\n",
            "}\n",
            "#[cfg(test)]\n",
            "mod tests {\n",
            "    use demo_rt::SystemClock;\n",
            "    use demo_cli::StdProcessRunner;\n",
            "    fn ok_in_cfg_test() {\n",
            "        let _ = SystemClock::new();\n",
            "        let _ = StdProcessRunner::new();\n",
            "    }\n",
            "}\n",
        ),
    )?;
    dir.write(
        "crates/demo-core/tests/integration.rs",
        "fn ok_in_tests_dir() { let _ = demo_rt::SystemClock::new(); }\n",
    )?;
    dir.write("apps/demo-app/Cargo.toml", "[package]\nname = \"demo-app\"\n")?;
    dir.write(
        "apps/demo-app/src/lib.rs",
        concat!(
            "use demo_rt::SystemClock;\n",
            "use demo_cli::StdProcessRunner;\n",
            "pub fn wire() {\n",
            "    let _ = SystemClock::new();\n",
            "    let _ = StdProcessRunner::new();\n",
            "}\n",
        ),
    )?;
    Ok(dir)
}

#[test]
fn temp_dir_preserves_preexisting_marker_on_collision_and_early_error() -> Result<(), String> {
    let sandbox = TempDir::new("collision-sandbox")?;
    let pid = std::process::id();
    let colliding = sandbox.path.join(format!("symbiote-xtask-audit-{pid}-0"));
    let marker = colliding.join("owner");
    fs::create_dir(&colliding).map_err(|err| err.to_string())?;
    fs::write(&marker, b"previous owner").map_err(|err| err.to_string())?;

    // 1. Early-error startup (exhausted retry budget): Drop is never armed.
    assert!(TempDir::create_in(&sandbox.path, "audit", &AtomicU64::new(0), 1).is_err());
    assert_eq!(fs::read_to_string(&marker).ok().as_deref(), Some("previous owner"));

    // 2. Normal completion: retries past colliding candidate, cleans only owned dir.
    let owned = TempDir::create_in(&sandbox.path, "audit", &AtomicU64::new(0), 4)?;
    let owned_path = owned.path.clone();
    assert_ne!(owned_path, colliding);
    owned.write("crates/demo/src/lib.rs", "pub fn ok() {}\n")?;
    assert_eq!(check_no_personal_paths(&owned.path), Ok(()));
    drop(owned);
    assert!(!owned_path.exists());
    assert_eq!(fs::read_to_string(&marker).ok().as_deref(), Some("previous owner"));

    // 3. Early-error exit after exclusive creation (check fails): owned dir cleaned up,
    //    colliding pre-existing marker preserved.
    let owned_err = TempDir::create_in(&sandbox.path, "audit", &AtomicU64::new(0), 4)?;
    let err_path = owned_err.path.clone();
    owned_err.write(
        "crates/demo/src/lib.rs",
        concat!("const P: &str = \"", "/", "Users", "/alice/dev\";\n"),
    )?;
    assert!(check_no_personal_paths(&owned_err.path).is_err());
    drop(owned_err);
    assert!(!err_path.exists());
    assert_eq!(fs::read_to_string(&marker).ok().as_deref(), Some("previous owner"));
    Ok(())
}
