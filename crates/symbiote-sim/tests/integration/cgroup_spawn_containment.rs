//! Deterministic spawn-to-attach cgroup v2 containment ordering integration tests.
//!
//! Verifies that post-spawn cgroup PID migration (`CgroupAttachmentTiming::PostSpawn`)
//! leaves a spawn-to-attach escape window in which a child can fork a `setsid()`
//! descendant outside the leaf cgroup, and therefore honestly reports
//! `ContainmentTier::ProcessGroupOnly` without fabricating `FullContainment` or
//! `SessionEscapeStatus::Contained`, whereas atomic pre-exec placement
//! (`CgroupAttachmentTiming::PreExecAtomic`) closes the window and proves
//! `ContainmentTier::FullContainment` + `SessionEscapeStatus::Contained`.

#![forbid(unsafe_code)]
#![deny(clippy::wildcard_enum_match_arm)]
#![cfg(feature = "adapters")]

use core::num::NonZeroU32;
use core::str::FromStr as _;
use std::io;
use std::sync::{Arc, Mutex};

use symbiote_adapter_cli::{
    CgroupAttachmentTiming, CgroupLeafName, CgroupProcsState, CgroupV2Error, CgroupV2Leaf,
    CgroupV2Root, ChildEnvPolicy, ChildOutputStream, ChildStdinStream, CliTimeoutSecs, CommandArgs,
    CommandSpec, CommandStdin, ConfirmedTermination, ContainmentTier, GroupKillOutcome,
    GroupProbeStatus, LeaderPollStatus, ManagedChildPort, ProcessControlPort, ProcessExit,
    ProcessSpawner as _, ProgramName, SessionEscapeStatus, SpawnedProcess as _, StdProcessRunner,
    TerminationProofBasis,
};
use symbiote_sim::{SimCgroupV2Fs, SimClock};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LifecycleStep {
    LeafPrepared,
    ChildSpawned,
    PreAttachSetsidForked { escapee_pid: u32 },
    PostSpawnAttached { leader_pid: u32 },
    PreExecAtomicPlaced { leader_pid: u32 },
    PostAttachSetsidForked { descendant_pid: u32 },
    CgroupKillIssued,
    LeafCleanedUp,
}

struct OrderedCgroupChild {
    leaf: CgroupV2Leaf<SimCgroupV2Fs>,
    trace: Arc<Mutex<Vec<LifecycleStep>>>,
    untracked_escapee_alive: bool,
    exited: bool,
}

impl ManagedChildPort for OrderedCgroupChild {
    fn poll_leader_state(&mut self) -> io::Result<LeaderPollStatus> {
        if self.exited {
            Ok(LeaderPollStatus::ExitedUnreaped)
        } else {
            Ok(LeaderPollStatus::Running)
        }
    }

    fn try_wait_exit(&mut self) -> io::Result<Option<ProcessExit>> {
        Ok(Some(if self.exited { ProcessExit::SUCCESS } else { ProcessExit::Signaled }))
    }

    fn kill_process_group(&mut self) -> io::Result<GroupKillOutcome> {
        self.leaf.kill_cgroup().map_err(CgroupV2Error::into_io_error)?;
        if let Ok(mut log) = self.trace.lock() {
            log.push(LifecycleStep::CgroupKillIssued);
        }
        Ok(GroupKillOutcome::Signaled)
    }

    fn kill_direct_child(&mut self) -> io::Result<()> {
        Ok(())
    }

    fn probe_group_stopped(&mut self) -> io::Result<GroupProbeStatus> {
        match self.leaf.probe_empty().map_err(CgroupV2Error::into_io_error)? {
            CgroupProcsState::Empty => Ok(GroupProbeStatus::NoLiveMembers),
            CgroupProcsState::Populated => Ok(GroupProbeStatus::LiveMembersRemain),
        }
    }

    fn adopt_orphan_on_drop(&self) -> bool {
        false
    }

    fn containment_tier(&self) -> ContainmentTier {
        self.leaf.containment_tier()
    }

    fn session_escape_status(&self) -> SessionEscapeStatus {
        if self.untracked_escapee_alive {
            SessionEscapeStatus::EscapeDetected
        } else {
            match self.leaf.containment_tier() {
                ContainmentTier::FullContainment => SessionEscapeStatus::Contained,
                ContainmentTier::ProcessGroupOnly => {
                    SessionEscapeStatus::UnverifiedProcessGroupOnly
                }
            }
        }
    }

    fn finalize_containment(&mut self) -> io::Result<()> {
        self.leaf.cleanup_leaf().map_err(CgroupV2Error::into_io_error)?;
        if let Ok(mut log) = self.trace.lock() {
            log.push(LifecycleStep::LeafCleanedUp);
        }
        Ok(())
    }
}

struct OrderedCgroupControlPort {
    root: CgroupV2Root,
    fs: SimCgroupV2Fs,
    timing: CgroupAttachmentTiming,
    trace: Arc<Mutex<Vec<LifecycleStep>>>,
    seq: u64,
    pre_attach_escape: bool,
    exited_immediately: bool,
}

impl ProcessControlPort for OrderedCgroupControlPort {
    type Child = OrderedCgroupChild;

    fn containment_tier(&self) -> ContainmentTier {
        match self.timing {
            CgroupAttachmentTiming::PreExecAtomic => ContainmentTier::FullContainment,
            CgroupAttachmentTiming::PostSpawn => ContainmentTier::ProcessGroupOnly,
        }
    }

    fn spawn_child(
        &mut self,
        _spec: &CommandSpec,
        _env_policy: &ChildEnvPolicy,
    ) -> io::Result<Self::Child> {
        let Some(leader_pid) = NonZeroU32::new(7_000) else {
            return Err(io::Error::other("invalid leader pid"));
        };
        let Some(post_attach_descendant) = NonZeroU32::new(7_002) else {
            return Err(io::Error::other("invalid descendant pid"));
        };
        let leaf_name = CgroupLeafName::for_spawn(leader_pid, self.seq);
        self.seq = self.seq.saturating_add(1);
        let mut leaf = CgroupV2Leaf::prepare(&self.root, &leaf_name, self.fs.clone())
            .map_err(CgroupV2Error::into_io_error)?;
        if let Ok(mut log) = self.trace.lock() {
            log.push(LifecycleStep::LeafPrepared);
        }

        let untracked_escapee_alive = match self.timing {
            CgroupAttachmentTiming::PostSpawn => {
                // Simulate command.spawn() running BEFORE leaf.attach_pid(leader_pid).
                if let Ok(mut log) = self.trace.lock() {
                    log.push(LifecycleStep::ChildSpawned);
                }
                let escaped = if self.pre_attach_escape {
                    // Escapee forks and calls setsid() before attach_pid executes;
                    // it never enters the leaf's cgroup.procs.
                    if let Ok(mut log) = self.trace.lock() {
                        log.push(LifecycleStep::PreAttachSetsidForked { escapee_pid: 7_001 });
                    }
                    true
                } else {
                    false
                };
                leaf.attach_pid(leader_pid).map_err(CgroupV2Error::into_io_error)?;
                if let Ok(mut log) = self.trace.lock() {
                    log.push(LifecycleStep::PostSpawnAttached { leader_pid: leader_pid.get() });
                }
                let _added = self.fs.add_descendant_pid(leaf.leaf_dir(), post_attach_descendant);
                if let Ok(mut log) = self.trace.lock() {
                    log.push(LifecycleStep::PostAttachSetsidForked {
                        descendant_pid: post_attach_descendant.get(),
                    });
                }
                escaped
            }
            CgroupAttachmentTiming::PreExecAtomic => {
                // Atomic pre-exec placement: zero child instructions run outside the leaf.
                leaf.attach_pre_exec_pid(leader_pid).map_err(CgroupV2Error::into_io_error)?;
                if let Ok(mut log) = self.trace.lock() {
                    log.push(LifecycleStep::PreExecAtomicPlaced { leader_pid: leader_pid.get() });
                    log.push(LifecycleStep::ChildSpawned);
                }
                let _added = self.fs.add_descendant_pid(leaf.leaf_dir(), post_attach_descendant);
                if let Ok(mut log) = self.trace.lock() {
                    log.push(LifecycleStep::PostAttachSetsidForked {
                        descendant_pid: post_attach_descendant.get(),
                    });
                }
                false
            }
        };

        Ok(OrderedCgroupChild {
            leaf,
            trace: Arc::clone(&self.trace),
            untracked_escapee_alive,
            exited: self.exited_immediately,
        })
    }

    fn start_stdin(
        &mut self,
        _child: &mut Self::Child,
        _stdin: &CommandStdin,
    ) -> io::Result<Option<ChildStdinStream>> {
        Ok(None)
    }

    fn start_stdout(&mut self, _child: &mut Self::Child) -> io::Result<Option<ChildOutputStream>> {
        Ok(Some(ChildOutputStream::ready(b"ok".to_vec())))
    }

    fn start_stderr(&mut self, _child: &mut Self::Child) -> io::Result<Option<ChildOutputStream>> {
        Ok(Some(ChildOutputStream::ready(Vec::new())))
    }
}

fn sample_spec() -> Option<CommandSpec> {
    Some(CommandSpec {
        program: ProgramName::from_str("sim-cgroup-cli").ok()?,
        args: CommandArgs::empty(),
        stdin: CommandStdin::empty(),
        working_dir: None,
    })
}

#[test]
fn post_spawn_cgroup_attach_window_honestly_reports_process_group_only_even_with_cgroup_kill() {
    let Ok(root) = CgroupV2Root::try_new("/sys/fs/cgroup/symbiote") else {
        return;
    };
    let Some(spec) = sample_spec() else {
        return;
    };

    // Case 1: Pre-attach setsid() escape happens between spawn and post-spawn attach_pid.
    let fs_escaped = SimCgroupV2Fs::new();
    let trace_escaped = Arc::new(Mutex::new(Vec::new()));
    let mut runner_escaped = StdProcessRunner::with_clock_control_and_timeout(
        Arc::new(SimClock::new()),
        OrderedCgroupControlPort {
            root: root.clone(),
            fs: fs_escaped.clone(),
            timing: CgroupAttachmentTiming::PostSpawn,
            trace: Arc::clone(&trace_escaped),
            seq: 0,
            pre_attach_escape: true,
            exited_immediately: false,
        },
        CliTimeoutSecs::const_new::<5>(),
    );
    assert_eq!(runner_escaped.containment_tier(), ContainmentTier::ProcessGroupOnly);

    let spawned = runner_escaped.spawn(&spec);
    assert!(spawned.is_ok());
    if let Ok(mut handle) = spawned {
        assert_eq!(fs_escaped.total_live_pids(), 2);
        assert_eq!(handle.kill(), Ok(()));
        let status = handle.poll_stop_status();
        let witness = status.termination();
        assert_eq!(
            witness.map(ConfirmedTermination::basis),
            Some(TerminationProofBasis::LeaderAndGroupReaped)
        );
        assert_eq!(
            witness.map(ConfirmedTermination::containment_tier),
            Some(ContainmentTier::ProcessGroupOnly)
        );
        assert_eq!(
            witness.map(ConfirmedTermination::escape_status),
            Some(SessionEscapeStatus::EscapeDetected)
        );
        assert_eq!(
            witness.map(ConfirmedTermination::guarantees_full_tree_containment),
            Some(false)
        );
    }
    assert_eq!(fs_escaped.kill_writes(), 1);
    assert_eq!(fs_escaped.total_live_pids(), 0);
    assert_eq!(fs_escaped.leaf_count(), 0);
    if let Ok(log) = trace_escaped.lock() {
        assert_eq!(
            *log,
            vec![
                LifecycleStep::LeafPrepared,
                LifecycleStep::ChildSpawned,
                LifecycleStep::PreAttachSetsidForked { escapee_pid: 7_001 },
                LifecycleStep::PostSpawnAttached { leader_pid: 7_000 },
                LifecycleStep::PostAttachSetsidForked { descendant_pid: 7_002 },
                LifecycleStep::CgroupKillIssued,
                LifecycleStep::LeafCleanedUp,
            ]
        );
    }

    // Case 2: Even when no pre-attach escape was observed, post-spawn attachment still
    // fails closed to ProcessGroupOnly + UnverifiedProcessGroupOnly (never Contained).
    let fs_unobserved = SimCgroupV2Fs::new();
    let trace_unobserved = Arc::new(Mutex::new(Vec::new()));
    let mut runner_unobserved = StdProcessRunner::with_clock_control_and_timeout(
        Arc::new(SimClock::new()),
        OrderedCgroupControlPort {
            root,
            fs: fs_unobserved.clone(),
            timing: CgroupAttachmentTiming::PostSpawn,
            trace: trace_unobserved,
            seq: 1,
            pre_attach_escape: false,
            exited_immediately: false,
        },
        CliTimeoutSecs::const_new::<5>(),
    );
    let spawned_unobserved = runner_unobserved.spawn(&spec);
    assert!(spawned_unobserved.is_ok());
    if let Ok(mut handle) = spawned_unobserved {
        assert_eq!(handle.kill(), Ok(()));
        let witness = handle.poll_stop_status().termination();
        assert_eq!(
            witness.map(ConfirmedTermination::containment_tier),
            Some(ContainmentTier::ProcessGroupOnly)
        );
        assert_eq!(
            witness.map(ConfirmedTermination::escape_status),
            Some(SessionEscapeStatus::UnverifiedProcessGroupOnly)
        );
    }
    assert_eq!(fs_unobserved.leaf_count(), 0);
}

#[test]
fn pre_exec_atomic_cgroup_placement_closes_window_and_proves_full_containment() {
    let Ok(root) = CgroupV2Root::try_new("/sys/fs/cgroup/symbiote") else {
        return;
    };
    let Some(spec) = sample_spec() else {
        return;
    };

    let fs = SimCgroupV2Fs::new();
    let trace = Arc::new(Mutex::new(Vec::new()));
    let mut runner = StdProcessRunner::with_clock_control_and_timeout(
        Arc::new(SimClock::new()),
        OrderedCgroupControlPort {
            root,
            fs: fs.clone(),
            timing: CgroupAttachmentTiming::PreExecAtomic,
            trace: Arc::clone(&trace),
            seq: 10,
            pre_attach_escape: false,
            exited_immediately: false,
        },
        CliTimeoutSecs::const_new::<5>(),
    );
    assert_eq!(runner.containment_tier(), ContainmentTier::FullContainment);

    let spawned = runner.spawn(&spec);
    assert!(spawned.is_ok());
    if let Ok(mut handle) = spawned {
        assert_eq!(fs.total_live_pids(), 2);
        assert_eq!(handle.kill(), Ok(()));
        let witness = handle.poll_stop_status().termination();
        assert_eq!(
            witness.map(ConfirmedTermination::basis),
            Some(TerminationProofBasis::CgroupV2Empty)
        );
        assert_eq!(
            witness.map(ConfirmedTermination::containment_tier),
            Some(ContainmentTier::FullContainment)
        );
        assert_eq!(
            witness.map(ConfirmedTermination::escape_status),
            Some(SessionEscapeStatus::Contained)
        );
        assert_eq!(witness.map(ConfirmedTermination::guarantees_full_tree_containment), Some(true));
    }
    assert_eq!(fs.kill_writes(), 1);
    assert_eq!(fs.total_live_pids(), 0);
    assert_eq!(fs.leaf_count(), 0);
    if let Ok(log) = trace.lock() {
        assert_eq!(
            *log,
            vec![
                LifecycleStep::LeafPrepared,
                LifecycleStep::PreExecAtomicPlaced { leader_pid: 7_000 },
                LifecycleStep::ChildSpawned,
                LifecycleStep::PostAttachSetsidForked { descendant_pid: 7_002 },
                LifecycleStep::CgroupKillIssued,
                LifecycleStep::LeafCleanedUp,
            ]
        );
    }
}
