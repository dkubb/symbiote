use core::num::NonZeroU32;
use std::collections::VecDeque;
use std::io;
use std::path::Path;
use std::sync::{Arc, Mutex};

use proptest::prelude::*;

use super::{
    CgroupControlFile, CgroupLeafName, CgroupLeafState, CgroupProcsState, CgroupV2Error,
    CgroupV2Fs, CgroupV2Leaf, CgroupV2Root, is_delegated_cgroup_v2_root_ready,
};
use crate::runner::ContainmentTier;

#[derive(Debug, Default)]
struct PropCgroupFsInner {
    has_procs: bool,
    has_kill: bool,
    create_err: Option<io::ErrorKind>,
    attach_err: Option<io::ErrorKind>,
    remove_outcomes: VecDeque<Result<(), io::ErrorKind>>,
    dir_present: bool,
    remove_calls: usize,
    kill_writes: usize,
    pids: Vec<u32>,
}

#[derive(Debug, Default, Clone)]
struct PropCgroupFs(Arc<Mutex<PropCgroupFsInner>>);

impl PropCgroupFs {
    fn new(has_procs: bool, has_kill: bool) -> Self {
        Self(Arc::new(Mutex::new(PropCgroupFsInner {
            has_procs,
            has_kill,
            ..PropCgroupFsInner::default()
        })))
    }

    fn with_state<Out>(&self, f: impl FnOnce(&mut PropCgroupFsInner) -> Out) -> Out {
        let mut guard = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        f(&mut guard)
    }
}

impl CgroupV2Fs for PropCgroupFs {
    fn create_leaf_dir(&self, _leaf_dir: &Path) -> io::Result<()> {
        let mut guard = self.0.lock().map_err(|_| io::Error::other("prop cgroup lock poisoned"))?;
        if let Some(kind) = guard.create_err.take() {
            return Err(io::Error::new(kind, "prop create failed"));
        }
        guard.dir_present = true;
        Ok(())
    }

    fn remove_leaf_dir(&self, _leaf_dir: &Path) -> io::Result<()> {
        let mut guard = self.0.lock().map_err(|_| io::Error::other("prop cgroup lock poisoned"))?;
        guard.remove_calls += 1;
        if let Some(outcome) = guard.remove_outcomes.pop_front() {
            return match outcome {
                Ok(()) => {
                    guard.dir_present = false;
                    Ok(())
                }
                Err(kind) => Err(io::Error::new(kind, "prop remove failed")),
            };
        }
        guard.dir_present = false;
        Ok(())
    }

    fn control_file_exists(&self, _leaf_dir: &Path, file: CgroupControlFile) -> bool {
        let Ok(guard) = self.0.lock() else {
            return false;
        };
        match file {
            CgroupControlFile::Procs => guard.has_procs,
            CgroupControlFile::Kill => guard.has_kill,
        }
    }

    fn write_control_file(
        &self,
        _leaf_dir: &Path,
        file: CgroupControlFile,
        bytes: &[u8],
    ) -> io::Result<()> {
        let mut guard = self.0.lock().map_err(|_| io::Error::other("prop cgroup lock poisoned"))?;
        match file {
            CgroupControlFile::Procs => {
                if let Some(kind) = guard.attach_err.take() {
                    return Err(io::Error::new(kind, "prop attach failed"));
                }
                let pid = core::str::from_utf8(bytes)
                    .ok()
                    .and_then(|s| s.trim().parse::<u32>().ok())
                    .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "bad pid"))?;
                guard.pids.push(pid);
                Ok(())
            }
            CgroupControlFile::Kill => {
                guard.kill_writes += 1;
                guard.pids.clear();
                Ok(())
            }
        }
    }

    fn read_control_file(&self, _leaf_dir: &Path, _file: CgroupControlFile) -> io::Result<String> {
        let guard = self.0.lock().map_err(|_| io::Error::other("prop cgroup lock poisoned"))?;
        Ok(guard.pids.iter().map(u32::to_string).collect::<Vec<_>>().join("\n"))
    }
}

mod cgroup_control_file {
    use verin::ClosedSet as _;

    use super::*;

    mod file_name {
        use super::*;

        proptest! {
            #[test]
            fn matches_wire_name_for_every_member(idx in 0usize..CgroupControlFile::COUNT) {
                let file = CgroupControlFile::members()[idx];
                prop_assert_eq!(file.file_name(), file.as_str());
                prop_assert_eq!(CgroupControlFile::parse(file.file_name()), Ok(file));
            }
        }
    }
}

mod cgroup_procs_state {
    use super::*;

    mod is_empty {
        use super::*;

        proptest! {
            #[test]
            fn matches_empty_variant_for_every_member(idx in 0usize..2) {
                let state = CgroupProcsState::members()[idx];
                prop_assert_eq!(state.is_empty(), state == CgroupProcsState::Empty);
                prop_assert_eq!(CgroupProcsState::parse(state.as_str()), Ok(state));
            }
        }
    }
}

mod cgroup_leaf_state {
    use verin::ClosedSet as _;

    use super::*;

    mod is_active_containment {
        use super::*;

        proptest! {
            #[test]
            fn active_and_cleaned_up_are_always_disjoint(idx in 0usize..CgroupLeafState::COUNT) {
                let state = CgroupLeafState::members()[idx];
                prop_assert_eq!(
                    state.is_active_containment(),
                    matches!(state, CgroupLeafState::Attached | CgroupLeafState::KillSent)
                );
                prop_assert!(!(state.is_active_containment() && state.is_cleaned_up()));
            }
        }
    }

    mod is_cleaned_up {
        use super::*;

        proptest! {
            #[test]
            fn matches_cleaned_up_variant_for_every_member(idx in 0usize..CgroupLeafState::COUNT) {
                let state = CgroupLeafState::members()[idx];
                prop_assert_eq!(state.is_cleaned_up(), state == CgroupLeafState::CleanedUp);
            }
        }
    }

    mod can_attach {
        use super::*;

        proptest! {
            #[test]
            fn matches_prepared_variant_only(idx in 0usize..CgroupLeafState::COUNT) {
                let state = CgroupLeafState::members()[idx];
                prop_assert_eq!(state.can_attach(), state == CgroupLeafState::Prepared);
            }
        }
    }

    mod after_attach_failure {
        use super::*;

        proptest! {
            #[test]
            fn cleans_up_iff_directory_removal_is_confirmed(dir_gone in any::<bool>()) {
                let next = CgroupLeafState::after_attach_failure(dir_gone);
                prop_assert_eq!(next.is_cleaned_up(), dir_gone);
                prop_assert_eq!(
                    next,
                    if dir_gone {
                        CgroupLeafState::CleanedUp
                    } else {
                        CgroupLeafState::AttachFailed
                    }
                );
                prop_assert!(!next.can_attach());
                prop_assert!(!next.is_active_containment());
            }
        }
    }

    mod after_cleanup_attempt {
        use super::*;

        proptest! {
            #[test]
            fn reaches_cleaned_up_iff_already_cleaned_up_or_removal_confirmed(
                idx in 0usize..CgroupLeafState::COUNT,
                dir_gone in any::<bool>(),
            ) {
                let state = CgroupLeafState::members()[idx];
                let next = state.after_cleanup_attempt(dir_gone);
                if dir_gone {
                    prop_assert_eq!(next, CgroupLeafState::CleanedUp);
                } else {
                    prop_assert_eq!(next, state);
                }
            }
        }
    }
}

mod cgroup_v2_root {
    use super::*;

    mod try_new {
        use super::*;

        proptest! {
            #[test]
            fn accepts_valid_absolute_paths_and_rejects_relative(seg in "[a-zA-Z0-9._-]{1,16}") {
                prop_assume!(seg != "." && seg != "..");
                let abs = format!("/sys/fs/cgroup/{seg}");
                let parsed = CgroupV2Root::try_new(abs.clone());
                prop_assert!(parsed.is_ok());
                if let Ok(root) = parsed {
                    prop_assert_eq!(root.as_str(), abs.as_str());
                    prop_assert_eq!(root.as_path(), Path::new(abs.as_str()));
                }
                prop_assert!(CgroupV2Root::try_new(seg).is_err());
            }
        }
    }

    mod as_str {
        use super::*;

        proptest! {
            #[test]
            fn returns_normalized_root_path(seg in "[a-zA-Z0-9._-]{1,16}") {
                prop_assume!(seg != "." && seg != "..");
                let abs = format!("/sys/fs/cgroup/{seg}");
                if let Ok(root) = CgroupV2Root::try_new(abs.clone()) {
                    prop_assert_eq!(root.as_str(), abs.as_str());
                }
            }
        }
    }
}

mod cgroup_leaf_name {
    use super::*;

    mod try_new {
        use super::*;

        proptest! {
            #[test]
            fn accepts_safe_ascii_leaf_names_and_rejects_slashes(seg in "[a-zA-Z0-9_-]{1,24}") {
                let parsed = CgroupLeafName::try_new(seg.clone());
                prop_assert!(parsed.is_ok());
                if let Ok(name) = parsed {
                    prop_assert_eq!(name.as_str(), seg.as_str());
                }
                let with_slash = format!("{seg}/child");
                prop_assert!(CgroupLeafName::try_new(with_slash).is_err());
            }
        }
    }

    mod as_str {
        use super::*;

        proptest! {
            #[test]
            fn returns_validated_leaf_name(seg in "[a-zA-Z0-9_-]{1,24}") {
                if let Ok(name) = CgroupLeafName::try_new(seg.clone()) {
                    prop_assert_eq!(name.as_str(), seg.as_str());
                }
            }
        }
    }

    mod for_spawn {
        use super::*;

        proptest! {
            #[test]
            fn always_produces_round_trip_valid_leaf_name(raw_pid in 1u32..100_000, seq in any::<u64>()) {
                let Some(pid) = NonZeroU32::new(raw_pid) else {
                    return Ok(());
                };
                let leaf = CgroupLeafName::for_spawn(pid, seq);
                prop_assert_eq!(CgroupLeafName::try_new(leaf.as_str()), Ok(leaf));
            }
        }
    }
}

mod is_delegated_cgroup_v2_root_ready {
    use super::*;

    proptest! {
        #[test]
        fn ready_iff_both_procs_and_kill_exist(has_procs in any::<bool>(), has_kill in any::<bool>()) {
            let Ok(root) = CgroupV2Root::try_new("/sys/fs/cgroup/symbiote") else {
                return Ok(());
            };
            let fs = PropCgroupFs::new(has_procs, has_kill);
            prop_assert_eq!(is_delegated_cgroup_v2_root_ready(&root, &fs), has_procs && has_kill);
        }
    }
}

mod cgroup_v2_leaf {
    use super::super::CgroupAttachmentTiming;
    use super::*;

    mod prepare {
        use super::*;

        proptest! {
            #[test]
            fn full_lifecycle_empties_procs_and_cleans_up_for_any_pid(
                raw_pid in 1u32..50_000,
                seq in 0u64..1_000,
                create_fails in any::<bool>(),
                has_procs in any::<bool>(),
                has_kill in any::<bool>(),
                remove_mode in 0u8..3,
                pre_exec in any::<bool>(),
            ) {
                let Ok(root) = CgroupV2Root::try_new("/sys/fs/cgroup/symbiote") else {
                    return Ok(());
                };
                let Some(pid) = NonZeroU32::new(raw_pid) else {
                    return Ok(());
                };
                let name = CgroupLeafName::for_spawn(pid, seq);
                let fs = PropCgroupFs::new(has_procs, has_kill);
                fs.with_state(|s| {
                    if create_fails {
                        s.create_err = Some(io::ErrorKind::PermissionDenied);
                    }
                    match remove_mode {
                        1 => s.remove_outcomes.push_back(Err(io::ErrorKind::NotFound)),
                        2 => s.remove_outcomes.push_back(Err(io::ErrorKind::ResourceBusy)),
                        _ => {}
                    }
                });
                let res = CgroupV2Leaf::prepare(&root, &name, fs.clone());
                if create_fails {
                    let is_create_err = matches!(res, Err(CgroupV2Error::CreateLeafFailed { .. }));
                    prop_assert!(is_create_err, "create error returns CreateLeafFailed");
                    return Ok(());
                }
                if !has_procs || !has_kill {
                    let expected_path = format!("/sys/fs/cgroup/symbiote/{}", name.as_str());
                    match res {
                        Err(CgroupV2Error::KillControlUnsupported { detail }) => {
                            if remove_mode == 2 {
                                prop_assert!(detail.contains("leftover leaf"));
                                prop_assert!(detail.contains(&expected_path));
                                prop_assert!(detail.contains("prop remove failed"));
                            } else {
                                prop_assert_eq!(
                                    detail,
                                    "leaf cgroup missing cgroup.procs or cgroup.kill"
                                );
                            }
                        }
                        other => prop_assert!(false, "unexpected prepare result: {other:?}"),
                    }
                    prop_assert_eq!(fs.with_state(|s| s.remove_calls), 1);
                    return Ok(());
                }
                prop_assert!(res.is_ok());
                if let Ok(mut leaf) = res {
                    prop_assert_eq!(leaf.state(), CgroupLeafState::Prepared);
                    prop_assert_eq!(leaf.attachment_timing(), CgroupAttachmentTiming::PostSpawn);
                    prop_assert_eq!(leaf.containment_tier(), ContainmentTier::ProcessGroupOnly);
                    if pre_exec {
                        prop_assert_eq!(leaf.attach_pre_exec_pid(pid), Ok(()));
                        prop_assert_eq!(
                            leaf.attachment_timing(),
                            CgroupAttachmentTiming::PreExecAtomic
                        );
                        prop_assert_eq!(leaf.containment_tier(), ContainmentTier::FullContainment);
                    } else {
                        prop_assert_eq!(leaf.attach_pid(pid), Ok(()));
                        prop_assert_eq!(leaf.attachment_timing(), CgroupAttachmentTiming::PostSpawn);
                        prop_assert_eq!(leaf.containment_tier(), ContainmentTier::ProcessGroupOnly);
                    }
                    prop_assert_eq!(leaf.probe_empty(), Ok(CgroupProcsState::Populated));
                    prop_assert_eq!(leaf.kill_cgroup(), Ok(()));
                    prop_assert_eq!(leaf.probe_empty(), Ok(CgroupProcsState::Empty));
                    if remove_mode == 2 {
                        let is_cleanup_err = matches!(
                            leaf.cleanup_leaf(),
                            Err(CgroupV2Error::CleanupFailed { .. })
                        );
                        prop_assert!(is_cleanup_err, "busy remove returns CleanupFailed");
                    }
                    prop_assert_eq!(leaf.cleanup_leaf(), Ok(()));
                    prop_assert_eq!(leaf.state(), CgroupLeafState::CleanedUp);
                    prop_assert_eq!(leaf.containment_tier(), ContainmentTier::ProcessGroupOnly);
                }
            }
        }
    }

    mod attach_pid {
        use super::*;

        proptest! {
            #[test]
            fn post_spawn_attach_handles_success_reattach_and_failed_removal(
                raw_pid in 1u32..50_000,
                fail_write in any::<bool>(),
                remove_mode in 0u8..3,
                retry_via_drop in any::<bool>(),
            ) {
                let Ok(root) = CgroupV2Root::try_new("/sys/fs/cgroup/symbiote") else {
                    return Ok(());
                };
                let Some(pid) = NonZeroU32::new(raw_pid) else {
                    return Ok(());
                };
                let name = CgroupLeafName::for_spawn(pid, 1);
                let fs = PropCgroupFs::new(true, true);
                if let Ok(mut leaf) = CgroupV2Leaf::prepare(&root, &name, fs.clone()) {
                    if fail_write {
                        fs.with_state(|s| {
                            s.attach_err = Some(io::ErrorKind::PermissionDenied);
                            match remove_mode {
                                1 => s.remove_outcomes.push_back(Err(io::ErrorKind::NotFound)),
                                2 => s.remove_outcomes.push_back(Err(io::ErrorKind::ResourceBusy)),
                                _ => {}
                            }
                        });
                        let err = leaf.attach_pid(pid);
                        let is_attach_err = matches!(err, Err(CgroupV2Error::AttachFailed { .. }));
                        prop_assert!(is_attach_err, "write failure returns AttachFailed");
                        if let Err(CgroupV2Error::AttachFailed { detail }) = err {
                            prop_assert!(detail.contains("prop attach failed"));
                            if remove_mode == 2 {
                                prop_assert!(detail.contains("prop remove failed"));
                            } else {
                                prop_assert!(!detail.contains("prop remove failed"));
                            }
                        }
                        if remove_mode == 2 {
                            prop_assert_eq!(leaf.state(), CgroupLeafState::AttachFailed);
                            prop_assert_eq!(leaf.containment_tier(), ContainmentTier::ProcessGroupOnly);
                            let refused_reattach = matches!(
                                leaf.attach_pid(pid),
                                Err(CgroupV2Error::AttachFailed { ref detail })
                                    if detail.contains("attach_failed")
                            );
                            prop_assert!(refused_reattach, "AttachFailed refuses reattach");
                            prop_assert!(fs.with_state(|s| s.dir_present));
                            if retry_via_drop {
                                drop(leaf);
                                prop_assert!(!fs.with_state(|s| s.dir_present));
                                prop_assert_eq!(fs.with_state(|s| s.kill_writes), 0);
                            } else {
                                prop_assert_eq!(leaf.cleanup_leaf(), Ok(()));
                                prop_assert_eq!(leaf.state(), CgroupLeafState::CleanedUp);
                                prop_assert!(!fs.with_state(|s| s.dir_present));
                            }
                        } else {
                            prop_assert_eq!(leaf.state(), CgroupLeafState::CleanedUp);
                            let refused_after_cleanup = matches!(
                                leaf.attach_pid(pid),
                                Err(CgroupV2Error::AttachFailed { ref detail })
                                    if detail.contains("cleaned_up")
                            );
                            prop_assert!(refused_after_cleanup, "CleanedUp refuses reattach");
                        }
                    } else {
                        prop_assert_eq!(leaf.attach_pid(pid), Ok(()));
                        prop_assert_eq!(leaf.state(), CgroupLeafState::Attached);
                        prop_assert_eq!(leaf.probe_empty(), Ok(CgroupProcsState::Populated));
                        prop_assert_eq!(leaf.attachment_timing(), CgroupAttachmentTiming::PostSpawn);
                        prop_assert_eq!(leaf.containment_tier(), ContainmentTier::ProcessGroupOnly);
                        let refused_attached = matches!(
                            leaf.attach_pid(pid),
                            Err(CgroupV2Error::AttachFailed { ref detail })
                                if detail.contains("attached")
                        );
                        prop_assert!(refused_attached, "Attached refuses reattach");
                    }
                }
            }
        }
    }

    mod attach_pre_exec_pid {
        use super::*;

        proptest! {
            #[test]
            fn pre_exec_attach_establishes_full_containment_and_fails_closed(
                raw_pid in 1u32..50_000,
                fail_write in any::<bool>(),
                remove_mode in 0u8..3,
            ) {
                let Ok(root) = CgroupV2Root::try_new("/sys/fs/cgroup/symbiote") else {
                    return Ok(());
                };
                let Some(pid) = NonZeroU32::new(raw_pid) else {
                    return Ok(());
                };
                let name = CgroupLeafName::for_spawn(pid, 2);
                let fs = PropCgroupFs::new(true, true);
                if let Ok(mut leaf) = CgroupV2Leaf::prepare(&root, &name, fs.clone()) {
                    if fail_write {
                        fs.with_state(|s| {
                            s.attach_err = Some(io::ErrorKind::PermissionDenied);
                            match remove_mode {
                                1 => s.remove_outcomes.push_back(Err(io::ErrorKind::NotFound)),
                                2 => s.remove_outcomes.push_back(Err(io::ErrorKind::ResourceBusy)),
                                _ => {}
                            }
                        });
                        let err = leaf.attach_pre_exec_pid(pid);
                        let is_attach_err = matches!(err, Err(CgroupV2Error::AttachFailed { .. }));
                        prop_assert!(is_attach_err, "pre-exec write failure returns AttachFailed");
                        if let Err(CgroupV2Error::AttachFailed { detail }) = err {
                            prop_assert!(detail.contains("prop attach failed"));
                            if remove_mode == 2 {
                                prop_assert!(detail.contains("prop remove failed"));
                            } else {
                                prop_assert!(!detail.contains("prop remove failed"));
                            }
                        }
                        if remove_mode == 2 {
                            prop_assert_eq!(leaf.state(), CgroupLeafState::AttachFailed);
                            prop_assert_eq!(leaf.containment_tier(), ContainmentTier::ProcessGroupOnly);
                            let refused_reattach = matches!(
                                leaf.attach_pre_exec_pid(pid),
                                Err(CgroupV2Error::AttachFailed { ref detail })
                                    if detail.contains("attach_failed")
                            );
                            prop_assert!(refused_reattach, "AttachFailed refuses pre-exec reattach");
                            prop_assert_eq!(leaf.cleanup_leaf(), Ok(()));
                            prop_assert_eq!(leaf.state(), CgroupLeafState::CleanedUp);
                        } else {
                            prop_assert_eq!(leaf.state(), CgroupLeafState::CleanedUp);
                        }
                    } else {
                        prop_assert_eq!(leaf.attach_pre_exec_pid(pid), Ok(()));
                        prop_assert_eq!(leaf.state(), CgroupLeafState::Attached);
                        prop_assert_eq!(leaf.probe_empty(), Ok(CgroupProcsState::Populated));
                        prop_assert_eq!(
                            leaf.attachment_timing(),
                            CgroupAttachmentTiming::PreExecAtomic
                        );
                        prop_assert_eq!(leaf.containment_tier(), ContainmentTier::FullContainment);
                        let refused_attached = matches!(
                            leaf.attach_pre_exec_pid(pid),
                            Err(CgroupV2Error::AttachFailed { ref detail })
                                if detail.contains("attached")
                        );
                        prop_assert!(refused_attached, "Attached refuses pre-exec reattach");
                    }
                }
            }
        }
    }

    mod cleanup_leaf {
        use super::*;

        proptest! {
            #[test]
            fn marks_cleaned_up_only_after_confirmed_removal_and_is_idempotent(
                raw_pid in 1u32..50_000,
                start_attach_failed in any::<bool>(),
                remove_mode in 0u8..3,
            ) {
                let Ok(root) = CgroupV2Root::try_new("/sys/fs/cgroup/symbiote") else {
                    return Ok(());
                };
                let Some(pid) = NonZeroU32::new(raw_pid) else {
                    return Ok(());
                };
                let name = CgroupLeafName::for_spawn(pid, 5);
                let fs = PropCgroupFs::new(true, true);
                if let Ok(mut leaf) = CgroupV2Leaf::prepare(&root, &name, fs.clone()) {
                    let expected_before = if start_attach_failed {
                        fs.with_state(|s| {
                            s.attach_err = Some(io::ErrorKind::PermissionDenied);
                            s.remove_outcomes.push_back(Err(io::ErrorKind::ResourceBusy));
                        });
                        prop_assert!(leaf.attach_pid(pid).is_err());
                        CgroupLeafState::AttachFailed
                    } else {
                        CgroupLeafState::Prepared
                    };
                    prop_assert_eq!(leaf.state(), expected_before);
                    fs.with_state(|s| match remove_mode {
                        1 => s.remove_outcomes.push_back(Err(io::ErrorKind::NotFound)),
                        2 => s.remove_outcomes.push_back(Err(io::ErrorKind::ResourceBusy)),
                        _ => {}
                    });
                    if remove_mode == 2 {
                        let is_cleanup_err = matches!(
                            leaf.cleanup_leaf(),
                            Err(CgroupV2Error::CleanupFailed { .. })
                        );
                        prop_assert!(is_cleanup_err, "busy cleanup returns CleanupFailed");
                        prop_assert_eq!(leaf.state(), expected_before);
                        prop_assert_eq!(leaf.cleanup_leaf(), Ok(()));
                    } else {
                        prop_assert_eq!(leaf.cleanup_leaf(), Ok(()));
                    }
                    prop_assert_eq!(leaf.state(), CgroupLeafState::CleanedUp);
                    let calls = fs.with_state(|s| s.remove_calls);
                    prop_assert_eq!(leaf.cleanup_leaf(), Ok(()));
                    prop_assert_eq!(fs.with_state(|s| s.remove_calls), calls);
                }
            }
        }
    }

    mod attachment_timing {
        use verin::ClosedSet as _;

        use super::*;

        proptest! {
            #[test]
            fn reflects_chosen_attachment_path(
                raw_pid in 1u32..50_000,
                pre_exec in any::<bool>(),
                timing_idx in 0usize..CgroupAttachmentTiming::COUNT,
            ) {
                let timing = CgroupAttachmentTiming::members()[timing_idx];
                prop_assert_eq!(
                    timing.proves_lifetime_containment(),
                    timing == CgroupAttachmentTiming::PreExecAtomic
                );
                let Ok(root) = CgroupV2Root::try_new("/sys/fs/cgroup/symbiote") else {
                    return Ok(());
                };
                let Some(pid) = NonZeroU32::new(raw_pid) else {
                    return Ok(());
                };
                let name = CgroupLeafName::for_spawn(pid, 3);
                let fs = PropCgroupFs::new(true, true);
                if let Ok(mut leaf) = CgroupV2Leaf::prepare(&root, &name, fs) {
                    if pre_exec {
                        prop_assert_eq!(leaf.attach_pre_exec_pid(pid), Ok(()));
                        prop_assert_eq!(
                            leaf.attachment_timing(),
                            CgroupAttachmentTiming::PreExecAtomic
                        );
                    } else {
                        prop_assert_eq!(leaf.attach_pid(pid), Ok(()));
                        prop_assert_eq!(leaf.attachment_timing(), CgroupAttachmentTiming::PostSpawn);
                    }
                }
            }
        }
    }

    mod containment_tier {
        use verin::ClosedSet as _;

        use super::*;

        proptest! {
            #[test]
            fn matches_attachment_timing_and_state(
                raw_pid in 1u32..50_000,
                pre_exec in any::<bool>(),
                timing_idx in 0usize..CgroupAttachmentTiming::COUNT,
                state_idx in 0usize..CgroupLeafState::COUNT,
            ) {
                let timing = CgroupAttachmentTiming::members()[timing_idx];
                let state = CgroupLeafState::members()[state_idx];
                let expected = if timing == CgroupAttachmentTiming::PreExecAtomic
                    && state.is_active_containment()
                {
                    ContainmentTier::FullContainment
                } else {
                    ContainmentTier::ProcessGroupOnly
                };
                prop_assert_eq!(timing.containment_tier_for_state(state), expected);

                let Ok(root) = CgroupV2Root::try_new("/sys/fs/cgroup/symbiote") else {
                    return Ok(());
                };
                let Some(pid) = NonZeroU32::new(raw_pid) else {
                    return Ok(());
                };
                let name = CgroupLeafName::for_spawn(pid, 4);
                let fs = PropCgroupFs::new(true, true);
                if let Ok(mut leaf) = CgroupV2Leaf::prepare(&root, &name, fs) {
                    prop_assert_eq!(leaf.containment_tier(), ContainmentTier::ProcessGroupOnly);
                    if pre_exec {
                        prop_assert_eq!(leaf.attach_pre_exec_pid(pid), Ok(()));
                        prop_assert_eq!(leaf.containment_tier(), ContainmentTier::FullContainment);
                    } else {
                        prop_assert_eq!(leaf.attach_pid(pid), Ok(()));
                        prop_assert_eq!(leaf.containment_tier(), ContainmentTier::ProcessGroupOnly);
                    }
                    prop_assert_eq!(leaf.cleanup_leaf(), Ok(()));
                    prop_assert_eq!(leaf.containment_tier(), ContainmentTier::ProcessGroupOnly);
                }
            }
        }
    }
}

mod cgroup_attachment_timing {
    use super::super::CgroupAttachmentTiming;
    use super::*;

    mod proves_lifetime_containment {
        use verin::ClosedSet as _;

        use super::*;

        proptest! {
            #[test]
            fn partitions_all_variants(idx in 0usize..CgroupAttachmentTiming::COUNT) {
                let timing = CgroupAttachmentTiming::members()[idx];
                prop_assert_eq!(
                    timing.proves_lifetime_containment(),
                    timing == CgroupAttachmentTiming::PreExecAtomic
                );
                prop_assert_eq!(CgroupAttachmentTiming::default(), CgroupAttachmentTiming::PostSpawn);
            }
        }
    }

    mod containment_tier_for_state {
        use verin::ClosedSet as _;

        use super::*;

        proptest! {
            #[test]
            fn post_spawn_never_claims_full_containment_in_any_state(
                timing_idx in 0usize..CgroupAttachmentTiming::COUNT,
                state_idx in 0usize..CgroupLeafState::COUNT,
            ) {
                let timing = CgroupAttachmentTiming::members()[timing_idx];
                let state = CgroupLeafState::members()[state_idx];
                let expected = if timing == CgroupAttachmentTiming::PreExecAtomic
                    && state.is_active_containment()
                {
                    ContainmentTier::FullContainment
                } else {
                    ContainmentTier::ProcessGroupOnly
                };
                prop_assert_eq!(timing.containment_tier_for_state(state), expected);
            }
        }
    }
}

mod prepare_cgroup_leaf_with_temp_id {
    use symbiote_runtime::ManualTempIdPort;

    use super::*;

    proptest! {
        #[test]
        fn derives_leaf_path_from_injected_owner_and_seq_iff_root_ready(
            owner_offset in 0u32..50_000,
            seq in any::<u64>(),
            has_procs in any::<bool>(),
            has_kill in any::<bool>(),
        ) {
            if let Ok(root) = CgroupV2Root::try_new("/sys/fs/cgroup/symbiote") {
                let owner = NonZeroU32::MIN.saturating_add(owner_offset);
                let temp_id = ManualTempIdPort::new("/tmp", owner).with_initial_seq(seq);
                let fs = PropCgroupFs::new(has_procs, has_kill);
                let leaf = super::super::prepare_cgroup_leaf_with_temp_id(&root, fs, &temp_id);
                if has_procs && has_kill {
                    let expected = format!("/sys/fs/cgroup/symbiote/symbiote-p{}-{seq}", owner.get());
                    prop_assert_eq!(
                        leaf.as_ref().map(|item| item.leaf_dir().to_string_lossy().into_owned()),
                        Some(expected)
                    );
                } else {
                    prop_assert!(leaf.is_none());
                }
            }
        }
    }
}

mod full_cgroup_contracts {
    use core::hash::{Hash as _, Hasher as _};
    use core::num::NonZeroU32;
    use core::str::FromStr as _;
    use std::collections::hash_map::DefaultHasher;
    use std::io;
    use std::path::Path;
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::cgroup::{
        CgroupAttachmentTiming, CgroupControlFile, CgroupLeafName, CgroupLeafState,
        CgroupProcsState, CgroupV2Error, CgroupV2Fs, CgroupV2Leaf, CgroupV2Root, ContainmentTier,
        OsCgroupV2Fs, parse_own_cgroup_v2_root, read_cgroup_v2_root_from_path,
    };

    struct FsControl {
        create_result: Result<(), io::ErrorKind>,
        has_procs: bool,
        has_kill: bool,
        write_procs_result: Result<(), io::ErrorKind>,
        write_kill_result: Result<(), io::ErrorKind>,
        procs_contents: Result<String, io::ErrorKind>,
        remove_result: Result<(), io::ErrorKind>,
    }

    #[derive(Clone)]
    struct ConfigurableCgroupFs(Arc<Mutex<FsControl>>);

    impl ConfigurableCgroupFs {
        fn ok() -> Self {
            Self(Arc::new(Mutex::new(FsControl {
                create_result: Ok(()),
                has_procs: true,
                has_kill: true,
                write_procs_result: Ok(()),
                write_kill_result: Ok(()),
                procs_contents: Ok(String::new()),
                remove_result: Ok(()),
            })))
        }
    }

    impl CgroupV2Fs for ConfigurableCgroupFs {
        fn create_leaf_dir(&self, _leaf_dir: &Path) -> io::Result<()> {
            let guard = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.create_result.map_err(|kind| io::Error::new(kind, "create failed"))
        }

        fn remove_leaf_dir(&self, _leaf_dir: &Path) -> io::Result<()> {
            let guard = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            match guard.remove_result {
                Ok(()) => Ok(()),
                Err(kind) => Err(io::Error::new(kind, "remove err")),
            }
        }

        fn control_file_exists(&self, _leaf_dir: &Path, file: CgroupControlFile) -> bool {
            let guard = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            match file {
                CgroupControlFile::Procs => guard.has_procs,
                CgroupControlFile::Kill => guard.has_kill,
            }
        }

        fn write_control_file(
            &self,
            _leaf_dir: &Path,
            file: CgroupControlFile,
            _bytes: &[u8],
        ) -> io::Result<()> {
            let guard = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            match file {
                CgroupControlFile::Procs => guard
                    .write_procs_result
                    .map_err(|kind| io::Error::new(kind, "write procs failed")),
                CgroupControlFile::Kill => guard
                    .write_kill_result
                    .map_err(|kind| io::Error::new(kind, "write kill failed")),
            }
        }

        fn read_control_file(
            &self,
            _leaf_dir: &Path,
            _file: CgroupControlFile,
        ) -> io::Result<String> {
            let guard = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            match &guard.procs_contents {
                Ok(s) => Ok(s.clone()),
                Err(kind) => Err(io::Error::new(*kind, "read failed")),
            }
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(16))]

        #[test]
        fn cgroup_types_os_fs_leaf_lifecycle_and_proc_parser_enforce_all_contracts(
            leaf_seg in "[a-z0-9]{1,8}",
            pid_raw in 1u32..=100_000,
        ) {
            // 1. CgroupV2Root & CgroupLeafName traits (try_new errors, Display, Debug, FromStr, TryFrom, Serialize/Deserialize, JsonSchema, Clone).
            prop_assert!(CgroupV2Root::try_new("").is_err());
            prop_assert!(CgroupV2Root::try_new("/sys/../etc").is_err());
            prop_assert!(CgroupV2Root::try_new("relative/path").is_err());
            prop_assert!(CgroupLeafName::try_new("Leaf-A_01.scope").is_ok());
            prop_assert!(CgroupLeafName::try_new("").is_err());
            prop_assert!(CgroupLeafName::try_new(".").is_err());
            prop_assert!(CgroupLeafName::try_new("..").is_err());
            prop_assert!(CgroupLeafName::try_new("bad/leaf").is_err());
            let bad_brace = "a{b";
            prop_assert!(CgroupLeafName::try_new(bad_brace).is_err());
            prop_assert!(CgroupLeafName::try_new("a[b").is_err());
            prop_assert!(CgroupLeafName::try_new("a@b").is_err());

            let root_res = CgroupV2Root::try_from("/sys/fs/cgroup/symbiote");
            let leaf_res = CgroupLeafName::try_from(format!("leaf-{leaf_seg}").as_str());
            prop_assert!(root_res.is_ok() && leaf_res.is_ok());
            if let (Ok(root), Ok(leaf_name), Some(pid)) = (root_res, leaf_res, NonZeroU32::new(pid_raw)) {
                prop_assert_eq!(CgroupV2Root::from_str(root.as_str()), Ok(root.clone()));
                prop_assert_eq!(root.to_string(), root.as_str());
                let rdbg = format!("{root:?}");
                prop_assert!(rdbg.contains("CgroupV2Root"));
                let rj = serde_json::to_string(&root).ok();
                prop_assert_eq!(rj.as_deref().and_then(|s| serde_json::from_str::<CgroupV2Root>(s).ok()), Some(root.clone()));
                prop_assert!(serde_json::from_str::<CgroupV2Root>("\"relative\"").is_err());
                prop_assert!(serde_json::from_str::<CgroupV2Root>("123").is_err());
                prop_assert!(schemars::schema_for!(CgroupV2Root).as_object().is_some());

                prop_assert_eq!(CgroupLeafName::from_str(leaf_name.as_str()), Ok(leaf_name.clone()));
                prop_assert_eq!(leaf_name.to_string(), leaf_name.as_str());
                let ldbg = format!("{leaf_name:?}");
                prop_assert!(ldbg.contains("CgroupLeafName"));
                let lj = serde_json::to_string(&leaf_name).ok();
                prop_assert_eq!(lj.as_deref().and_then(|s| serde_json::from_str::<CgroupLeafName>(s).ok()), Some(leaf_name.clone()));
                prop_assert!(serde_json::from_str::<CgroupLeafName>("\".\"").is_err());
                prop_assert!(serde_json::from_str::<CgroupLeafName>("123").is_err());
                prop_assert!(schemars::schema_for!(CgroupLeafName).as_object().is_some());

                let io_err = CgroupV2Error::KillFailed { detail: "eperm".to_owned() }.into_io_error();
                prop_assert_eq!(io_err.kind(), io::ErrorKind::Other);

                // 2. Full CgroupV2Leaf<ConfigurableCgroupFs> lifecycle + trait impls + Drop in every state!
                let fs_fail = ConfigurableCgroupFs::ok();
                fs_fail.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner).create_result = Err(io::ErrorKind::Other);
                prop_assert!(matches!(
                    CgroupV2Leaf::prepare(&root, &leaf_name, fs_fail),
                    Err(CgroupV2Error::CreateLeafFailed { .. })
                ), "create failure returns CreateLeafFailed");

                let fs_noprocs = ConfigurableCgroupFs::ok();
                fs_noprocs.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner).has_procs = false;
                prop_assert!(matches!(
                    CgroupV2Leaf::prepare(&root, &leaf_name, fs_noprocs),
                    Err(CgroupV2Error::KillControlUnsupported { .. })
                ), "missing procs returns KillControlUnsupported");

                // Prepare + attach_pid failure -> cleans up and transitions to CleanedUp!
                let fs_wfail = ConfigurableCgroupFs::ok();
                fs_wfail.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner).write_procs_result = Err(io::ErrorKind::Other);
                if let Ok(mut leaf_wf) = CgroupV2Leaf::prepare(&root, &leaf_name, fs_wfail) {
                    prop_assert!(leaf_wf.attach_pid(pid).is_err());
                    prop_assert_eq!(leaf_wf.state(), CgroupLeafState::CleanedUp);
                    prop_assert_eq!(leaf_wf.kill_cgroup(), Ok(()));
                    prop_assert_eq!(leaf_wf.probe_empty(), Ok(CgroupProcsState::Empty));
                    prop_assert_eq!(leaf_wf.cleanup_leaf(), Ok(()));
                }

                // Drop while Prepared!
                let fs_prep = ConfigurableCgroupFs::ok();
                if let Ok(leaf_p) = CgroupV2Leaf::prepare(&root, &leaf_name, fs_prep) {
                    prop_assert_eq!(leaf_p.state(), CgroupLeafState::Prepared);
                    prop_assert_eq!(leaf_p.containment_tier(), ContainmentTier::ProcessGroupOnly);
                    prop_assert!(leaf_p.procs_path().ends_with("cgroup.procs"));
                    drop(leaf_p);
                }

                // attach_pre_exec_pid + Debug/PartialEq/Ord/Hash + Drop while Attached!
                let fs_a = ConfigurableCgroupFs::ok();
                let fs_b = ConfigurableCgroupFs::ok();
                if let (Ok(mut la), Ok(mut lb)) = (
                    CgroupV2Leaf::prepare(&root, &leaf_name, fs_a),
                    CgroupV2Leaf::prepare(&root, &leaf_name, fs_b),
                ) {
                    prop_assert_eq!(la.attach_pre_exec_pid(pid), Ok(()));
                    prop_assert!(la.attach_pid(pid).is_err());
                    prop_assert_eq!(la.attachment_timing(), CgroupAttachmentTiming::PreExecAtomic);
                    prop_assert_eq!(la.containment_tier(), ContainmentTier::FullContainment);
                    prop_assert_eq!(lb.enter_by_launcher(), Ok(()));
                    prop_assert!(lb.enter_by_launcher().is_err());
                    prop_assert_eq!(&la, &lb);
                    prop_assert_eq!(la.partial_cmp(&lb), Some(core::cmp::Ordering::Equal));
                    // Also cover PartialEq/Ord when state, attachment_timing, or leaf_dir differ!
                    if let (Ok(other_name), Ok(lc_prep)) = (
                        CgroupLeafName::try_new(format!("other-{leaf_seg}")),
                        CgroupV2Leaf::prepare(&root, &leaf_name, ConfigurableCgroupFs::ok()),
                    ) {
                        prop_assert_ne!(&la, &lc_prep);
                        let _ = la.cmp(&lc_prep);
                        if let Ok(mut lc_post) = CgroupV2Leaf::prepare(&root, &leaf_name, ConfigurableCgroupFs::ok()) {
                            prop_assert_eq!(lc_post.attach_pid(pid), Ok(()));
                            prop_assert_ne!(&la, &lc_post);
                            let _ = la.cmp(&lc_post);
                        }
                        if let Ok(ld_other) = CgroupV2Leaf::prepare(&root, &other_name, ConfigurableCgroupFs::ok()) {
                            prop_assert_ne!(&la, &ld_other);
                            let _ = la.cmp(&ld_other);
                        }
                    }
                    let ladbg = format!("{la:?}");
                    prop_assert!(ladbg.contains("CgroupV2Leaf"));
                    let mut h = DefaultHasher::new();
                    la.hash(&mut h);
                    let _ = h.finish();
                    drop(la);
                    drop(lb);
                }

                // Full kill/probe/cleanup error and success matrix on one ConfigurableCgroupFs!
                let fs_full = ConfigurableCgroupFs::ok();
                if let Ok(mut leaf) = CgroupV2Leaf::prepare(&root, &leaf_name, fs_full.clone()) {
                    prop_assert_eq!(leaf.attach_pid(pid), Ok(()));
                    fs_full.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner).write_kill_result = Err(io::ErrorKind::Other);
                    prop_assert!(matches!(leaf.kill_cgroup(), Err(CgroupV2Error::KillFailed { .. })), "kill err");
                    fs_full.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner).write_kill_result = Ok(());
                    prop_assert_eq!(leaf.kill_cgroup(), Ok(()));

                    fs_full.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner).procs_contents = Err(io::ErrorKind::PermissionDenied);
                    prop_assert!(matches!(leaf.probe_empty(), Err(CgroupV2Error::ProbeFailed { .. })), "probe err");
                    fs_full.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner).procs_contents = Ok("not-a-pid\n".to_owned());
                    prop_assert!(matches!(leaf.probe_empty(), Err(CgroupV2Error::MalformedProcs { .. })), "malformed procs");
                    fs_full.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner).procs_contents = Ok(format!("\n{}\n", pid.get()));
                    prop_assert_eq!(leaf.probe_empty(), Ok(CgroupProcsState::Populated));
                    fs_full.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner).procs_contents = Ok("\n  \n".to_owned());
                    prop_assert_eq!(leaf.probe_empty(), Ok(CgroupProcsState::Empty));

                    fs_full.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove_result = Err(io::ErrorKind::PermissionDenied);
                    prop_assert!(matches!(leaf.cleanup_leaf(), Err(CgroupV2Error::CleanupFailed { .. })), "cleanup err");
                    fs_full.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove_result = Err(io::ErrorKind::NotFound);
                    prop_assert_eq!(leaf.cleanup_leaf(), Ok(()));
                }
                let fs_rm_ok = ConfigurableCgroupFs::ok();
                if let Ok(mut leaf_ok) = CgroupV2Leaf::prepare(&root, &leaf_name, fs_rm_ok) {
                    prop_assert_eq!(leaf_ok.cleanup_leaf(), Ok(()));
                }
                // Exercise missing Procs AND missing Kill on the same ConfigurableCgroupFs instantiation!
                let fs_no_procs = ConfigurableCgroupFs::ok();
                fs_no_procs.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner).has_procs = false;
                prop_assert!(CgroupV2Leaf::prepare(&root, &leaf_name, fs_no_procs).is_err());
                let fs_no_kill = ConfigurableCgroupFs::ok();
                fs_no_kill.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner).has_kill = false;
                prop_assert!(CgroupV2Leaf::prepare(&root, &leaf_name, fs_no_kill).is_err());

                // 3. OsCgroupV2Fs + parse_own_cgroup_v2_root + read_cgroup_v2_root_from_path!
                prop_assert_eq!(
                    parse_own_cgroup_v2_root("1:cpu:/x\n0::/user.slice\n").map(|r| r.as_str().to_owned()),
                    Some("/sys/fs/cgroup/user.slice".to_owned())
                );
                prop_assert_eq!(
                    parse_own_cgroup_v2_root("0::/\n").map(|r| r.as_str().to_owned()),
                    Some("/sys/fs/cgroup".to_owned())
                );
                prop_assert_eq!(parse_own_cgroup_v2_root("1:cpu:/x\n"), None);

                let tmp_base = std::env::temp_dir().join(format!(
                    "sym-cg-prop-{}-{}-{leaf_seg}",
                    std::process::id(),
                    pid.get()
                ));
                drop(std::fs::remove_dir_all(&tmp_base));
                if std::fs::create_dir_all(&tmp_base).is_ok() {
                    let proc_file = tmp_base.join("proc_cgroup");
                    if std::fs::write(&proc_file, "0::/test.slice\n").is_ok() {
                        prop_assert!(read_cgroup_v2_root_from_path(&proc_file).is_some());
                    }
                    prop_assert_eq!(read_cgroup_v2_root_from_path(&tmp_base.join("missing")), None);
                    prop_assert_eq!(read_cgroup_v2_root_from_path(&tmp_base), None);

                    let os_fs = OsCgroupV2Fs::new();
                    let os_leaf_dir = tmp_base.join("leaf");
                    prop_assert!(os_fs.create_leaf_dir(&os_leaf_dir).is_ok());
                    prop_assert!(!os_fs.control_file_exists(&os_leaf_dir, CgroupControlFile::Procs));
                    prop_assert!(os_fs.write_control_file(&os_leaf_dir, CgroupControlFile::Procs, b"123\n").is_ok());
                    prop_assert!(os_fs.control_file_exists(&os_leaf_dir, CgroupControlFile::Procs));
                    let read_back = os_fs.read_control_file(&os_leaf_dir, CgroupControlFile::Procs).ok();
                    prop_assert_eq!(read_back.as_deref(), Some("123\n"));
                    drop(std::fs::remove_file(os_leaf_dir.join("cgroup.procs")));
                    prop_assert!(os_fs.remove_leaf_dir(&os_leaf_dir).is_ok());

                    #[cfg(target_os = "linux")]
                    {
                        if let Ok(tmp_root) = CgroupV2Root::try_new(tmp_base.to_string_lossy().into_owned()) {
                            prop_assert!(!crate::cgroup::is_os_cgroup_v2_root_ready(&tmp_root));
                            prop_assert!(crate::cgroup::prepare_os_cgroup_leaf(&tmp_root).is_err());
                            drop(crate::cgroup::own_cgroup_v2_root());
                            let existing_dir = tmp_base.join("existing");
                            if std::fs::create_dir_all(&existing_dir).is_ok() {
                                let existing_leaf = CgroupV2Leaf::prepared_os_leaf_in_existing_dir(existing_dir);
                                prop_assert_eq!(existing_leaf.state(), CgroupLeafState::Prepared);
                            }
                        }
                    }

                    drop(std::fs::remove_dir_all(&tmp_base));
                }
            }
        }
    }
}
