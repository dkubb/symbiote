use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use crate::runner::{
    ActiveChild, ChildOutputSender, ChildReapState, ManagedLifecycle, ManagedProcess,
    POST_EXIT_STREAM_DRAIN_GRACE_MS, StdSpawnedProcess, StreamSlots, without_unwinding,
};

use super::*;

const NEVER: usize = 0;
const ALWAYS: usize = usize::MAX;

/// Panics at the nth call from now on, at each call, or never.
#[derive(Debug, Clone, Default)]
struct Fuse(Arc<AtomicUsize>);

impl Fuse {
    fn set(&self, nth: usize) {
        self.0.store(nth, Ordering::Release);
    }

    fn is_spent(&self) -> bool {
        self.0.load(Ordering::Acquire) == NEVER
    }

    fn call(&self) {
        let left = self.0.load(Ordering::Acquire);
        if left != NEVER && left != ALWAYS {
            self.set(left - 1);
        }
        if left == 1 || left == ALWAYS {
            resume_unwind(Box::new("planted panic of a port"));
        }
    }
}

#[derive(Debug, Clone)]
struct FusedClock(Fuse);

impl ClockPort for FusedClock {
    fn now(&self) -> MonotonicInstant {
        self.0.call();
        MonotonicInstant::ZERO
    }

    fn sleep(&self, _duration: Duration) {
        self.0.call();
    }
}

#[derive(Debug, Clone)]
struct FusedChild {
    fuse: Fuse,
    kills: Arc<AtomicUsize>,
    leader: LeaderPollStatus,
    group: GroupProbeStatus,
    exit: Option<ProcessExit>,
    /// How often the process was asked for an exit that it had already given.
    asked_after_reap: Arc<AtomicUsize>,
    reaped: bool,
    /// What the process group says after its leader was reaped.
    absent: bool,
    /// From now on nothing of the process is left.
    stops: Arc<AtomicBool>,
    finalized: Arc<AtomicBool>,
    /// Writes to its output at a kill, and counts how often someone still listened.
    output: Option<ChildOutputSender>,
    heard: Arc<AtomicUsize>,
}

impl FusedChild {
    fn new(fuse: &Fuse, leader: LeaderPollStatus, group: GroupProbeStatus) -> Self {
        Self {
            fuse: fuse.clone(),
            kills: Arc::default(),
            leader,
            group,
            exit: Some(ProcessExit::SUCCESS),
            asked_after_reap: Arc::default(),
            absent: true,
            reaped: false,
            stops: Arc::default(),
            finalized: Arc::default(),
            output: None,
            heard: Arc::default(),
        }
    }

    fn check_not_reaped(&self) {
        if self.reaped {
            let _ = self.asked_after_reap.fetch_add(1, Ordering::AcqRel);
        }
    }
}

impl ManagedChildPort for FusedChild {
    fn containment_tier(&self) -> ContainmentTier {
        self.fuse.call();
        ContainmentTier::ProcessGroupOnly
    }

    fn session_escape_status(&self) -> SessionEscapeStatus {
        self.fuse.call();
        SessionEscapeStatus::UnverifiedProcessGroupOnly
    }

    fn poll_leader_state(&mut self) -> std::io::Result<LeaderPollStatus> {
        self.fuse.call();
        self.check_not_reaped();
        self.reaped = matches!(self.leader, LeaderPollStatus::Reaped(_));
        Ok(self.leader)
    }

    fn try_wait_exit(&mut self) -> std::io::Result<Option<ProcessExit>> {
        self.fuse.call();
        self.check_not_reaped();
        let exit = self
            .exit
            .or_else(|| self.stops.load(Ordering::Acquire).then_some(ProcessExit::SUCCESS));
        self.reaped = exit.is_some();
        Ok(exit)
    }

    fn kill_process_group(&mut self) -> std::io::Result<GroupKillOutcome> {
        self.fuse.call();
        let _ = self.kills.fetch_add(1, Ordering::AcqRel);
        if self.output.as_ref().is_some_and(|output| output.send_bytes(vec![b'a'])) {
            let _ = self.heard.fetch_add(1, Ordering::AcqRel);
        }
        Ok(GroupKillOutcome::Signaled)
    }

    fn kill_direct_child(&mut self) -> std::io::Result<()> {
        self.fuse.call();
        Ok(())
    }

    fn probe_group_stopped(&mut self) -> std::io::Result<GroupProbeStatus> {
        self.fuse.call();
        if self.stops.load(Ordering::Acquire) {
            return Ok(GroupProbeStatus::NoLiveMembers);
        }
        Ok(self.group)
    }

    fn probe_reaped_group_absent(&mut self) -> std::io::Result<bool> {
        self.fuse.call();
        Ok(self.absent || self.stops.load(Ordering::Acquire))
    }

    fn adopt_orphan_on_drop(&self) -> bool {
        self.fuse.call();
        true
    }

    fn finalize_containment(&mut self) -> std::io::Result<()> {
        self.fuse.call();
        self.finalized.store(true, Ordering::Release);
        Ok(())
    }
}

type FusedProcess = ManagedProcess<FusedChild, FusedClock>;
type Step = fn(&mut FusedProcess);

fn managed(child: FusedChild, deadline_ms: u64) -> FusedProcess {
    ManagedProcess {
        clock: FusedClock(child.fuse.clone()),
        lifecycle: ManagedLifecycle::Active(ActiveChild::running(child)),
        streams: StreamSlots::empty(),
        deadline: MonotonicInstant::from_millis(deadline_ms),
        timeout: CliTimeoutSecs::DEFAULT,
        post_exit_grace_ms: POST_EXIT_STREAM_DRAIN_GRACE_MS,
        leader_probe_interval_ms: 0,
        last_leader_probe: None,
    }
}

/// Run `step`, and let each call that it makes panic in turn.
fn keeps_the_child_at_each_panic(child: &FusedChild, deadline_ms: u64, step: Step) -> usize {
    for nth in 1.. {
        let mut process = managed(child.clone(), deadline_ms);
        child.finalized.store(false, Ordering::Release);
        child.fuse.set(nth);
        let ended = catch_unwind(AssertUnwindSafe(|| step(&mut process)));
        if !child.fuse.is_spent() {
            child.fuse.set(NEVER);
            assert!(ended.is_ok());
            return nth;
        }
        assert!(ended.is_err());
        let is_kept = match &process.lifecycle {
            ManagedLifecycle::Active(_) => true,
            // The panic came after the end was confirmed, so the child must have ended.
            ManagedLifecycle::Draining { .. } | ManagedLifecycle::Confirmed { .. } => {
                child.finalized.load(Ordering::Acquire)
            }
            ManagedLifecycle::OrphanAdopted => false,
        };
        assert!(is_kept, "call {nth} of {child:?} lost the child");
        // Nothing panics any more, so the same struct can still end the child.
        child.stops.store(true, Ordering::Release);
        assert_eq!(process.kill(), Ok(()));
        assert!(process.poll_stop_status().is_confirmed());
        child.stops.store(false, Ordering::Release);
        assert_eq!(
            child.asked_after_reap.load(Ordering::Acquire),
            0,
            "call {nth} of {child:?} forgot that the leader was reaped"
        );
    }
    0
}

#[test]
fn child_stays_in_the_struct_at_each_call_that_panics() {
    let steps: [(u64, Step); 5] = [
        (60_000, |process| drop(process.try_wait())),
        (0, |process| drop(process.try_wait())),
        (60_000, |process| drop(process.kill())),
        (60_000, |process| drop(process.poll_stop_status())),
        (60_000, |process| drop(process.poll_stop_status_after_kill_exhaustion())),
    ];
    let leaders = [
        LeaderPollStatus::Running,
        LeaderPollStatus::ExitedUnreaped,
        LeaderPollStatus::Reaped(ProcessExit::SUCCESS),
    ];
    let groups = [
        GroupProbeStatus::NoLiveMembers,
        GroupProbeStatus::LiveMembersRemain,
        GroupProbeStatus::RestrictedVisibility,
    ];
    for (deadline_ms, step) in steps {
        let mut calls = 0;
        for leader in leaders {
            for group in groups {
                for exit in [None, Some(ProcessExit::SUCCESS)] {
                    let child =
                        FusedChild { exit, ..FusedChild::new(&Fuse::default(), leader, group) };
                    calls += keeps_the_child_at_each_panic(&child, deadline_ms, step);
                }
            }
        }
        assert!(calls > leaders.len() * groups.len() * 2, "no call was made to panic");
    }
}

#[test]
fn leader_that_was_reaped_before_a_panic_is_not_asked_again() {
    let fuse = Fuse::default();
    let leader = LeaderPollStatus::Reaped(ProcessExit::SUCCESS);
    let mut process =
        managed(FusedChild::new(&fuse, leader, GroupProbeStatus::NoLiveMembers), 60_000);
    // The clock is read twice, then the leader is polled, and the next read panics.
    fuse.set(4);
    assert!(catch_unwind(AssertUnwindSafe(|| process.try_wait())).is_err());
    if let ManagedLifecycle::Active(active) = &mut process.lifecycle {
        active.child.leader = LeaderPollStatus::Running;
    }
    assert!(matches!(process.try_wait(), Ok(Some(_))));
}

/// Panics again when it is dropped.
struct PanicsOnDrop(Arc<AtomicUsize>);

impl Drop for PanicsOnDrop {
    fn drop(&mut self) {
        let _ = self.0.fetch_add(1, Ordering::AcqRel);
        resume_unwind(Box::new("planted panic of a payload"));
    }
}

#[test]
fn panic_in_the_drop_of_a_caught_payload_is_caught_too() {
    let drops = Arc::new(AtomicUsize::new(0));
    let payload = PanicsOnDrop(Arc::clone(&drops));
    assert_eq!(without_unwinding(move || resume_unwind(Box::new(payload))), None::<()>);
    assert_eq!(drops.load(Ordering::Acquire), 1);
    assert_eq!(without_unwinding(|| 1), Some(1));
}

/// An exited leader whose group is probed for longer than the time of the output.
struct SlowProbe {
    clock: Arc<ManualClock>,
    leader: LeaderPollStatus,
    /// Called during the probe, before the clock moves on.
    during_probe: Box<dyn FnMut() + Send>,
}

impl ManagedChildPort for SlowProbe {
    fn poll_leader_state(&mut self) -> std::io::Result<LeaderPollStatus> {
        Ok(self.leader)
    }
    fn try_wait_exit(&mut self) -> std::io::Result<Option<ProcessExit>> {
        Ok(Some(ProcessExit::SUCCESS))
    }
    fn kill_process_group(&mut self) -> std::io::Result<GroupKillOutcome> {
        Ok(GroupKillOutcome::Signaled)
    }
    fn kill_direct_child(&mut self) -> std::io::Result<()> {
        Ok(())
    }
    fn probe_group_stopped(&mut self) -> std::io::Result<GroupProbeStatus> {
        (self.during_probe)();
        let _ = self.clock.advance_millis(POST_EXIT_STREAM_DRAIN_GRACE_MS + 50);
        Ok(GroupProbeStatus::NoLiveMembers)
    }
    fn probe_reaped_group_absent(&mut self) -> std::io::Result<bool> {
        Ok(true)
    }
    fn finalize_containment(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// The whole process stops after the exit was seen, before the reader read anything. The
/// answer is in a real pipe, which a descendant may still hold open. When the reader gets time
/// after the time for the output is over, it may still read all of it.
#[cfg(unix)]
#[test]
fn whole_answer_in_the_pipe_counts_when_its_reader_comes_after_a_pause() {
    use std::io::Write as _;

    use crate::runner::output_reader::{LeaderExit, read_watched_stream_chunks};
    use crate::runner::streams::OutputStreamSlot;

    const WHOLE: &[u8] = b"Delete nothing but the old logs";

    struct Exited;
    impl ManagedChildPort for Exited {
        fn poll_leader_state(&mut self) -> std::io::Result<LeaderPollStatus> {
            Ok(LeaderPollStatus::ExitedUnreaped)
        }
        fn try_wait_exit(&mut self) -> std::io::Result<Option<ProcessExit>> {
            Ok(Some(ProcessExit::SUCCESS))
        }
        fn kill_process_group(&mut self) -> std::io::Result<GroupKillOutcome> {
            Ok(GroupKillOutcome::Signaled)
        }
        fn kill_direct_child(&mut self) -> std::io::Result<()> {
            Ok(())
        }
        fn probe_group_stopped(&mut self) -> std::io::Result<GroupProbeStatus> {
            Ok(GroupProbeStatus::NoLiveMembers)
        }
    }

    for descendant_holds_the_pipe in [true, false] {
        let (pipe, mut writer) = std::io::pipe().expect("a pipe");
        writer.write_all(WHOLE).expect("room in the pipe");
        let held = descendant_holds_the_pipe.then_some(writer);
        let exit = LeaderExit::default();
        let watch = exit.watch();
        let (tx, rx) = std::sync::mpsc::channel();
        let clock = Arc::new(ManualClock::new());
        let mut process = ManagedProcess {
            lifecycle: ManagedLifecycle::Active(ActiveChild::running(Exited)),
            streams: StreamSlots {
                stdin: None,
                stdout: Some(OutputStreamSlot::watched(rx, exit)),
                stderr: None,
            },
            clock: Arc::clone(&clock),
            deadline: MonotonicInstant::from_millis(60_000),
            timeout: CliTimeoutSecs::DEFAULT,
            post_exit_grace_ms: POST_EXIT_STREAM_DRAIN_GRACE_MS,
            leader_probe_interval_ms: 0,
            last_leader_probe: None,
        };
        assert_eq!(process.try_wait(), Ok(None));
        let _ = clock.advance_millis(POST_EXIT_STREAM_DRAIN_GRACE_MS + 50);
        // The runner gets time first, and looks twice before the reader has read anything.
        assert_eq!(process.try_wait(), Ok(None));
        assert_eq!(process.try_wait(), Ok(None));
        let reader = thread::spawn(move || {
            read_watched_stream_chunks(pipe, 1_024, &tx, &watch);
        });
        let since = Instant::now();
        let end = loop {
            assert!(since.elapsed() < Duration::from_secs(30), "the reader did not come");
            if let Some(end) = process.try_wait().transpose() {
                break end;
            }
            thread::sleep(Duration::from_millis(1));
        };
        assert_eq!(end.map(|output| output.stdout), Ok(String::from_utf8_lossy(WHOLE).into()));
        drop(held);
        reader.join().expect("the reader ends");
    }
}

/// The readers are told of the exit before the group is probed, so a slow probe can't use up
/// the time of the output.
#[test]
fn readers_are_told_before_a_slow_probe_of_the_group() {
    use crate::runner::output_reader::{LeaderExit, ReadyPipe, read_watched_stream_chunks};
    use crate::runner::streams::{OutputStreamSlot, StreamChunk};

    /// Nothing is there, and the stream stays open.
    struct Empty;

    impl std::io::Read for Empty {
        fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
            Err(std::io::Error::other("read without output"))
        }
    }

    impl ReadyPipe for Empty {
        fn is_ready(&self, wait_ms: u8) -> std::io::Result<bool> {
            thread::sleep(Duration::from_millis(wait_ms.into()));
            Ok(false)
        }
    }

    let leaders =
        [LeaderPollStatus::ExitedUnreaped, LeaderPollStatus::Reaped(ProcessExit::SUCCESS)];
    for leader in leaders {
        let exit = LeaderExit::default();
        let watch = exit.watch();
        let (read, from_reader) = std::sync::mpsc::channel();
        let reader = thread::spawn(move || read_watched_stream_chunks(Empty, 1_024, &read, &watch));
        let (tx, rx) = std::sync::mpsc::channel();
        assert!(tx.send(StreamChunk::Data(b"answer".to_vec())).is_ok());
        let clock = Arc::new(ManualClock::new());
        // Only a reader that was told by now can send its mark in time. `tx` stays here, as
        // the reader thread would keep it.
        let forward = tx.clone();
        let during_probe = Box::new(move || {
            if let Ok(mark) = from_reader.recv_timeout(Duration::from_secs(10)) {
                drop(forward.send(mark));
            }
        });
        let child = SlowProbe { clock: Arc::clone(&clock), leader, during_probe };
        let mut process = ManagedProcess {
            lifecycle: ManagedLifecycle::Active(ActiveChild::running(child)),
            streams: StreamSlots {
                stdin: None,
                stdout: Some(OutputStreamSlot::watched(rx, exit)),
                stderr: None,
            },
            clock,
            deadline: MonotonicInstant::from_millis(60_000),
            timeout: CliTimeoutSecs::DEFAULT,
            post_exit_grace_ms: POST_EXIT_STREAM_DRAIN_GRACE_MS,
            leader_probe_interval_ms: 0,
            last_leader_probe: None,
        };
        let output = process.poll_stop_status().into_output();
        assert_eq!(output.map(|output| output.stdout), Some("answer".to_owned()), "{leader:?}");
        drop((process, tx));
        // The stream is gone, so the reader ends.
        let started = Instant::now();
        while !reader.is_finished() {
            assert!(started.elapsed() < Duration::from_secs(10), "the reader still runs");
            thread::sleep(Duration::from_millis(1));
        }
        assert!(reader.join().is_ok());
    }
}

/// The kill is the first to see the exit, and something outside the group still holds the
/// pipe. The reader owns the pipe, as only the runner can give it one.
#[cfg(unix)]
#[test]
fn whole_output_counts_when_a_kill_comes_before_the_first_poll() {
    use std::io::Write as _;

    use crate::{
        ChildEnvPolicy, ChildOutputStream, ChildStdinStream, CommandSpec, CommandStdin,
        ProcessControlPort, ProcessSpawner as _, SpawnedProcess as _, StdProcessRunner,
    };

    const WHOLE: &str = "Delete nothing but the old logs";

    /// A leader that has written everything and exited with 0.
    struct Exited;

    impl ManagedChildPort for Exited {
        fn poll_leader_state(&mut self) -> std::io::Result<LeaderPollStatus> {
            Ok(LeaderPollStatus::ExitedUnreaped)
        }
        fn try_wait_exit(&mut self) -> std::io::Result<Option<ProcessExit>> {
            Ok(Some(ProcessExit::SUCCESS))
        }
        fn kill_process_group(&mut self) -> std::io::Result<GroupKillOutcome> {
            Ok(GroupKillOutcome::Signaled)
        }
        fn kill_direct_child(&mut self) -> std::io::Result<()> {
            Ok(())
        }
        fn probe_group_stopped(&mut self) -> std::io::Result<GroupProbeStatus> {
            Ok(GroupProbeStatus::NoLiveMembers)
        }
    }

    /// Gives its stream to the one child that it starts.
    struct Stdout(Option<ChildOutputStream>);

    impl ProcessControlPort for Stdout {
        type Child = Exited;

        fn spawn_child(&mut self, _: &CommandSpec, _: &ChildEnvPolicy) -> std::io::Result<Exited> {
            Ok(Exited)
        }
        fn start_stdin(
            &mut self,
            _: &mut Exited,
            _: &CommandStdin,
        ) -> std::io::Result<Option<ChildStdinStream>> {
            Ok(None)
        }
        fn start_stdout(&mut self, _: &mut Exited) -> std::io::Result<Option<ChildOutputStream>> {
            Ok(self.0.take())
        }
        fn start_stderr(&mut self, _: &mut Exited) -> std::io::Result<Option<ChildOutputStream>> {
            Ok(None)
        }
    }

    let checked = (|| -> Option<()> {
        let (pipe, mut writer) = std::io::pipe().ok()?;
        writer.write_all(WHOLE.as_bytes()).ok()?;
        let control = Stdout(Some(ChildOutputStream::from_pipe(pipe).ok()?));
        let mut runner =
            StdProcessRunner::with_clock_and_control(symbiote_runtime::SystemClock::new(), control);
        let spec = CommandSpec {
            program: "cli".parse().ok()?,
            args: crate::CommandArgs::try_new(Vec::new()).ok()?,
            stdin: CommandStdin::empty(),
            working_dir: None,
        };
        let mut handle = runner.spawn(&spec).ok()?;
        let started = Instant::now();
        while handle.kill().is_err() {
            assert!(started.elapsed() < Duration::from_secs(10), "the kill is never confirmed");
            thread::sleep(Duration::from_millis(1));
        }
        let output = handle.poll_stop_status().into_output();
        assert_eq!(output.map(|output| output.stdout), Some(WHOLE.to_owned()));
        drop(writer);
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

/// The time to wait for the output of an exited leader does not start again later.
#[test]
fn output_grace_counts_from_the_first_stop_check_that_saw_the_exit() {
    type Process = ManagedProcess<FusedChild, ManualClock>;
    type Row = (LeaderPollStatus, GroupProbeStatus, ChildReapState, fn(&mut Process));
    let asks = |process: &mut Process| {
        assert_eq!(process.poll_stop_status(), ProcessStopStatus::StillRunning);
    };
    let kills = |process: &mut Process| assert!(process.kill().is_err());
    let reaped = LeaderPollStatus::Reaped(ProcessExit::SUCCESS);
    let unreaped = LeaderPollStatus::ExitedUnreaped;
    let restricted = GroupProbeStatus::RestrictedVisibility;
    let rows: [Row; 3] = [
        (reaped, restricted, ChildReapState::GroupKillSentUnreaped, asks),
        (reaped, restricted, ChildReapState::GroupKillSentUnreaped, kills),
        (unreaped, GroupProbeStatus::LiveMembersRemain, ChildReapState::Unreaped, asks),
    ];
    for (leader, group, reap_state, end) in rows {
        let mut child = FusedChild::new(&Fuse::default(), leader, group);
        child.absent = false;
        let stops = Arc::clone(&child.stops);
        let (sender, stdout) = ChildOutputStream::paired();
        assert!(sender.leader_output_was_read());
        let mut process = ManagedProcess {
            lifecycle: ManagedLifecycle::Active(ActiveChild {
                reap_state,
                ..ActiveChild::running(child)
            }),
            streams: StreamSlots { stdin: None, stdout: Some(stdout.into_slot()), stderr: None },
            clock: ManualClock::new(),
            deadline: MonotonicInstant::from_millis(60_000),
            timeout: CliTimeoutSecs::DEFAULT,
            post_exit_grace_ms: POST_EXIT_STREAM_DRAIN_GRACE_MS,
            leader_probe_interval_ms: 0,
            last_leader_probe: None,
        };
        end(&mut process);
        stops.store(true, Ordering::Release);
        // The exit was seen at 0. The pauses of the kill after that count too.
        let waited = process.clock.now().as_millis();
        assert!(waited < POST_EXIT_STREAM_DRAIN_GRACE_MS);
        let _ = process.clock.advance_millis(POST_EXIT_STREAM_DRAIN_GRACE_MS - 1 - waited);
        assert_eq!(process.try_wait(), Ok(None));
        // When the grace is over, the run ends although a stream is still open.
        let _ = process.clock.advance_millis(1);
        assert!(matches!(process.try_wait(), Ok(Some(_))));
    }
}

#[test]
fn streams_are_not_started_for_a_child_that_has_stopped() {
    let fuse = Fuse::default();
    let child = FusedChild::new(&fuse, LeaderPollStatus::Running, GroupProbeStatus::NoLiveMembers);
    let mut process = managed(child, 60_000);
    for runs in [true, false] {
        let started = process.start_streams(|_, _| Err(std::io::Error::other("started")));
        assert_eq!(started.is_err(), runs);
        assert_eq!(process.lifecycle.as_active().is_some(), runs);
        // A second kill finds nothing to do.
        assert_eq!(process.abort(), Ok(()));
    }
}

/// Drop a child that can't be stopped yet, while a panic unwinds and its ports panic again.
fn is_killed_and_adopted_when_dropped(nth: usize) {
    let fuse = Fuse::default();
    let child =
        FusedChild::new(&fuse, LeaderPollStatus::Running, GroupProbeStatus::LiveMembersRemain);
    let process = StdSpawnedProcess { inner: managed(child.clone(), 60_000) };
    let armed = fuse.clone();
    let unwound = catch_unwind(AssertUnwindSafe(move || {
        let _process = process;
        armed.set(nth);
        resume_unwind(Box::new("planted panic of the caller"));
    }));
    assert!(unwound.is_err());
    assert!(nth == ALWAYS || fuse.is_spent(), "`Drop` made fewer than {nth} calls");

    // Now the orphan reaper can end it, which shows that the child was not lost.
    fuse.set(NEVER);
    child.stops.store(true, Ordering::Release);
    let started = Instant::now();
    while !child.finalized.load(Ordering::Acquire) {
        assert!(started.elapsed() < Duration::from_secs(10), "call {nth} lost the child");
        thread::sleep(Duration::from_millis(1));
    }
    assert!(child.kills.load(Ordering::Acquire) >= 1);
}

/// A second panic that leaves `Drop` would abort the program, and this test with it.
#[test]
fn drop_during_a_panic_survives_ports_that_panic_again() {
    // The first call asks whether to adopt the child, and the next ones try to end it.
    for nth in 1..12 {
        is_killed_and_adopted_when_dropped(nth);
    }
    is_killed_and_adopted_when_dropped(ALWAYS);
}

/// Starts one child, and panics when a stream is started.
struct PanicsAtStream {
    child: Option<FusedChild>,
    panics_at: usize,
    started: usize,
}

impl PanicsAtStream {
    fn start(&mut self) {
        self.started += 1;
        if self.started == self.panics_at {
            resume_unwind(Box::new("planted panic at a stream"));
        }
    }
}

impl ProcessControlPort for PanicsAtStream {
    type Child = FusedChild;

    fn spawn_child(
        &mut self,
        _spec: &CommandSpec,
        _env_policy: &ChildEnvPolicy,
    ) -> std::io::Result<Self::Child> {
        self.child.take().ok_or_else(|| std::io::Error::other("no child"))
    }

    fn start_stdin(
        &mut self,
        _child: &mut Self::Child,
        _stdin: &CommandStdin,
    ) -> std::io::Result<Option<ChildStdinStream>> {
        self.start();
        Ok(None)
    }

    fn start_stdout(
        &mut self,
        _child: &mut Self::Child,
    ) -> std::io::Result<Option<ChildOutputStream>> {
        self.start();
        Ok(None)
    }

    fn start_stderr(
        &mut self,
        _child: &mut Self::Child,
    ) -> std::io::Result<Option<ChildOutputStream>> {
        self.start();
        Ok(None)
    }
}

#[test]
fn child_is_killed_when_the_start_of_a_stream_panics() {
    for panics_at in 1..=3 {
        let child = FusedChild::new(
            &Fuse::default(),
            LeaderPollStatus::Running,
            GroupProbeStatus::NoLiveMembers,
        );
        let kills = Arc::clone(&child.kills);
        let control = PanicsAtStream { child: Some(child), panics_at, started: 0 };
        let mut runner =
            StdProcessRunner::with_clock_and_control(FusedClock(Fuse::default()), control);
        let checked = sample_spec("cli", &[], "").map(|spec| {
            assert!(catch_unwind(AssertUnwindSafe(|| runner.spawn(&spec))).is_err());
        });
        assert_eq!(checked, Some(()));
        assert_eq!(kills.load(Ordering::Acquire), 1, "stream {panics_at}");
    }
}

/// Starts one child with an output, and then fails to start its error stream.
struct FailsAtStderr(Option<FusedChild>, Option<ChildOutputStream>);

impl ProcessControlPort for FailsAtStderr {
    type Child = FusedChild;

    fn spawn_child(
        &mut self,
        _spec: &CommandSpec,
        _env_policy: &ChildEnvPolicy,
    ) -> std::io::Result<Self::Child> {
        self.0.take().ok_or_else(|| std::io::Error::other("no child"))
    }

    fn start_stdin(
        &mut self,
        _child: &mut Self::Child,
        _stdin: &CommandStdin,
    ) -> std::io::Result<Option<ChildStdinStream>> {
        Ok(None)
    }

    fn start_stdout(
        &mut self,
        _child: &mut Self::Child,
    ) -> std::io::Result<Option<ChildOutputStream>> {
        Ok(self.1.take())
    }

    fn start_stderr(
        &mut self,
        _child: &mut Self::Child,
    ) -> std::io::Result<Option<ChildOutputStream>> {
        Err(std::io::Error::other("no stderr"))
    }
}

#[test]
fn started_stream_stays_open_during_the_cleanup_of_a_failed_start() {
    for (group, is_stopped) in
        [(GroupProbeStatus::NoLiveMembers, true), (GroupProbeStatus::LiveMembersRemain, false)]
    {
        let (output, stdout) = ChildOutputStream::paired();
        let mut child = FusedChild::new(&Fuse::default(), LeaderPollStatus::Running, group);
        child.output = Some(output.clone());
        let (heard, stops) = (Arc::clone(&child.heard), Arc::clone(&child.stops));
        let control = FailsAtStderr(Some(child), Some(stdout));
        let mut runner =
            StdProcessRunner::with_clock_and_control(FusedClock(Fuse::default()), control);
        let failure = sample_spec("cli", &[], "")
            .and_then(|spec| runner.spawn_with_stop_handle(&spec, None, None).err());
        let confirmed = matches!(failure, Some(crate::ProcessFailure::Terminal(_)));
        assert_eq!(confirmed, is_stopped, "{failure:?}");
        assert!(heard.load(Ordering::Acquire) >= 1);
        assert!(!output.send_bytes(Vec::new()), "the stream is still open");
        // The failure is dropped now. Let the orphan cleanup end its child.
        stops.store(true, Ordering::Release);
    }
}
