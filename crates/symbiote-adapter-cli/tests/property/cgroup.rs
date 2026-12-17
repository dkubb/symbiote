use core::num::NonZeroU32;
use std::io;
use std::path::Path;
use std::sync::Mutex;

use proptest::prelude::*;

use super::{
    CgroupControlFile, CgroupLeafName, CgroupLeafState, CgroupProcsState, CgroupV2Error,
    CgroupV2Fs, CgroupV2Leaf, CgroupV2Root, is_delegated_cgroup_v2_root_ready,
};
use crate::runner::ContainmentTier;

#[derive(Debug, Default)]
struct PropCgroupFs {
    has_procs: bool,
    has_kill: bool,
    pids: Mutex<Vec<u32>>,
}

impl PropCgroupFs {
    fn new(has_procs: bool, has_kill: bool) -> Self {
        Self { has_procs, has_kill, pids: Mutex::new(Vec::new()) }
    }
}

impl CgroupV2Fs for PropCgroupFs {
    fn create_leaf_dir(&self, _leaf_dir: &Path) -> io::Result<()> {
        Ok(())
    }

    fn remove_leaf_dir(&self, _leaf_dir: &Path) -> io::Result<()> {
        Ok(())
    }

    fn control_file_exists(&self, _leaf_dir: &Path, file: CgroupControlFile) -> bool {
        match file {
            CgroupControlFile::Procs => self.has_procs,
            CgroupControlFile::Kill => self.has_kill,
        }
    }

    fn write_control_file(
        &self,
        _leaf_dir: &Path,
        file: CgroupControlFile,
        bytes: &[u8],
    ) -> io::Result<()> {
        let mut guard =
            self.pids.lock().map_err(|_| io::Error::other("prop cgroup lock poisoned"))?;
        match file {
            CgroupControlFile::Procs => {
                let pid = core::str::from_utf8(bytes)
                    .ok()
                    .and_then(|s| s.trim().parse::<u32>().ok())
                    .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "bad pid"))?;
                guard.push(pid);
                Ok(())
            }
            CgroupControlFile::Kill => {
                guard.clear();
                Ok(())
            }
        }
    }

    fn read_control_file(&self, _leaf_dir: &Path, _file: CgroupControlFile) -> io::Result<String> {
        let guard = self.pids.lock().map_err(|_| io::Error::other("prop cgroup lock poisoned"))?;
        Ok(guard.iter().map(u32::to_string).collect::<Vec<_>>().join("\n"))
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
    use super::*;

    mod is_active_containment {
        use super::*;

        proptest! {
            #[test]
            fn active_and_cleaned_up_are_always_disjoint(idx in 0usize..4) {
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
            fn matches_cleaned_up_variant_for_every_member(idx in 0usize..4) {
                let state = CgroupLeafState::members()[idx];
                prop_assert_eq!(state.is_cleaned_up(), state == CgroupLeafState::CleanedUp);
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
                has_kill in any::<bool>(),
                pre_exec in any::<bool>(),
            ) {
                let Ok(root) = CgroupV2Root::try_new("/sys/fs/cgroup/symbiote") else {
                    return Ok(());
                };
                let Some(pid) = NonZeroU32::new(raw_pid) else {
                    return Ok(());
                };
                let name = CgroupLeafName::for_spawn(pid, seq);
                let fs = PropCgroupFs::new(true, has_kill);
                let res = CgroupV2Leaf::prepare(&root, &name, fs);
                if !has_kill {
                    let unsupported =
                        matches!(res, Err(CgroupV2Error::KillControlUnsupported { .. }));
                    prop_assert!(unsupported);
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
            fn post_spawn_attach_always_stays_process_group_only(raw_pid in 1u32..50_000) {
                let Ok(root) = CgroupV2Root::try_new("/sys/fs/cgroup/symbiote") else {
                    return Ok(());
                };
                let Some(pid) = NonZeroU32::new(raw_pid) else {
                    return Ok(());
                };
                let name = CgroupLeafName::for_spawn(pid, 1);
                let fs = PropCgroupFs::new(true, true);
                if let Ok(mut leaf) = CgroupV2Leaf::prepare(&root, &name, fs) {
                    prop_assert_eq!(leaf.attach_pid(pid), Ok(()));
                    prop_assert_eq!(leaf.state(), CgroupLeafState::Attached);
                    prop_assert_eq!(leaf.probe_empty(), Ok(CgroupProcsState::Populated));
                    prop_assert_eq!(leaf.attachment_timing(), CgroupAttachmentTiming::PostSpawn);
                    prop_assert_eq!(leaf.containment_tier(), ContainmentTier::ProcessGroupOnly);
                }
            }
        }
    }

    mod attach_pre_exec_pid {
        use super::*;

        proptest! {
            #[test]
            fn pre_exec_attach_establishes_full_containment_while_active(raw_pid in 1u32..50_000) {
                let Ok(root) = CgroupV2Root::try_new("/sys/fs/cgroup/symbiote") else {
                    return Ok(());
                };
                let Some(pid) = NonZeroU32::new(raw_pid) else {
                    return Ok(());
                };
                let name = CgroupLeafName::for_spawn(pid, 2);
                let fs = PropCgroupFs::new(true, true);
                if let Ok(mut leaf) = CgroupV2Leaf::prepare(&root, &name, fs) {
                    prop_assert_eq!(leaf.attach_pre_exec_pid(pid), Ok(()));
                    prop_assert_eq!(leaf.state(), CgroupLeafState::Attached);
                    prop_assert_eq!(leaf.probe_empty(), Ok(CgroupProcsState::Populated));
                    prop_assert_eq!(leaf.attachment_timing(), CgroupAttachmentTiming::PreExecAtomic);
                    prop_assert_eq!(leaf.containment_tier(), ContainmentTier::FullContainment);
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
