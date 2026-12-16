use core::num::NonZeroU32;
use core::str::FromStr;
use std::collections::{BTreeMap, VecDeque};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use verin::ClosedSet as _;

use super::{
    CgroupControlFile, CgroupLeafName, CgroupLeafState, CgroupProcsState, CgroupV2Error,
    CgroupV2Fs, CgroupV2Leaf, CgroupV2Root, MAX_CGROUP_LEAF_NAME_BYTES, MAX_CGROUP_V2_ROOT_BYTES,
    OsCgroupV2Fs, is_delegated_cgroup_v2_root_ready,
};
use crate::runner::ContainmentTier;

#[derive(Debug, Default, Clone, Copy)]
struct ControlPresence {
    procs: bool,
    kill: bool,
}

#[derive(Debug, Default)]
struct MockFsState {
    root: ControlPresence,
    leaf: ControlPresence,
    create_err: Option<String>,
    attach_err: Option<String>,
    kill_err: Option<String>,
    probe_responses: VecDeque<Result<String, String>>,
    remove_outcomes: VecDeque<Result<(), io::ErrorKind>>,
    dirs: BTreeMap<PathBuf, Vec<String>>,
    kill_writes: usize,
    remove_calls: usize,
}

#[derive(Debug, Clone)]
struct MockCgroupV2Fs {
    state: Arc<Mutex<MockFsState>>,
}

impl MockCgroupV2Fs {
    fn new_ready() -> Self {
        Self {
            state: Arc::new(Mutex::new(MockFsState {
                root: ControlPresence { procs: true, kill: true },
                leaf: ControlPresence { procs: true, kill: true },
                ..MockFsState::default()
            })),
        }
    }

    fn with_state<Out>(&self, f: impl FnOnce(&mut MockFsState) -> Out) -> Option<Out> {
        self.state.lock().ok().map(|mut guard| f(&mut guard))
    }
}

impl CgroupV2Fs for MockCgroupV2Fs {
    fn create_leaf_dir(&self, leaf_dir: &Path) -> io::Result<()> {
        let mut guard =
            self.state.lock().map_err(|_| io::Error::other("mock cgroup lock poisoned"))?;
        if let Some(detail) = guard.create_err.take() {
            return Err(io::Error::other(detail));
        }
        drop(guard.dirs.insert(leaf_dir.to_path_buf(), Vec::new()));
        Ok(())
    }

    fn remove_leaf_dir(&self, leaf_dir: &Path) -> io::Result<()> {
        let mut guard =
            self.state.lock().map_err(|_| io::Error::other("mock cgroup lock poisoned"))?;
        guard.remove_calls += 1;
        if let Some(outcome) = guard.remove_outcomes.pop_front() {
            return match outcome {
                Ok(()) => {
                    drop(guard.dirs.remove(leaf_dir));
                    Ok(())
                }
                Err(kind) => Err(io::Error::new(kind, "injected remove failure")),
            };
        }
        if guard.dirs.remove(leaf_dir).is_some() {
            Ok(())
        } else {
            Err(io::Error::new(io::ErrorKind::NotFound, "leaf dir absent"))
        }
    }

    fn control_file_exists(&self, leaf_dir: &Path, file: CgroupControlFile) -> bool {
        let Ok(guard) = self.state.lock() else {
            return false;
        };
        let is_leaf = guard.dirs.contains_key(leaf_dir);
        let presence = if is_leaf { guard.leaf } else { guard.root };
        match file {
            CgroupControlFile::Procs => presence.procs,
            CgroupControlFile::Kill => presence.kill,
        }
    }

    fn write_control_file(
        &self,
        leaf_dir: &Path,
        file: CgroupControlFile,
        bytes: &[u8],
    ) -> io::Result<()> {
        let mut guard =
            self.state.lock().map_err(|_| io::Error::other("mock cgroup lock poisoned"))?;
        match file {
            CgroupControlFile::Procs => {
                if let Some(detail) = guard.attach_err.take() {
                    return Err(io::Error::other(detail));
                }
                let text = core::str::from_utf8(bytes)
                    .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
                if let Some(entries) = guard.dirs.get_mut(leaf_dir) {
                    entries.push(text.trim().to_owned());
                }
                Ok(())
            }
            CgroupControlFile::Kill => {
                if let Some(detail) = guard.kill_err.take() {
                    return Err(io::Error::other(detail));
                }
                guard.kill_writes += 1;
                if let Some(entries) = guard.dirs.get_mut(leaf_dir) {
                    entries.clear();
                }
                Ok(())
            }
        }
    }

    fn read_control_file(&self, leaf_dir: &Path, file: CgroupControlFile) -> io::Result<String> {
        let mut guard =
            self.state.lock().map_err(|_| io::Error::other("mock cgroup lock poisoned"))?;
        if file == CgroupControlFile::Procs
            && let Some(response) = guard.probe_responses.pop_front()
        {
            return response.map_err(io::Error::other);
        }
        let entries = guard.dirs.get(leaf_dir).cloned().unwrap_or_default();
        Ok(entries.join("\n"))
    }
}

static TEMP_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempCgroupDir(PathBuf);

impl TempCgroupDir {
    fn new() -> Option<Self> {
        let pid = std::process::id();
        for _ in 0..32 {
            let seq = TEMP_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!("symbiote-cgroup-test-{pid}-{seq}"));
            if std::fs::create_dir(&path).is_ok() {
                return Some(Self(path));
            }
        }
        None
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempCgroupDir {
    fn drop(&mut self) {
        drop(std::fs::remove_dir_all(&self.0));
    }
}

mod cgroup_control_file {
    use super::*;

    #[test]
    fn round_trips_closed_wire_names_and_schema() {
        assert_eq!(CgroupControlFile::COUNT, 2);
        assert_eq!(
            CgroupControlFile::members(),
            &[CgroupControlFile::Procs, CgroupControlFile::Kill]
        );
        assert_eq!(CgroupControlFile::Procs.as_str(), "cgroup.procs");
        assert_eq!(CgroupControlFile::Kill.as_str(), "cgroup.kill");
        for (idx, &file) in CgroupControlFile::members().iter().enumerate() {
            assert_eq!(file.index(), idx);
            assert_eq!(CgroupControlFile::parse(file.as_str()), Ok(file));
        }
        assert!(schemars::schema_for!(CgroupControlFile).as_object().is_some());
    }
}

mod cgroup_procs_state {
    use super::*;

    mod is_empty {
        use super::*;

        #[test]
        fn classifies_empty_and_populated_states() {
            assert_eq!(CgroupProcsState::COUNT, 2);
            assert!(CgroupProcsState::Empty.is_empty());
            assert!(!CgroupProcsState::Populated.is_empty());
            for (idx, &state) in CgroupProcsState::members().iter().enumerate() {
                assert_eq!(state.index(), idx);
                assert_eq!(CgroupProcsState::parse(state.as_str()), Ok(state));
            }
        }
    }
}

mod cgroup_leaf_state {
    use super::*;

    mod is_active_containment {
        use super::*;

        #[test]
        fn returns_true_only_for_attached_and_kill_sent() {
            assert_eq!(CgroupLeafState::COUNT, 4);
            assert!(!CgroupLeafState::Prepared.is_active_containment());
            assert!(CgroupLeafState::Attached.is_active_containment());
            assert!(CgroupLeafState::KillSent.is_active_containment());
            assert!(!CgroupLeafState::CleanedUp.is_active_containment());
        }
    }

    mod is_cleaned_up {
        use super::*;

        #[test]
        fn returns_true_only_for_cleaned_up() {
            assert!(!CgroupLeafState::Prepared.is_cleaned_up());
            assert!(!CgroupLeafState::Attached.is_cleaned_up());
            assert!(!CgroupLeafState::KillSent.is_cleaned_up());
            assert!(CgroupLeafState::CleanedUp.is_cleaned_up());
        }
    }
}

mod cgroup_v2_root {
    use super::*;

    mod try_new {
        use super::*;

        #[test]
        fn accepts_valid_absolute_paths_and_rejects_relative_or_traversal_paths() {
            let valid = CgroupV2Root::try_new("  /sys/fs/cgroup/symbiote.slice  ");
            assert!(valid.is_ok());
            if let Ok(root) = valid {
                assert_eq!(root.as_str(), "/sys/fs/cgroup/symbiote.slice");
                assert_eq!(root.as_path(), Path::new("/sys/fs/cgroup/symbiote.slice"));
                assert_eq!(root.to_string(), "/sys/fs/cgroup/symbiote.slice");
                assert!(format!("{root:?}").contains("CgroupV2Root"));
                assert_eq!(root.clone(), root);
                assert_eq!(
                    CgroupV2Root::from_str("/sys/fs/cgroup/symbiote.slice"),
                    Ok(root.clone())
                );
                assert_eq!(
                    CgroupV2Root::try_from("/sys/fs/cgroup/symbiote.slice"),
                    Ok(root.clone())
                );
                let encoded = serde_json::to_string(&root).ok();
                assert_eq!(
                    encoded.as_deref().and_then(|s| serde_json::from_str::<CgroupV2Root>(s).ok()),
                    Some(root)
                );
            }

            let relative = CgroupV2Root::try_new("sys/fs/cgroup");
            assert!(relative.is_err());
            if let Err(err) = relative {
                assert!(err.to_string().contains("absolute"));
                let dyn_err: &dyn core::error::Error = &err;
                assert_eq!(dyn_err.to_string(), err.to_string());
            }

            let traversal = CgroupV2Root::try_new("/sys/fs/cgroup/../escape");
            assert!(traversal.is_err());

            let empty = CgroupV2Root::try_new("   ");
            assert!(empty.is_err());

            let oversized = format!("/{}", "a".repeat(MAX_CGROUP_V2_ROOT_BYTES));
            assert!(CgroupV2Root::try_new(oversized).is_err());

            assert!(serde_json::from_str::<CgroupV2Root>("\"relative/path\"").is_err());
            assert!(schemars::schema_for!(CgroupV2Root).as_object().is_some());
        }
    }

    mod as_str {
        use super::*;

        #[test]
        fn borrows_normalized_root_path() {
            let root = CgroupV2Root::try_new("/sys/fs/cgroup/work");
            assert_eq!(root.as_ref().ok().map(CgroupV2Root::as_str), Some("/sys/fs/cgroup/work"));
        }
    }

    mod as_path {
        use super::*;

        #[test]
        fn borrows_path_matching_as_str() {
            let root = CgroupV2Root::try_new("/sys/fs/cgroup/work");
            assert_eq!(
                root.as_ref().ok().map(CgroupV2Root::as_path),
                Some(Path::new("/sys/fs/cgroup/work"))
            );
        }
    }
}

mod cgroup_leaf_name {
    use super::*;

    mod try_new {
        use super::*;

        #[test]
        fn accepts_safe_names_and_rejects_separators_or_dot_entries() {
            let valid = CgroupLeafName::try_new("  symbiote-leaf_01.scope  ");
            assert!(valid.is_ok());
            if let Ok(name) = valid {
                assert_eq!(name.as_str(), "symbiote-leaf_01.scope");
                assert_eq!(name.to_string(), "symbiote-leaf_01.scope");
                assert!(format!("{name:?}").contains("CgroupLeafName"));
                assert_eq!(name.clone(), name);
                assert_eq!(CgroupLeafName::from_str("symbiote-leaf_01.scope"), Ok(name.clone()));
                assert_eq!(CgroupLeafName::try_from("symbiote-leaf_01.scope"), Ok(name.clone()));
                let encoded = serde_json::to_string(&name).ok();
                assert_eq!(
                    encoded.as_deref().and_then(|s| serde_json::from_str::<CgroupLeafName>(s).ok()),
                    Some(name)
                );
            }

            for invalid in ["", ".", "..", "nested/leaf", "bad name", "a:b"] {
                let res = CgroupLeafName::try_new(invalid);
                assert!(res.is_err(), "expected invalid leaf `{invalid}`");
                if let Err(err) = res {
                    assert_ne!(err.to_string(), "");
                    let dyn_err: &dyn core::error::Error = &err;
                    assert_eq!(dyn_err.to_string(), err.to_string());
                }
            }
            assert!(CgroupLeafName::try_new("a".repeat(MAX_CGROUP_LEAF_NAME_BYTES + 1)).is_err());
            assert!(serde_json::from_str::<CgroupLeafName>("\"..\"").is_err());
            assert!(schemars::schema_for!(CgroupLeafName).as_object().is_some());
        }
    }

    mod for_spawn {
        use super::*;

        #[test]
        fn formats_deterministic_valid_leaf_name() {
            let pid = NonZeroU32::new(42);
            assert!(pid.is_some());
            if let Some(pid) = pid {
                let name = CgroupLeafName::for_spawn(pid, 7);
                assert_eq!(name.as_str(), "symbiote-p42-7");
                assert_eq!(CgroupLeafName::try_new(name.as_str()), Ok(name));
            }
        }
    }

    mod as_str {
        use super::*;

        #[test]
        fn borrows_validated_leaf_name() {
            let name = CgroupLeafName::try_new("leaf-1");
            assert_eq!(name.as_ref().ok().map(CgroupLeafName::as_str), Some("leaf-1"));
        }
    }
}

mod cgroup_v2_error {
    use super::*;

    mod into_io_error {
        use super::*;

        #[test]
        fn displays_and_converts_every_error_variant() {
            let variants = [
                CgroupV2Error::CreateLeafFailed { detail: "eacces".to_owned() },
                CgroupV2Error::KillControlUnsupported { detail: "missing kill".to_owned() },
                CgroupV2Error::AttachFailed { detail: "esrch".to_owned() },
                CgroupV2Error::KillFailed { detail: "eperm".to_owned() },
                CgroupV2Error::ProbeFailed { detail: "eio".to_owned() },
                CgroupV2Error::MalformedProcs { detail: "bad pid".to_owned() },
                CgroupV2Error::CleanupFailed { detail: "ebusy".to_owned() },
            ];
            for err in variants {
                let msg = err.to_string();
                assert_ne!(msg, "");
                let dyn_err: &dyn core::error::Error = &err;
                assert_eq!(dyn_err.to_string(), msg);
                let io_err = err.into_io_error();
                assert_eq!(io_err.kind(), io::ErrorKind::Other);
                assert_eq!(io_err.to_string(), msg);
            }
        }
    }
}

mod os_cgroup_v2_fs {
    use super::*;

    mod new {
        use super::*;

        #[test]
        fn performs_real_temp_dir_lifecycle_without_unsafe() {
            let fs = OsCgroupV2Fs::new();
            assert_eq!(fs, OsCgroupV2Fs::new());
            let Some(temp) = TempCgroupDir::new() else {
                return;
            };
            let leaf = temp.path().join("leaf-os");
            assert!(fs.create_leaf_dir(&leaf).is_ok());
            assert!(!fs.control_file_exists(&leaf, CgroupControlFile::Procs));
            assert!(!fs.control_file_exists(&leaf, CgroupControlFile::Kill));
            assert!(fs.write_control_file(&leaf, CgroupControlFile::Procs, b"123\n").is_ok());
            assert!(fs.write_control_file(&leaf, CgroupControlFile::Kill, b"1\n").is_ok());
            assert!(fs.control_file_exists(&leaf, CgroupControlFile::Procs));
            assert!(fs.control_file_exists(&leaf, CgroupControlFile::Kill));
            assert_eq!(
                fs.read_control_file(&leaf, CgroupControlFile::Procs).ok().as_deref(),
                Some("123\n")
            );
            drop(std::fs::remove_file(leaf.join("cgroup.procs")));
            drop(std::fs::remove_file(leaf.join("cgroup.kill")));
            assert!(fs.remove_leaf_dir(&leaf).is_ok());
        }
    }
}

mod is_delegated_cgroup_v2_root_ready {
    use super::*;

    #[test]
    fn requires_both_procs_and_kill_control_files() {
        let Ok(root) = CgroupV2Root::try_new("/sys/fs/cgroup/symbiote") else {
            return;
        };
        let fs = MockCgroupV2Fs::new_ready();
        assert!(is_delegated_cgroup_v2_root_ready(&root, &fs));

        let _ = fs.with_state(|s| s.root.kill = false);
        assert!(!is_delegated_cgroup_v2_root_ready(&root, &fs));

        let _ = fs.with_state(|s| {
            s.root.kill = true;
            s.root.procs = false;
        });
        assert!(!is_delegated_cgroup_v2_root_ready(&root, &fs));
    }
}

mod cgroup_v2_leaf {
    use super::*;

    fn sample_root_and_leaf() -> Option<(CgroupV2Root, CgroupLeafName)> {
        let root = CgroupV2Root::try_new("/sys/fs/cgroup/symbiote").ok()?;
        let name = CgroupLeafName::try_new("leaf-1").ok()?;
        Some((root, name))
    }

    mod prepare {
        use super::*;

        #[test]
        fn verifies_procs_and_kill_support_and_cleans_up_on_missing_control_files() {
            let Some((root, name)) = sample_root_and_leaf() else {
                return;
            };

            let fs_ok = MockCgroupV2Fs::new_ready();
            let prepared = CgroupV2Leaf::prepare(&root, &name, fs_ok.clone());
            assert!(prepared.is_ok());
            if let Ok(leaf) = prepared {
                assert_eq!(leaf.state(), CgroupLeafState::Prepared);
                assert_eq!(leaf.leaf_dir(), Path::new("/sys/fs/cgroup/symbiote/leaf-1"));
                assert_eq!(leaf.containment_tier(), ContainmentTier::ProcessGroupOnly);
                assert!(format!("{leaf:?}").contains("CgroupV2Leaf"));
                drop(leaf);
                assert_eq!(fs_ok.with_state(|s| s.remove_calls), Some(1));
            }

            let fs_create_err = MockCgroupV2Fs::new_ready();
            let _ = fs_create_err.with_state(|s| s.create_err = Some("eacces".to_owned()));
            assert!(matches!(
                CgroupV2Leaf::prepare(&root, &name, fs_create_err),
                Err(CgroupV2Error::CreateLeafFailed { .. })
            ));

            let fs_no_kill = MockCgroupV2Fs::new_ready();
            let _ = fs_no_kill.with_state(|s| s.leaf.kill = false);
            assert!(matches!(
                CgroupV2Leaf::prepare(&root, &name, fs_no_kill.clone()),
                Err(CgroupV2Error::KillControlUnsupported { .. })
            ));
            assert_eq!(fs_no_kill.with_state(|s| s.remove_calls), Some(1));

            let fs_no_procs = MockCgroupV2Fs::new_ready();
            let _ = fs_no_procs.with_state(|s| s.leaf.procs = false);
            assert!(matches!(
                CgroupV2Leaf::prepare(&root, &name, fs_no_procs.clone()),
                Err(CgroupV2Error::KillControlUnsupported { .. })
            ));
            assert_eq!(fs_no_procs.with_state(|s| s.remove_calls), Some(1));
        }
    }

    mod attach_pid {
        use super::*;

        #[test]
        fn attaches_once_rejects_reattach_and_cleans_up_on_write_failure() {
            let Some((root, name)) = sample_root_and_leaf() else {
                return;
            };
            let Some(pid) = NonZeroU32::new(4242) else {
                return;
            };

            let fs = MockCgroupV2Fs::new_ready();
            let Ok(mut leaf) = CgroupV2Leaf::prepare(&root, &name, fs.clone()) else {
                return;
            };
            assert_eq!(leaf.attach_pid(pid), Ok(()));
            assert_eq!(leaf.state(), CgroupLeafState::Attached);
            assert_eq!(leaf.containment_tier(), ContainmentTier::FullContainment);
            assert!(matches!(leaf.attach_pid(pid), Err(CgroupV2Error::AttachFailed { .. })));
            drop(leaf);
            assert_eq!(fs.with_state(|s| s.kill_writes), Some(1));
            assert_eq!(fs.with_state(|s| s.remove_calls), Some(1));

            let fs_err = MockCgroupV2Fs::new_ready();
            let _ = fs_err.with_state(|s| s.attach_err = Some("eperm".to_owned()));
            let Ok(mut failed_leaf) = CgroupV2Leaf::prepare(&root, &name, fs_err.clone()) else {
                return;
            };
            assert!(matches!(failed_leaf.attach_pid(pid), Err(CgroupV2Error::AttachFailed { .. })));
            assert_eq!(failed_leaf.state(), CgroupLeafState::CleanedUp);
            assert_eq!(failed_leaf.containment_tier(), ContainmentTier::ProcessGroupOnly);
            assert_eq!(fs_err.with_state(|s| s.remove_calls), Some(1));
        }
    }

    mod kill_cgroup {
        use super::*;

        #[test]
        fn triggers_atomic_kill_propagates_errors_and_is_idempotent_after_cleanup() {
            let Some((root, name)) = sample_root_and_leaf() else {
                return;
            };
            let Some(pid) = NonZeroU32::new(1001) else {
                return;
            };

            let fs = MockCgroupV2Fs::new_ready();
            let Ok(mut leaf) = CgroupV2Leaf::prepare(&root, &name, fs.clone()) else {
                return;
            };
            assert_eq!(leaf.attach_pid(pid), Ok(()));
            let _ = fs.with_state(|s| s.kill_err = Some("transient eio".to_owned()));
            assert!(matches!(leaf.kill_cgroup(), Err(CgroupV2Error::KillFailed { .. })));
            assert_eq!(leaf.state(), CgroupLeafState::Attached);

            assert_eq!(leaf.kill_cgroup(), Ok(()));
            assert_eq!(leaf.state(), CgroupLeafState::KillSent);
            assert_eq!(leaf.containment_tier(), ContainmentTier::FullContainment);

            // Drop while in KillSent also issues cleanup safely.
            let Ok(mut kill_sent_drop) = CgroupV2Leaf::prepare(&root, &name, fs.clone()) else {
                return;
            };
            assert_eq!(kill_sent_drop.attach_pid(pid), Ok(()));
            assert_eq!(kill_sent_drop.kill_cgroup(), Ok(()));
            drop(kill_sent_drop);

            assert_eq!(leaf.cleanup_leaf(), Ok(()));
            assert_eq!(leaf.kill_cgroup(), Ok(()));
        }
    }

    mod probe_empty {
        use super::*;

        #[test]
        fn distinguishes_populated_empty_errors_and_malformed_procs() {
            let Some((root, name)) = sample_root_and_leaf() else {
                return;
            };
            let Some(pid) = NonZeroU32::new(9001) else {
                return;
            };

            let fs = MockCgroupV2Fs::new_ready();
            let Ok(mut leaf) = CgroupV2Leaf::prepare(&root, &name, fs.clone()) else {
                return;
            };
            assert_eq!(leaf.attach_pid(pid), Ok(()));
            assert_eq!(leaf.probe_empty(), Ok(CgroupProcsState::Populated));

            let _ = fs.with_state(|s| {
                s.probe_responses.push_back(Ok("\n  123 \n\n456\n".to_owned()));
                s.probe_responses.push_back(Ok("  \n\t\n".to_owned()));
                s.probe_responses.push_back(Ok("not-a-pid\n".to_owned()));
                s.probe_responses.push_back(Ok("0\n".to_owned()));
                s.probe_responses.push_back(Err("read failed".to_owned()));
            });
            assert_eq!(leaf.probe_empty(), Ok(CgroupProcsState::Populated));
            assert_eq!(leaf.probe_empty(), Ok(CgroupProcsState::Empty));
            assert!(matches!(leaf.probe_empty(), Err(CgroupV2Error::MalformedProcs { .. })));
            assert!(matches!(leaf.probe_empty(), Err(CgroupV2Error::MalformedProcs { .. })));
            assert!(matches!(leaf.probe_empty(), Err(CgroupV2Error::ProbeFailed { .. })));

            assert_eq!(leaf.kill_cgroup(), Ok(()));
            assert_eq!(leaf.probe_empty(), Ok(CgroupProcsState::Empty));
            assert_eq!(leaf.cleanup_leaf(), Ok(()));
            assert_eq!(leaf.probe_empty(), Ok(CgroupProcsState::Empty));
        }
    }

    mod cleanup_leaf {
        use super::*;

        #[test]
        fn handles_ok_not_found_busy_and_idempotent_cleanup() {
            let Some((root, name)) = sample_root_and_leaf() else {
                return;
            };
            let fs = MockCgroupV2Fs::new_ready();
            let _ = fs.with_state(|s| {
                s.remove_outcomes.push_back(Err(io::ErrorKind::ResourceBusy));
                s.remove_outcomes.push_back(Err(io::ErrorKind::NotFound));
            });
            let Ok(mut leaf) = CgroupV2Leaf::prepare(&root, &name, fs.clone()) else {
                return;
            };
            assert!(matches!(leaf.cleanup_leaf(), Err(CgroupV2Error::CleanupFailed { .. })));
            assert_eq!(leaf.state(), CgroupLeafState::Prepared);

            assert_eq!(leaf.cleanup_leaf(), Ok(()));
            assert_eq!(leaf.state(), CgroupLeafState::CleanedUp);
            assert_eq!(leaf.cleanup_leaf(), Ok(()));

            // Exercise comparison & hashing traits on CgroupV2Leaf.
            let Ok(mut leaf_a) = CgroupV2Leaf::prepare(&root, &name, fs.clone()) else {
                return;
            };
            let Ok(leaf_a_same) = CgroupV2Leaf::prepare(&root, &name, fs.clone()) else {
                return;
            };
            assert_eq!(leaf_a, leaf_a_same);
            assert_eq!(leaf_a.cleanup_leaf(), Ok(()));
            assert_ne!(leaf_a, leaf_a_same);
            let Ok(name_b) = CgroupLeafName::try_new("leaf-2") else {
                return;
            };
            let Ok(leaf_b) = CgroupV2Leaf::prepare(&root, &name_b, fs) else {
                return;
            };
            assert!(leaf_a < leaf_b);
            assert_eq!(leaf_a.partial_cmp(&leaf_b), Some(core::cmp::Ordering::Less));
            assert_ne!(leaf_a, leaf_b);
            let hash_of = |leaf: &CgroupV2Leaf<MockCgroupV2Fs>| {
                use core::hash::{Hash as _, Hasher as _};
                let mut hasher = std::collections::hash_map::DefaultHasher::new();
                leaf.hash(&mut hasher);
                hasher.finish()
            };
            assert_eq!(hash_of(&leaf_a), hash_of(&leaf_a));
            assert_ne!(hash_of(&leaf_a), hash_of(&leaf_b));
        }
    }

    mod state {
        use super::*;

        #[test]
        fn tracks_full_prepare_attach_kill_cleanup_progression() {
            let Some((root, name)) = sample_root_and_leaf() else {
                return;
            };
            let Some(pid) = NonZeroU32::new(77) else {
                return;
            };
            let fs = MockCgroupV2Fs::new_ready();
            let Ok(mut leaf) = CgroupV2Leaf::prepare(&root, &name, fs) else {
                return;
            };
            assert_eq!(leaf.state(), CgroupLeafState::Prepared);
            assert_eq!(leaf.attach_pid(pid), Ok(()));
            assert_eq!(leaf.state(), CgroupLeafState::Attached);
            assert_eq!(leaf.kill_cgroup(), Ok(()));
            assert_eq!(leaf.state(), CgroupLeafState::KillSent);
            assert_eq!(leaf.cleanup_leaf(), Ok(()));
            assert_eq!(leaf.state(), CgroupLeafState::CleanedUp);
        }
    }

    mod leaf_dir {
        use super::*;

        #[test]
        fn joins_root_and_leaf_name() {
            let Some((root, name)) = sample_root_and_leaf() else {
                return;
            };
            let fs = MockCgroupV2Fs::new_ready();
            let Ok(leaf) = CgroupV2Leaf::prepare(&root, &name, fs) else {
                return;
            };
            assert_eq!(leaf.leaf_dir(), Path::new("/sys/fs/cgroup/symbiote/leaf-1"));
        }
    }

    mod containment_tier {
        use super::*;

        #[test]
        fn reports_full_containment_only_while_actively_attached() {
            let Some((root, name)) = sample_root_and_leaf() else {
                return;
            };
            let Some(pid) = NonZeroU32::new(88) else {
                return;
            };
            let fs = MockCgroupV2Fs::new_ready();
            let Ok(mut leaf) = CgroupV2Leaf::prepare(&root, &name, fs) else {
                return;
            };
            assert_eq!(leaf.containment_tier(), ContainmentTier::ProcessGroupOnly);
            assert_eq!(leaf.attach_pid(pid), Ok(()));
            assert_eq!(leaf.containment_tier(), ContainmentTier::FullContainment);
            assert_eq!(leaf.kill_cgroup(), Ok(()));
            assert_eq!(leaf.containment_tier(), ContainmentTier::FullContainment);
            assert_eq!(leaf.cleanup_leaf(), Ok(()));
            assert_eq!(leaf.containment_tier(), ContainmentTier::ProcessGroupOnly);
        }
    }

    #[test]
    fn covers_verin_serde_errors_and_leaf_ord_state_tiebreaker() {
        use super::super::{RawCgroupLeafName, RawCgroupV2Root};

        assert!(serde_json::from_str::<RawCgroupV2Root>("\"/sys/fs/cgroup\"").is_ok());
        assert!(serde_json::from_str::<RawCgroupV2Root>("123").is_err());
        assert!(serde_json::from_str::<RawCgroupLeafName>("\"leaf-1\"").is_ok());
        assert!(serde_json::from_str::<RawCgroupLeafName>("123").is_err());
        assert!(serde_json::from_str::<CgroupV2Root>("123").is_err());
        assert!(serde_json::from_str::<CgroupLeafName>("123").is_err());
        assert!(serde_json::from_str::<CgroupControlFile>("123").is_err());
        assert!(serde_json::from_str::<CgroupProcsState>("123").is_err());
        assert!(serde_json::from_str::<CgroupLeafState>("123").is_err());

        let checked = sample_root_and_leaf().zip(NonZeroU32::new(42)).map(|((root, name), pid)| {
            let fs1 = MockCgroupV2Fs::new_ready();
            let fs2 = MockCgroupV2Fs::new_ready();
            if let (Ok(leaf_prepared), Ok(mut leaf_attached)) =
                (CgroupV2Leaf::prepare(&root, &name, fs1), CgroupV2Leaf::prepare(&root, &name, fs2))
            {
                assert_eq!(leaf_attached.attach_pid(pid), Ok(()));
                assert_eq!(leaf_prepared.leaf_dir(), leaf_attached.leaf_dir());
                assert!(leaf_prepared < leaf_attached);
            }
        });
        assert_eq!(checked, Some(()));
    }
}
