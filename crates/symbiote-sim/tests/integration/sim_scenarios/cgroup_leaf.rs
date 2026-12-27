//! Leaf cgroups whose members take time to die, and whose filesystem fails now and then.
//!
//! The kernel removes a killed process from `cgroup.procs` some time after the write to
//! `cgroup.kill`, and refuses to remove a leaf until then. The filesystem here does the same on a
//! virtual clock. The number of its faults is limited, so that each stop can be confirmed in the
//! end.
//!
//! Oracles, from ACLI-21 and ACLI-22:
//! - `probe_empty` says what `cgroup.procs` holds, or fails;
//! - a leaf counts as cleaned up only if its directory is gone, whoever removed it, and a refused
//!   cleanup changes nothing; a leaf that is just dropped leaves no member unkilled and, if they
//!   die at once, no directory;
//! - an output, a kill that succeeds or a confirmed stop comes only after the last member died and the leaf was removed;
//! - full containment is claimed for a child that started inside its leaf, and for no other;
//! - the stop of each run is confirmed after a bounded time, and a run without faults that ends by
//!   itself gives its output.

use core::num::NonZeroU32;
use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use symbiote_adapter_cli::{
    CgroupControlFile, CgroupLeafName, CgroupLeafState, CgroupProcsState, CgroupV2Error,
    CgroupV2Fs, CgroupV2Leaf, CgroupV2Root, ChildEnvPolicy, ChildOutputStream, ChildStdinStream,
    CliTimeoutSecs, CommandArgs, CommandSpec, CommandStdin, ConfirmedTermination, ContainmentTier,
    GroupKillOutcome, GroupProbeStatus, LeaderPollStatus, ManagedChildPort, ProcessControlPort,
    ProcessExit, ProcessFailure, ProcessRunner as _, ProcessSpawner as _, ProcessStopStatus,
    SessionEscapeStatus, SpawnedProcess, StdProcessRunner,
};
use symbiote_runtime::{ClockPort as _, MonotonicInstant};
use symbiote_sim::{OracleError, SimClock, SimError, SimRng};

const LEADER: u32 = 7_000;
const LEAVES_PER_SEED: usize = 6;
const RUNS_PER_SEED: usize = 6;
const MAX_STOP_POLLS: usize = 64;

/// Counters returned by [`run_cgroup_leaf_chaos`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct CgroupLeafReport {
    /// Cleanups refused because a member was still there.
    refused_cleanups: usize,
    /// Leaves dropped while a process could be inside.
    dropped: usize,
    /// Leaves that were removed behind the back of their owner.
    removed_outside: usize,
    /// Runs that gave an output.
    outputs: usize,
    /// Runs that were stopped through a handle.
    stops: usize,
    /// Of `stops`, those that were not confirmed at the first poll.
    late_stops: usize,
    /// Injected filesystem faults.
    faults: usize,
}

const fn fail(field: &'static str) -> SimError {
    SimError::Oracle(OracleError::StateMismatch { field })
}

fn check(holds: bool, field: &'static str) -> Result<(), SimError> {
    if holds { Ok(()) } else { Err(fail(field)) }
}

fn fixture<E>(_: E) -> SimError {
    fail("cgroup_leaf_fixture")
}

/// The members of a leaf, with the time and the kind of their end if that is known.
type Members = BTreeMap<u32, Option<(MonotonicInstant, ProcessExit)>>;

/// The leaves of the kernel, and the processes in them.
#[derive(Debug)]
struct Kernel {
    clock: Arc<SimClock>,
    leaves: BTreeMap<PathBuf, Members>,
    ended: BTreeMap<u32, ProcessExit>,
    /// Time that a killed process needs to leave its cgroup.
    dying_ms: u64,
    /// Older kernels have no `cgroup.kill`.
    has_kill: bool,
    rng: SimRng,
    /// Chance of a fault at each access, in percent, while some are left.
    fault_pct: u8,
    faults_left: usize,
    faults: usize,
}

impl Kernel {
    /// Let the processes end whose time has come.
    fn settle(&mut self) {
        let now = self.clock.now();
        for members in self.leaves.values_mut() {
            members.retain(|pid, end| match end {
                Some((at, exit)) if *at <= now => {
                    let _first = self.ended.entry(*pid).or_insert(*exit);
                    false
                }
                _ => true,
            });
        }
    }

    fn kill(&mut self, dir: &Path, only: Option<u32>, dying_ms: u64) {
        let at = self.clock.now().saturating_add_millis(dying_ms);
        for (pid, end) in self.leaves.get_mut(dir).into_iter().flatten() {
            let sooner = end.is_none_or(|(known, _)| at < known);
            if sooner && only.is_none_or(|one| one == *pid) {
                *end = Some((at, ProcessExit::Signaled));
            }
        }
    }

    fn fault(&mut self) -> io::Result<()> {
        if self.faults_left > 0 && self.rng.chance_percent(self.fault_pct) {
            self.faults_left -= 1;
            self.faults += 1;
            return Err(io::Error::other("injected cgroup fault"));
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
struct Cgroups(Arc<Mutex<Kernel>>);

impl Cgroups {
    fn new(clock: &Arc<SimClock>, rng: &mut SimRng, dying_ms: u64, faults: usize) -> Self {
        Self(Arc::new(Mutex::new(Kernel {
            clock: Arc::clone(clock),
            leaves: BTreeMap::new(),
            ended: BTreeMap::new(),
            dying_ms,
            has_kill: true,
            rng: SimRng::from_u64(rng.next_u64()),
            fault_pct: if rng.chance_percent(50) { 25 } else { 60 },
            faults_left: faults,
            faults: 0,
        })))
    }

    /// The kernel as it is now.
    fn now(&self) -> MutexGuard<'_, Kernel> {
        let mut kernel = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        kernel.settle();
        kernel
    }

    /// Number of members, or nothing without a directory.
    fn members(&self, dir: &Path) -> Option<usize> {
        self.now().leaves.get(dir).map(BTreeMap::len)
    }

    fn join(&self, dir: &Path, pid: u32) {
        if let Some(members) = self.now().leaves.get_mut(dir) {
            let _new = members.entry(pid).or_insert(None);
        }
    }
}

fn absent() -> io::Error {
    io::Error::new(io::ErrorKind::NotFound, "no such leaf")
}

impl CgroupV2Fs for Cgroups {
    fn create_leaf_dir(&self, leaf_dir: &Path) -> io::Result<()> {
        let mut kernel = self.now();
        kernel.fault()?;
        if kernel.leaves.contains_key(leaf_dir) {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        let _old = kernel.leaves.insert(leaf_dir.to_path_buf(), Members::new());
        Ok(())
    }

    fn remove_leaf_dir(&self, leaf_dir: &Path) -> io::Result<()> {
        let mut kernel = self.now();
        kernel.fault()?;
        if !kernel.leaves.get(leaf_dir).ok_or_else(absent)?.is_empty() {
            return Err(io::ErrorKind::ResourceBusy.into());
        }
        let _empty = kernel.leaves.remove(leaf_dir);
        Ok(())
    }

    fn control_file_exists(&self, leaf_dir: &Path, file: CgroupControlFile) -> bool {
        let kernel = self.now();
        let there = file == CgroupControlFile::Procs || kernel.has_kill;
        there && kernel.leaves.contains_key(leaf_dir)
    }

    fn write_control_file(
        &self,
        leaf_dir: &Path,
        file: CgroupControlFile,
        bytes: &[u8],
    ) -> io::Result<()> {
        let mut kernel = self.now();
        kernel.fault()?;
        let members = kernel.leaves.get_mut(leaf_dir).ok_or_else(absent)?;
        let text = String::from_utf8_lossy(bytes);
        match (file, text.trim().parse::<u32>()) {
            (CgroupControlFile::Procs, Ok(pid)) => {
                let _new = members.entry(pid).or_insert(None);
                Ok(())
            }
            (CgroupControlFile::Kill, Ok(1)) => {
                let dying_ms = kernel.dying_ms;
                kernel.kill(leaf_dir, None, dying_ms);
                Ok(())
            }
            (CgroupControlFile::Procs | CgroupControlFile::Kill, _) => {
                Err(io::ErrorKind::InvalidInput.into())
            }
        }
    }

    fn read_control_file(&self, leaf_dir: &Path, file: CgroupControlFile) -> io::Result<String> {
        let mut kernel = self.now();
        kernel.fault()?;
        check_readable(file)?;
        let members = kernel.leaves.get(leaf_dir).ok_or_else(absent)?;
        let pids: Vec<String> = members.keys().map(u32::to_string).collect();
        Ok(pids.join("\n"))
    }
}

fn check_readable(file: CgroupControlFile) -> io::Result<()> {
    match file {
        CgroupControlFile::Procs => Ok(()),
        CgroupControlFile::Kill => Err(io::ErrorKind::PermissionDenied.into()),
    }
}

fn leaf_name(number: u64) -> Result<CgroupLeafName, SimError> {
    Ok(CgroupLeafName::for_spawn(NonZeroU32::new(LEADER).ok_or_else(|| fixture(()))?, number))
}

fn root() -> Result<CgroupV2Root, SimError> {
    CgroupV2Root::try_new("/sys/fs/cgroup/symbiote-dst").map_err(fixture)
}

/// One step of the owner of a leaf, or of somebody else, and what must hold after it.
#[allow(clippy::too_many_lines, reason = "one flat list of the steps of a leaf")]
fn leaf_step(
    leaf: &mut CgroupV2Leaf<Cgroups>,
    fs: &Cgroups,
    clock: &SimClock,
    rng: &mut SimRng,
    report: &mut CgroupLeafReport,
) -> Result<(), SimError> {
    let dir = leaf.leaf_dir().to_path_buf();
    let state = leaf.state();
    let before = fs.members(&dir);
    let faults = fs.now().faults;
    let leader = NonZeroU32::new(LEADER).ok_or_else(|| fixture(()))?;
    match rng.next_usize_below(8) {
        0 | 1 => {
            let inside = rng.chance_percent(50);
            let done =
                if inside { leaf.attach_pre_exec_pid(leader) } else { leaf.attach_pid(leader) };
            check(done.is_err() || state == CgroupLeafState::Prepared, "cgroup_leaf_attached")?;
            if done.is_ok() {
                let full = leaf.containment_tier() == ContainmentTier::FullContainment;
                check(full == inside, "cgroup_leaf_tier")?;
                let joined = fs.now().leaves.get(&dir).is_some_and(|all| all.contains_key(&LEADER));
                check(joined, "cgroup_leaf_attached_nobody")?;
            } else if state == CgroupLeafState::Prepared {
                let gone = fs.members(&dir).is_none();
                let next = leaf.state();
                let valid_next =
                    matches!(next, CgroupLeafState::AttachFailed | CgroupLeafState::CleanedUp);
                check(valid_next, "cgroup_leaf_failed_attach_state")?;
                check(!next.is_cleaned_up() || gone, "cgroup_leaf_failed_attach_left_it")?;
                if fs.now().faults <= faults + 1 {
                    check(gone, "cgroup_leaf_failed_attach_left_it")?;
                }
            } else {
                check(leaf.state() == state, "cgroup_leaf_reattach_changed_state")?;
            }
        }
        2 if state.is_active_containment() => {
            fs.join(&dir, LEADER + 1 + u32::try_from(rng.next_usize_below(9)).unwrap_or(0));
        }
        3 => {
            let killed = leaf.kill_cgroup();
            if killed.is_ok() && !state.is_cleaned_up() {
                let kernel = fs.now();
                let doomed =
                    kernel.leaves.get(&dir).is_none_or(|all| all.values().all(Option::is_some));
                check(doomed, "cgroup_leaf_kill")?;
                check(leaf.state() == CgroupLeafState::KillSent, "cgroup_leaf_kill_state")?;
            }
        }
        4 | 5 => {
            if let Ok(seen) = leaf.probe_empty() {
                let empty = before.is_none_or(|count| count == 0);
                // After its cleanup the leaf does not look any more.
                let right = state.is_cleaned_up() || (seen == CgroupProcsState::Empty) == empty;
                check(right, "cgroup_leaf_probe")?;
            }
        }
        6 => match leaf.cleanup_leaf() {
            Ok(()) if state.is_cleaned_up() => {}
            Ok(()) => {
                check(before.is_none_or(|count| count == 0), "cgroup_leaf_removed_populated")?;
                check(fs.members(&dir).is_none(), "cgroup_leaf_still_there")?;
                check(leaf.state().is_cleaned_up(), "cgroup_leaf_cleanup_state")?;
                report.removed_outside += usize::from(before.is_none());
            }
            Err(_) => {
                let populated = before.is_some_and(|count| count > 0);
                check(populated || fs.now().faults > faults, "cgroup_leaf_cleanup_refused")?;
                check(leaf.state() == state, "cgroup_leaf_refusal_state")?;
                check(fs.members(&dir) == before, "cgroup_leaf_refusal_changed_it")?;
                report.refused_cleanups += usize::from(before.is_some_and(|count| count > 0));
            }
        },
        _ if before == Some(0) && rng.chance_percent(80) => {
            let _gone = fs.now().leaves.remove(&dir);
        }
        _ => {
            let _now = clock.advance(Duration::from_millis(rng.next_u64() % 40));
        }
    }
    Ok(())
}

/// Use one leaf in a random order, then drop it.
fn drive_leaf(
    number: usize,
    rng: &mut SimRng,
    report: &mut CgroupLeafReport,
) -> Result<(), SimError> {
    let clock = Arc::new(SimClock::new());
    let dying_ms = if rng.chance_percent(50) { 0 } else { rng.next_u64() % 60 };
    let faults = if rng.chance_percent(50) { 0 } else { rng.next_usize_below(4) };
    let fs = Cgroups::new(&clock, rng, dying_ms, faults);
    let has_kill = !rng.chance_percent(10);
    fs.now().has_kill = has_kill;
    let name = leaf_name(u64::try_from(number).unwrap_or(0))?;
    let dir = root()?.as_path().join(name.as_str());
    match CgroupV2Leaf::prepare(&root()?, &name, fs.clone()) {
        Err(err) => {
            let faults = fs.now().faults;
            check(faults > 0 || !has_kill, "cgroup_leaf_not_prepared")?;
            check(faults > 0 || fs.members(&dir).is_none(), "cgroup_leaf_failed_prepare_left_it")?;
            if fs.members(&dir).is_some() {
                let reported = matches!(
                    err,
                    CgroupV2Error::KillControlUnsupported { ref detail }
                        if detail.contains("leftover leaf")
                );
                check(reported, "cgroup_leaf_failed_prepare_hid_leftover")?;
            }
        }
        Ok(mut leaf) => {
            check(has_kill, "cgroup_leaf_prepared_without_kill")?;
            for _ in 0..rng.next_usize_below(16) {
                leaf_step(&mut leaf, &fs, &clock, rng, report)?;
            }
            let state = leaf.state();
            let before = fs.now().faults;
            let inside = fs.members(&dir).unwrap_or(0);
            drop(leaf);
            let clean = fs.now().faults == before;
            if clean && state.is_active_containment() {
                let kernel = fs.now();
                let left = kernel.leaves.get(&dir);
                let doomed = left.is_none_or(|all| all.values().all(Option::is_some));
                check(doomed, "cgroup_leaf_drop_left_a_process")?;
                report.dropped += usize::from(inside > 0);
            }
            if state.is_cleaned_up() || (clean && dying_ms == 0) {
                check(fs.members(&dir).is_none(), "cgroup_leaf_drop_left_the_leaf")?;
            }
        }
    }
    report.faults += fs.now().faults;
    Ok(())
}

/// How a child starts and ends.
#[derive(Debug, Clone, Copy)]
struct Script {
    /// It starts inside its leaf, and is not moved there later.
    inside: bool,
    /// It started this many other processes in the leaf.
    others: u32,
    /// It ends by itself after this time.
    ends_after_ms: Option<u64>,
}

#[derive(Debug)]
struct Child {
    leaf: CgroupV2Leaf<Cgroups>,
    fs: Cgroups,
    reaped: Option<ProcessExit>,
}

impl Child {
    fn leader_end(&self) -> Option<ProcessExit> {
        self.fs.now().ended.get(&LEADER).copied()
    }
}

/// The same wiring as the Linux child of the product.
impl ManagedChildPort for Child {
    fn poll_leader_state(&mut self) -> io::Result<LeaderPollStatus> {
        Ok(match (self.reaped, self.leader_end()) {
            (Some(exit), _) => LeaderPollStatus::Reaped(exit),
            (None, Some(_)) => LeaderPollStatus::ExitedUnreaped,
            (None, None) => LeaderPollStatus::Running,
        })
    }

    fn try_wait_exit(&mut self) -> io::Result<Option<ProcessExit>> {
        self.reaped = self.leader_end();
        Ok(self.reaped)
    }

    fn kill_process_group(&mut self) -> io::Result<GroupKillOutcome> {
        self.kill_direct_child()?;
        self.leaf.kill_cgroup().map_err(CgroupV2Error::into_io_error)?;
        Ok(GroupKillOutcome::Signaled)
    }

    fn kill_direct_child(&mut self) -> io::Result<()> {
        self.fs.now().kill(self.leaf.leaf_dir(), Some(LEADER), 0);
        Ok(())
    }

    fn probe_group_stopped(&mut self) -> io::Result<GroupProbeStatus> {
        Ok(match self.leaf.probe_empty().map_err(CgroupV2Error::into_io_error)? {
            CgroupProcsState::Empty => GroupProbeStatus::NoLiveMembers,
            CgroupProcsState::Populated => GroupProbeStatus::LiveMembersRemain,
        })
    }

    fn adopt_orphan_on_drop(&self) -> bool {
        false
    }

    fn containment_tier(&self) -> ContainmentTier {
        self.leaf.containment_tier()
    }

    fn finalize_containment(&mut self) -> io::Result<()> {
        self.leaf.cleanup_leaf().map_err(CgroupV2Error::into_io_error)
    }
}

#[derive(Debug)]
struct Control {
    fs: Cgroups,
    root: CgroupV2Root,
    name: CgroupLeafName,
    script: Script,
    /// Faults that wait until the child has started.
    late_faults: usize,
}

impl ProcessControlPort for Control {
    type Child = Child;

    fn spawn_child(&mut self, _spec: &CommandSpec, _env: &ChildEnvPolicy) -> io::Result<Child> {
        let leader = NonZeroU32::new(LEADER).ok_or(io::ErrorKind::InvalidInput)?;
        let mut leaf = CgroupV2Leaf::prepare(&self.root, &self.name, self.fs.clone())
            .map_err(CgroupV2Error::into_io_error)?;
        if self.script.inside {
            leaf.attach_pre_exec_pid(leader).map_err(CgroupV2Error::into_io_error)?;
        } else {
            leaf.attach_pid(leader).map_err(CgroupV2Error::into_io_error)?;
        }
        for other in 1..=self.script.others {
            self.fs.join(leaf.leaf_dir(), LEADER + other);
        }
        if let Some(after) = self.script.ends_after_ms {
            let mut kernel = self.fs.now();
            let at = kernel.clock.now().saturating_add_millis(after);
            for members in kernel.leaves.values_mut() {
                let _old = members.insert(LEADER, Some((at, ProcessExit::SUCCESS)));
            }
        }
        self.fs.now().faults_left += self.late_faults;
        Ok(Child { leaf, fs: self.fs.clone(), reaped: None })
    }

    fn start_stdin(
        &mut self,
        _child: &mut Child,
        _stdin: &CommandStdin,
    ) -> io::Result<Option<ChildStdinStream>> {
        Ok(None)
    }

    fn start_stdout(&mut self, _child: &mut Child) -> io::Result<Option<ChildOutputStream>> {
        Ok(Some(ChildOutputStream::ready(b"answer".to_vec())))
    }

    fn start_stderr(&mut self, _child: &mut Child) -> io::Result<Option<ChildOutputStream>> {
        Ok(Some(ChildOutputStream::ready(Vec::new())))
    }
}

/// Nothing of the run may be left, and the claim about its containment must be the right one.
fn check_over(fs: &Cgroups, inside: bool, tier: ContainmentTier) -> Result<(), SimError> {
    check(fs.now().leaves.is_empty(), "cgroup_leaf_confirmed_too_early")?;
    let full = tier == ContainmentTier::FullContainment;
    check(full == inside, "cgroup_leaf_claimed_tier")
}

fn check_witness(
    fs: &Cgroups,
    inside: bool,
    witness: ConfirmedTermination,
) -> Result<(), SimError> {
    check_over(fs, inside, witness.containment_tier())?;
    let contained = witness.escape_status() == SessionEscapeStatus::Contained;
    check(contained == inside, "cgroup_leaf_claimed_escape")
}

/// Stop a run through its handle until the stop is confirmed.
fn stop(
    handle: &mut dyn SpawnedProcess,
    fs: &Cgroups,
    clock: &SimClock,
    inside: bool,
    rng: &mut SimRng,
    report: &mut CgroupLeafReport,
) -> Result<(), SimError> {
    // A caller may try a failed kill again before or after it asks for the status.
    let mut killed = (0..=rng.next_usize_below(3)).any(|_| handle.kill().is_ok());
    for poll in 0..MAX_STOP_POLLS {
        match handle.poll_stop_status() {
            ProcessStopStatus::ConfirmedStopped(witness)
            | ProcessStopStatus::ConfirmedWithOutput { termination: witness, .. } => {
                check_witness(fs, inside, witness)?;
                report.stops += 1;
                report.late_stops += usize::from(poll > 0);
                return Ok(());
            }
            ProcessStopStatus::StillRunning | ProcessStopStatus::Inconclusive => {
                // A kill that succeeds says that nothing of the run is left.
                check(!killed, "cgroup_leaf_killed_too_early")?;
            }
        }
        let _now = clock.advance(Duration::from_millis(50));
        killed = killed || handle.kill().is_ok();
    }
    Err(fail("cgroup_leaf_stop_never_confirmed"))
}

/// Run one child in a leaf, to its end or until it is stopped.
fn drive_run(
    number: usize,
    rng: &mut SimRng,
    report: &mut CgroupLeafReport,
) -> Result<(), SimError> {
    let clock = Arc::new(SimClock::new());
    let dying_ms = [0, 20, 400, 1_500][rng.next_usize_below(4)];
    let faults = if rng.chance_percent(40) { 0 } else { rng.next_usize_below(6) };
    let late = rng.chance_percent(70);
    let fs = Cgroups::new(&clock, rng, dying_ms, if late { 0 } else { faults });
    let script = Script {
        inside: rng.chance_percent(60),
        others: u32::try_from(rng.next_usize_below(3)).unwrap_or(0),
        ends_after_ms: rng.chance_percent(60).then(|| rng.next_u64() % 500),
    };
    let control = Control {
        fs: fs.clone(),
        root: root()?,
        name: leaf_name(u64::try_from(number).unwrap_or(0))?,
        script,
        late_faults: if late { faults } else { 0 },
    };
    let mut runner = StdProcessRunner::with_clock_control_and_timeout(
        Arc::clone(&clock),
        control,
        CliTimeoutSecs::const_new::<1>(),
    );
    let spec = CommandSpec {
        program: "sim-cgroup-cli".parse().map_err(fixture)?,
        args: CommandArgs::empty(),
        stdin: CommandStdin::empty(),
        working_dir: None,
    };
    let inside = script.inside;
    if rng.chance_percent(40) {
        match runner.spawn(&spec) {
            Ok(mut handle) => {
                let _now = clock.advance(Duration::from_millis(rng.next_u64() % 600));
                stop(&mut handle, &fs, &clock, inside, rng, report)?;
            }
            Err(_) => check(fs.now().faults > 0, "cgroup_leaf_not_spawned")?,
        }
    } else {
        match runner.run_with_stop_handle(&spec, None, None, None) {
            Ok(output) => {
                let output = output.ok_or_else(|| fail("cgroup_leaf_no_output"))?;
                check_over(&fs, inside, output.containment_tier())?;
                let by_itself = fs.now().ended.get(&LEADER) == Some(&ProcessExit::SUCCESS);
                let ended =
                    by_itself && output.exit == ProcessExit::SUCCESS && output.stdout == "answer";
                check(ended, "cgroup_leaf_output")?;
                report.outputs += 1;
            }
            Err(failure) => {
                let slow_others = dying_ms > 0 && script.others > 0;
                let expected = script.ends_after_ms.is_none() || slow_others || fs.now().faults > 0;
                check(expected, "cgroup_leaf_run_failed")?;
                match failure {
                    ProcessFailure::Terminal(_) => {
                        let left = fs.now().leaves.values().any(|all| !all.is_empty());
                        check(!left, "cgroup_leaf_failed_with_a_live_process")?;
                    }
                    ProcessFailure::Unconfirmed { stop_handle, .. } => {
                        let mut handle =
                            stop_handle.ok_or_else(|| fail("cgroup_leaf_lost_handle"))?;
                        stop(&mut handle, &fs, &clock, inside, rng, report)?;
                    }
                }
            }
        }
    }
    report.faults += fs.now().faults;
    Ok(())
}

/// Use leaves directly and below the process runner, with slow deaths and a few faults.
pub(crate) fn run_cgroup_leaf_chaos(seed: u64) -> Result<CgroupLeafReport, SimError> {
    let mut rng = SimRng::from_u64(seed ^ 0xc604_01ea_f000_0001);
    let mut report = CgroupLeafReport::default();
    for number in 0..LEAVES_PER_SEED {
        drive_leaf(number, &mut rng, &mut report)?;
    }
    for number in 0..RUNS_PER_SEED {
        drive_run(number, &mut rng, &mut report)?;
    }
    Ok(report)
}

/// Bound to `spec/features/sim.feature` (`@SIM-41`).
#[test]
fn a_stop_is_confirmed_only_after_the_leaf_is_empty_and_gone() -> Result<(), SimError> {
    let mut sums = [0; 7];
    for seed in 1..=60 {
        let report = run_cgroup_leaf_chaos(seed)?;
        check(report == run_cgroup_leaf_chaos(seed)?, "cgroup_leaf_not_repeatable")?;
        let counts = [
            report.refused_cleanups,
            report.dropped,
            report.removed_outside,
            report.outputs,
            report.stops,
            report.late_stops,
            report.faults,
        ];
        for (sum, count) in sums.iter_mut().zip(counts) {
            *sum += count;
        }
    }
    check(sums.iter().all(|count| *count >= 10), "cgroup_leaf_case_not_reached")
}
