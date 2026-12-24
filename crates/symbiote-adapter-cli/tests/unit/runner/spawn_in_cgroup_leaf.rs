use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use super::super::ports::spawn_in_cgroup_leaf_with_env;
use super::super::spawn_in_cgroup_leaf;
use super::*;
use crate::cgroup::{CgroupControlFile, CgroupLeafName, CgroupV2Fs, CgroupV2Leaf, CgroupV2Root};

static NEXT_ROOT: AtomicU64 = AtomicU64::new(0);

struct TempRoot(PathBuf);

impl TempRoot {
    fn new() -> Option<Self> {
        let seq = NEXT_ROOT.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir()
            .join(format!("symbiote-cgroup-launch-{}-{seq}", std::process::id()));
        std::fs::create_dir(&path).ok()?;
        Some(Self(path))
    }

    fn leaf(&self, procs: ProcsFile) -> Option<CgroupV2Leaf<PlainFileFs>> {
        let root = CgroupV2Root::try_new(self.0.to_str()?).ok()?;
        let name = CgroupLeafName::try_new("leaf").ok()?;
        CgroupV2Leaf::prepare(&root, &name, PlainFileFs(procs)).ok()
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        drop(std::fs::remove_dir_all(&self.0));
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ProcsFile {
    Writable,
    /// Accepts the write but never lists a member.
    Discards,
    /// Rejects the write.
    Rejects,
}

struct PlainFileFs(ProcsFile);

impl CgroupV2Fs for PlainFileFs {
    fn create_leaf_dir(&self, leaf_dir: &Path) -> io::Result<()> {
        std::fs::create_dir(leaf_dir)?;
        let procs = leaf_dir.join("cgroup.procs");
        match self.0 {
            ProcsFile::Writable => std::fs::write(procs, "")?,
            ProcsFile::Discards => std::os::unix::fs::symlink("/dev/null", procs)?,
            ProcsFile::Rejects => std::fs::create_dir(procs)?,
        }
        std::fs::write(leaf_dir.join("cgroup.kill"), "")
    }

    fn remove_leaf_dir(&self, leaf_dir: &Path) -> io::Result<()> {
        std::fs::remove_dir_all(leaf_dir)
    }

    fn control_file_exists(&self, leaf_dir: &Path, file: CgroupControlFile) -> bool {
        leaf_dir.join(file.file_name()).exists()
    }

    fn write_control_file(
        &self,
        leaf_dir: &Path,
        file: CgroupControlFile,
        bytes: &[u8],
    ) -> io::Result<()> {
        std::fs::write(leaf_dir.join(file.file_name()), bytes)
    }

    fn read_control_file(&self, leaf_dir: &Path, file: CgroupControlFile) -> io::Result<String> {
        std::fs::read_to_string(leaf_dir.join(file.file_name()))
    }
}

#[test]
fn provider_starts_inside_the_leaf_with_its_own_pid_and_arguments() {
    let checked = (|| {
        let root = TempRoot::new()?;
        let leaf = root.leaf(ProcsFile::Writable)?;
        let procs = leaf.procs_path();
        // The provider's first action is to read the leaf membership.
        let spec = sample_spec(
            "sh",
            &[
                "-c",
                "read -r m < \"$1\"; printf '%s|%s|%s|%s|%s|' \"$m\" \"$$\" \"$2\" \"$3\" \"$(pwd -P)\"; cat",
                "provider",
                procs.to_str()?,
                "two words; $(false)",
                "",
            ],
            "",
        )?;
        let work = std::fs::canonicalize(&root.0).ok()?;
        let spec = CommandSpec {
            working_dir: WorkingDir::try_new(work.to_str()?.to_owned()).ok(),
            ..spec
        };
        let (mut child, leaf) =
            spawn_in_cgroup_leaf(&spec, &ChildEnvPolicy::minimal(), leaf).ok()?;
        let pid = child.id();
        std::io::Write::write_all(&mut child.stdin.take()?, b"from stdin").ok()?;
        let out = child.wait_with_output().ok()?;
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            format!("{pid}|{pid}|two words; $(false)||{}|from stdin", work.display())
        );
        assert!(out.status.success());
        assert_eq!(leaf.containment_tier(), ContainmentTier::FullContainment);
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn provider_never_runs_when_the_leaf_cannot_be_entered() {
    for procs in [ProcsFile::Rejects, ProcsFile::Discards] {
        let checked = (|| {
            let root = TempRoot::new()?;
            let leaf = root.leaf(procs)?;
            let ran = root.0.join("ran");
            let spec = sample_spec("/bin/sh", &["-c", ": > \"$1\"", "p", ran.to_str()?], "")?;
            let (child, _leaf) =
                spawn_in_cgroup_leaf(&spec, &ChildEnvPolicy::minimal(), leaf).ok()?;
            let out = child.wait_with_output().ok()?;
            assert_eq!(out.status.code(), Some(125));
            assert!(String::from_utf8_lossy(&out.stderr).contains("provider not started"));
            assert!(!ran.exists());
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }
}

#[test]
fn variables_that_run_code_in_the_launcher_are_refused() {
    for name in ["LD_PRELOAD", "SHELLOPTS"] {
        let mut command = std::process::Command::new("/bin/sh");
        let _ = command.env_clear().env("PATH", "/bin");
        assert!(super::super::ports::refuse_launcher_injection(&command).is_ok());
        let _ = command.env(name, "x");
        assert!(
            super::super::ports::refuse_launcher_injection(&command)
                .is_err_and(|err| err.to_string().contains(name))
        );
    }
}

#[test]
fn missing_provider_is_a_spawn_error_and_removes_the_leaf() {
    for program in ["symbiote-no-such-program", "/nonexistent/symbiote", "/etc/hosts", "/etc"] {
        let checked = (|| {
            let root = TempRoot::new()?;
            let leaf = root.leaf(ProcsFile::Writable)?;
            let leaf_dir = leaf.leaf_dir().to_path_buf();
            let spec = sample_spec(program, &[], "")?;
            let spawned = spawn_in_cgroup_leaf(&spec, &ChildEnvPolicy::minimal(), leaf);
            assert_eq!(spawned.err()?.kind(), io::ErrorKind::NotFound);
            assert!(!leaf_dir.exists());
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }
}

#[test]
fn a_forwarded_variable_that_steers_the_launcher_is_a_spawn_error() {
    let checked = (|| {
        let root = TempRoot::new()?;
        let leaf = root.leaf(ProcsFile::Writable)?;
        let leaf_dir = leaf.leaf_dir().to_path_buf();
        let policy = ChildEnvPolicy::minimal()
            .try_with_operational_var(OperationalEnvVarName::try_new("LD_PRELOAD").ok()?)
            .ok()?;
        let parent_env = vec![("LD_PRELOAD".into(), "/tmp/evil.so".into())];
        let spec = sample_spec("/bin/sh", &["-c", ":"], "")?;
        let refused = spawn_in_cgroup_leaf_with_env(&spec, &policy, leaf, parent_env).err()?;
        assert_eq!(refused.kind(), io::ErrorKind::InvalidInput);
        assert!(refused.to_string().contains("LD_PRELOAD"), "{refused}");
        assert!(!leaf_dir.exists());
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn a_used_leaf_or_a_missing_working_directory_is_a_spawn_error() {
    let checked = (|| {
        let policy = ChildEnvPolicy::minimal();
        let spec = sample_spec("/bin/sh", &["-c", ":"], "")?;
        let root = TempRoot::new()?;
        let mut used = root.leaf(ProcsFile::Writable)?;
        assert!(used.enter_by_launcher().is_ok());
        let refused = spawn_in_cgroup_leaf(&spec, &policy, used).err()?;
        assert!(refused.to_string().contains("cannot launch into leaf"), "{refused}");

        let root = TempRoot::new()?;
        let leaf = root.leaf(ProcsFile::Writable)?;
        let leaf_dir = leaf.leaf_dir().to_path_buf();
        let missing = root.0.join("missing").to_str()?.to_owned();
        let spec = CommandSpec { working_dir: WorkingDir::try_new(missing).ok(), ..spec };
        assert!(spec.working_dir.is_some());
        let failed = spawn_in_cgroup_leaf(&spec, &policy, leaf).err()?;
        assert_eq!(failed.kind(), io::ErrorKind::NotFound);
        assert!(!leaf_dir.exists());
        Some(())
    })();
    assert_eq!(checked, Some(()));
}
