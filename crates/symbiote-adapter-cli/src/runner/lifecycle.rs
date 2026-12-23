//! Managed child process lifecycle state machine, timeout, and reaping logic.

use core::time::Duration;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::thread;

use symbiote_runtime::{ClockPort, MonotonicInstant};

use super::containment::{ConfirmedTermination, ProcessError, ProcessOutput};
use super::ports::{ManagedChildPort, ProcessStopStatus};
use super::process_group::{GroupKillOutcome, GroupProbeStatus, LeaderPollStatus};
use super::streams::{StdinPoll, StreamSlots};
use super::types::{CliTimeoutSecs, ProcessExit};

pub(super) fn execute_group_kill<C: ManagedChildPort>(child: &mut C) -> io::Result<()> {
    match child.kill_process_group()? {
        GroupKillOutcome::Signaled | GroupKillOutcome::NoSuchProcessGroup => {
            // Also signal the direct child in case it moved to another process
            // group via setpgid while still alive.
            child.kill_direct_child()
        }
        GroupKillOutcome::PermissionDenied => {
            // On macOS/XNU, kill(-pgid, SIGKILL) returns EPERM both when only
            // zombie processes remain in the group AND when living group
            // members cannot be signaled. Never trust leader exit alone;
            // confirm every member in the process group is a zombie without
            // reaping the leader.
            if child.probe_group_has_only_zombies().unwrap_or(false) {
                Ok(())
            } else {
                Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "process group kill not permitted",
                ))
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ChildReapState {
    Unreaped,
    GroupKillSentUnreaped,
    LeaderReapedUnkilled(ProcessExit),
    LeaderReapedAfterGroupKill(ProcessExit),
    LeaderReapedAwaitingGroup(ProcessExit),
    FullyReaped(ProcessExit),
}

/// A child process that may still run, with all that is known about its end.
///
/// The child never leaves this struct while a port or the clock is called: these are injected
/// and may panic. Each step is written down at once, so after a panic `Drop` finds the child and
/// goes on from there.
pub(super) struct ActiveChild<C> {
    pub(super) child: C,
    pub(super) reap_state: ChildReapState,
    /// When the leader was first seen to have exited, from which the time for its output counts.
    pub(super) exited_at: Option<MonotonicInstant>,
}

impl<C> ActiveChild<C> {
    pub(super) const fn running(child: C) -> Self {
        Self { child, reap_state: ChildReapState::Unreaped, exited_at: None }
    }
}

impl<C: ManagedChildPort> ActiveChild<C> {
    /// Return `true` if the leader has exited, and keep its exit if it was also reaped.
    fn poll_leader_exit(&mut self) -> io::Result<bool> {
        let reaped = match self.reap_state {
            ChildReapState::Unreaped => ChildReapState::LeaderReapedUnkilled,
            ChildReapState::GroupKillSentUnreaped => ChildReapState::LeaderReapedAfterGroupKill,
            ChildReapState::LeaderReapedUnkilled(_)
            | ChildReapState::LeaderReapedAfterGroupKill(_)
            | ChildReapState::LeaderReapedAwaitingGroup(_)
            | ChildReapState::FullyReaped(_) => return Ok(true),
        };
        match self.child.poll_leader_state()? {
            LeaderPollStatus::Running => return Ok(false),
            LeaderPollStatus::ExitedUnreaped => {}
            LeaderPollStatus::Reaped(exit) => self.reap_state = reaped(exit),
        }
        Ok(true)
    }

    /// Keep the time of the exit if the leader was reaped just now.
    fn note_reaped_exit<Clk: ClockPort>(&mut self, clock: &Clk) {
        let reaped = !matches!(
            self.reap_state,
            ChildReapState::Unreaped | ChildReapState::GroupKillSentUnreaped
        );
        if reaped {
            // The first time stays. A later one would give the output more than its time.
            let _first = self.exited_at.get_or_insert_with(|| clock.now());
        }
    }

    /// Kill what is left of the process group and reap the leader.
    fn terminate<Clk: ClockPort>(
        &mut self,
        clock: &Clk,
    ) -> Result<(ProcessExit, ConfirmedTermination), ProcessError> {
        if let ChildReapState::FullyReaped(exit) = self.reap_state {
            let witness = mint_reaped_group_witness(&self.child);
            return match self.child.finalize_containment() {
                Ok(()) => Ok((exit, witness)),
                Err(err) => Err(ProcessError::IoFailed(err.to_string())),
            };
        }
        reap_after_group_kill(&mut self.child, &mut self.reap_state, clock)
    }
}

fn mint_reaped_group_witness<C: ManagedChildPort>(child: &C) -> ConfirmedTermination {
    ConfirmedTermination::from_reaped_group(child.containment_tier(), child.session_escape_status())
}

fn mint_reaped_group_absent_witness<C: ManagedChildPort>(child: &C) -> ConfirmedTermination {
    ConfirmedTermination::from_reaped_group_absent(
        child.containment_tier(),
        child.session_escape_status(),
    )
}

fn finalize_and_confirm_group<C: ManagedChildPort>(child: &mut C) -> ProcessStopStatus {
    let witness = mint_reaped_group_witness(child);
    match child.finalize_containment() {
        Ok(()) => ProcessStopStatus::ConfirmedStopped(witness),
        Err(_) => ProcessStopStatus::Inconclusive,
    }
}

fn finalize_and_confirm_absent<C: ManagedChildPort>(child: &mut C) -> ProcessStopStatus {
    let witness = mint_reaped_group_absent_witness(child);
    match child.finalize_containment() {
        Ok(()) => ProcessStopStatus::ConfirmedStopped(witness),
        Err(_) => ProcessStopStatus::Inconclusive,
    }
}

fn probe_reaped_leader_stop<C: ManagedChildPort>(
    child: &mut C,
    exit: ProcessExit,
    can_reap_restricted: bool,
    reap_state: &mut ChildReapState,
) -> ProcessStopStatus {
    // The leader is gone for good. Keep that first, because the probes below may panic.
    *reap_state = if can_reap_restricted {
        ChildReapState::LeaderReapedAfterGroupKill(exit)
    } else {
        ChildReapState::LeaderReapedUnkilled(exit)
    };
    match child.probe_group_stopped() {
        Ok(GroupProbeStatus::NoLiveMembers) => {
            *reap_state = ChildReapState::FullyReaped(exit);
            finalize_and_confirm_group(child)
        }
        Ok(GroupProbeStatus::LiveMembersRemain) => ProcessStopStatus::StillRunning,
        Ok(GroupProbeStatus::RestrictedVisibility) if can_reap_restricted => {
            *reap_state = ChildReapState::LeaderReapedAwaitingGroup(exit);
            match child.probe_reaped_group_absent() {
                Ok(true) => finalize_and_confirm_absent(child),
                Ok(false) => ProcessStopStatus::StillRunning,
                Err(_) => ProcessStopStatus::Inconclusive,
            }
        }
        Ok(GroupProbeStatus::RestrictedVisibility) | Err(_) => ProcessStopStatus::Inconclusive,
    }
}

pub(super) enum ManagedLifecycle<C> {
    Active(ActiveChild<C>),
    Confirmed(ConfirmedTermination),
    /// `Drop` took the child out, for the orphan reaper if the child allows that.
    OrphanAdopted,
}

impl<C> ManagedLifecycle<C> {
    pub(super) const fn is_active(&self) -> bool {
        matches!(self, Self::Active(_))
    }

    pub(super) const fn as_active(&self) -> Option<&ActiveChild<C>> {
        match self {
            Self::Active(active) => Some(active),
            Self::Confirmed(_) | Self::OrphanAdopted => None,
        }
    }
}

pub(super) struct ManagedProcess<C, Clk> {
    pub(super) lifecycle: ManagedLifecycle<C>,
    pub(super) streams: StreamSlots,
    pub(super) clock: Clk,
    pub(super) deadline: MonotonicInstant,
    pub(super) timeout: CliTimeoutSecs,
    pub(super) post_exit_grace_ms: u64,
    pub(super) leader_probe_interval_ms: u64,
    pub(super) last_leader_probe: Option<MonotonicInstant>,
}

impl<C, Clk> ManagedProcess<C, Clk> {
    /// Start the streams of a child that runs, without taking the child out.
    ///
    /// Each stream is kept as soon as it has started. If a later one fails, the earlier ones stay
    /// open during the cleanup that follows, so that the child doesn't see a closed pipe first.
    pub(super) fn start_streams(
        &mut self,
        start: impl FnOnce(&mut C, &mut StreamSlots) -> io::Result<()>,
    ) -> io::Result<()> {
        if let ManagedLifecycle::Active(active) = &mut self.lifecycle {
            start(&mut active.child, &mut self.streams)?;
        }
        Ok(())
    }

    pub(super) const fn is_active(&self) -> bool {
        self.lifecycle.is_active()
    }

    pub(super) fn observed_output_bytes(&self) -> u64 {
        self.streams.observed_output_bytes()
    }
}

fn poll_active_stop_status<C: ManagedChildPort>(
    active: &mut ActiveChild<C>,
    allow_reap_without_group_kill: bool,
) -> ProcessStopStatus {
    let ActiveChild { child, reap_state, .. } = active;
    match *reap_state {
        ChildReapState::FullyReaped(_) => finalize_and_confirm_group(child),
        ChildReapState::LeaderReapedUnkilled(exit) => {
            probe_reaped_leader_stop(child, exit, allow_reap_without_group_kill, reap_state)
        }
        ChildReapState::LeaderReapedAfterGroupKill(exit) => {
            probe_reaped_leader_stop(child, exit, true, reap_state)
        }
        ChildReapState::LeaderReapedAwaitingGroup(_) => match child.probe_reaped_group_absent() {
            Ok(true) => finalize_and_confirm_absent(child),
            Ok(false) => ProcessStopStatus::StillRunning,
            Err(_) => ProcessStopStatus::Inconclusive,
        },
        ChildReapState::Unreaped | ChildReapState::GroupKillSentUnreaped => {
            let can_reap_restricted = allow_reap_without_group_kill
                || matches!(*reap_state, ChildReapState::GroupKillSentUnreaped);
            match child.poll_leader_state() {
                Ok(LeaderPollStatus::Running) => ProcessStopStatus::StillRunning,
                Ok(LeaderPollStatus::ExitedUnreaped) => match child.probe_group_stopped() {
                    Ok(GroupProbeStatus::NoLiveMembers) => match child.try_wait_exit() {
                        Ok(Some(exit)) => {
                            *reap_state = ChildReapState::FullyReaped(exit);
                            finalize_and_confirm_group(child)
                        }
                        Ok(None) => ProcessStopStatus::StillRunning,
                        Err(_) => ProcessStopStatus::Inconclusive,
                    },
                    Ok(GroupProbeStatus::LiveMembersRemain) => ProcessStopStatus::StillRunning,
                    Ok(GroupProbeStatus::RestrictedVisibility) if can_reap_restricted => {
                        match child.try_wait_exit() {
                            Ok(Some(exit)) => {
                                *reap_state = ChildReapState::LeaderReapedAwaitingGroup(exit);
                                match child.probe_reaped_group_absent() {
                                    Ok(true) => finalize_and_confirm_absent(child),
                                    Ok(false) => ProcessStopStatus::StillRunning,
                                    Err(_) => ProcessStopStatus::Inconclusive,
                                }
                            }
                            Ok(None) => ProcessStopStatus::StillRunning,
                            Err(_) => ProcessStopStatus::Inconclusive,
                        }
                    }
                    Ok(GroupProbeStatus::RestrictedVisibility) | Err(_) => {
                        ProcessStopStatus::Inconclusive
                    }
                },
                Ok(LeaderPollStatus::Reaped(exit)) => {
                    probe_reaped_leader_stop(child, exit, can_reap_restricted, reap_state)
                }
                Err(_) => ProcessStopStatus::Inconclusive,
            }
        }
    }
}

impl<C: ManagedChildPort, Clk: ClockPort> ManagedProcess<C, Clk> {
    fn try_abort_active(&mut self) -> Result<(), ProcessError> {
        if let ManagedLifecycle::Active(active) = &mut self.lifecycle {
            match active.terminate(&self.clock) {
                Ok((_, witness)) => self.lifecycle = ManagedLifecycle::Confirmed(witness),
                Err(err) => {
                    active.note_reaped_exit(&self.clock);
                    return Err(err);
                }
            }
        }
        self.streams.clear();
        Ok(())
    }

    fn abort_on_timeout(&mut self) -> ProcessError {
        match self.try_abort_active() {
            Ok(()) => ProcessError::TimedOut { timeout: self.timeout },
            Err(kill_err) => kill_err,
        }
    }

    fn abort_on_stream_error(&mut self, err: ProcessError) -> ProcessError {
        if let Err(abort_err) = self.try_abort_active() {
            return ProcessError::IoFailed(format!("{err}; cleanup failed: {abort_err}"));
        }
        err
    }

    pub(super) fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
        let ManagedLifecycle::Active(active) = &mut self.lifecycle else {
            return Err(ProcessError::IoFailed("process handle already completed".to_owned()));
        };

        if self.clock.now().has_reached(self.deadline) {
            return Err(self.abort_on_timeout());
        }

        let mut stream_status = match self.streams.poll_all() {
            Ok(status) => status,
            Err(err) => return Err(self.abort_on_stream_error(err)),
        };

        let exited_at = if let Some(exited_at) = active.exited_at {
            exited_at
        } else {
            let now = self.clock.now();
            let should_probe = stream_status.all_ready()
                || self.last_leader_probe.is_none_or(|last| {
                    now.saturating_duration_since(last) >= self.leader_probe_interval_ms
                });
            let exited = should_probe && {
                self.last_leader_probe = Some(now);
                active.poll_leader_exit().map_err(|err| ProcessError::IoFailed(err.to_string()))?
            };
            if !exited {
                if self.clock.now().has_reached(self.deadline) {
                    return Err(self.abort_on_timeout());
                }
                return Ok(None);
            }
            let exited_at = self.clock.now();
            active.exited_at = Some(exited_at);
            if !stream_status.all_ready() {
                stream_status = match self.streams.poll_all() {
                    Ok(status) => status,
                    Err(err) => return Err(self.abort_on_stream_error(err)),
                };
            }
            exited_at
        };

        if self.clock.now().has_reached(self.deadline) {
            return Err(self.abort_on_timeout());
        }

        if !stream_status.all_ready()
            && self.clock.now().saturating_duration_since(exited_at) < self.post_exit_grace_ms
        {
            return Ok(None);
        }

        // Terminate any lingering descendants while the zombie leader still pins its PGID,
        // then reap the leader so neither descendants nor blocked reader threads survive.
        let (exit, witness) = active.terminate(&self.clock)?;
        self.lifecycle = ManagedLifecycle::Confirmed(witness);
        if self.clock.now().has_reached(self.deadline) {
            self.streams.clear();
            return Err(ProcessError::TimedOut { timeout: self.timeout });
        }
        let StdinPoll::Resolved(stdin_delivery) = stream_status.stdin else {
            self.streams.clear();
            return Err(ProcessError::IoFailed(
                "stdin write did not complete before post-exit drain deadline".to_owned(),
            ));
        };
        let (stdout_bytes, stderr_bytes) = self.streams.take_ready_outputs();

        Ok(Some(
            ProcessOutput::new(
                exit,
                String::from_utf8_lossy(&stdout_bytes).into_owned(),
                String::from_utf8_lossy(&stderr_bytes).into_owned(),
            )
            .with_stdin_delivery(stdin_delivery)
            .with_containment_tier(witness.containment_tier()),
        ))
    }

    pub(super) fn kill(&mut self) -> Result<(), ProcessError> {
        self.try_abort_active()
    }

    pub(super) fn poll_stop_status(&mut self) -> ProcessStopStatus {
        self.poll_stop_status_with_policy(false)
    }

    pub(super) fn poll_stop_status_after_kill_exhaustion(&mut self) -> ProcessStopStatus {
        self.poll_stop_status_with_policy(true)
    }

    fn poll_stop_status_with_policy(
        &mut self,
        allow_reap_without_group_kill: bool,
    ) -> ProcessStopStatus {
        let active = match &mut self.lifecycle {
            ManagedLifecycle::Active(active) => active,
            ManagedLifecycle::Confirmed(witness) => {
                return ProcessStopStatus::ConfirmedStopped(*witness);
            }
            ManagedLifecycle::OrphanAdopted => return ProcessStopStatus::Inconclusive,
        };
        let status = poll_active_stop_status(active, allow_reap_without_group_kill);
        if let ProcessStopStatus::ConfirmedStopped(witness) = status {
            self.lifecycle = ManagedLifecycle::Confirmed(witness);
            self.streams.clear();
        } else {
            active.note_reaped_exit(&self.clock);
        }
        status
    }
}

pub(super) const BOUNDED_REAP_ATTEMPTS: usize = 50;
const BOUNDED_REAP_YIELD_ATTEMPTS: usize = 4;
const BOUNDED_REAP_SLEEP_MS: u64 = 5;

fn pause_reap_attempt<Clk: ClockPort>(attempt: usize, clock: &Clk) {
    if attempt < BOUNDED_REAP_YIELD_ATTEMPTS {
        thread::yield_now();
    } else {
        clock.sleep(Duration::from_millis(BOUNDED_REAP_SLEEP_MS));
    }
}

fn reap_after_group_kill<C: ManagedChildPort, Clk: ClockPort>(
    child: &mut C,
    reap_state: &mut ChildReapState,
    clock: &Clk,
) -> Result<(ProcessExit, ConfirmedTermination), ProcessError> {
    match *reap_state {
        ChildReapState::Unreaped | ChildReapState::GroupKillSentUnreaped => {
            execute_group_kill(child).map_err(|err| ProcessError::IoFailed(err.to_string()))?;
            *reap_state = ChildReapState::GroupKillSentUnreaped;
        }
        ChildReapState::LeaderReapedUnkilled(exit)
        | ChildReapState::LeaderReapedAfterGroupKill(exit) => {
            execute_group_kill(child).map_err(|err| ProcessError::IoFailed(err.to_string()))?;
            *reap_state = ChildReapState::LeaderReapedAfterGroupKill(exit);
        }
        ChildReapState::LeaderReapedAwaitingGroup(_) | ChildReapState::FullyReaped(_) => {}
    }
    let mut group_confirmed = false;
    for attempt in 0..BOUNDED_REAP_ATTEMPTS {
        match *reap_state {
            ChildReapState::LeaderReapedAfterGroupKill(exit) => match child.probe_group_stopped() {
                Ok(GroupProbeStatus::NoLiveMembers) => {
                    *reap_state = ChildReapState::FullyReaped(exit);
                    let witness = mint_reaped_group_witness(child);
                    child
                        .finalize_containment()
                        .map_err(|err| ProcessError::IoFailed(err.to_string()))?;
                    return Ok((exit, witness));
                }
                Ok(GroupProbeStatus::LiveMembersRemain) => {
                    pause_reap_attempt(attempt, clock);
                    continue;
                }
                Ok(GroupProbeStatus::RestrictedVisibility) => {
                    *reap_state = ChildReapState::LeaderReapedAwaitingGroup(exit);
                }
                Err(err) => return Err(ProcessError::IoFailed(err.to_string())),
            },
            ChildReapState::GroupKillSentUnreaped if !group_confirmed => {
                match child.probe_group_stopped() {
                    Ok(GroupProbeStatus::NoLiveMembers) => {
                        group_confirmed = true;
                    }
                    Ok(GroupProbeStatus::LiveMembersRemain) => {
                        pause_reap_attempt(attempt, clock);
                        continue;
                    }
                    Ok(GroupProbeStatus::RestrictedVisibility) => match child.try_wait_exit() {
                        Ok(Some(exit)) => {
                            *reap_state = ChildReapState::LeaderReapedAwaitingGroup(exit);
                        }
                        Ok(None) => {
                            pause_reap_attempt(attempt, clock);
                            continue;
                        }
                        Err(err) => return Err(ProcessError::IoFailed(err.to_string())),
                    },
                    Err(err) => return Err(ProcessError::IoFailed(err.to_string())),
                }
            }
            ChildReapState::Unreaped
            | ChildReapState::GroupKillSentUnreaped
            | ChildReapState::LeaderReapedUnkilled(_)
            | ChildReapState::LeaderReapedAwaitingGroup(_)
            | ChildReapState::FullyReaped(_) => {}
        }
        if let ChildReapState::LeaderReapedAwaitingGroup(exit) = *reap_state {
            match child.probe_reaped_group_absent() {
                Ok(true) => {
                    let witness = mint_reaped_group_absent_witness(child);
                    child
                        .finalize_containment()
                        .map_err(|err| ProcessError::IoFailed(err.to_string()))?;
                    return Ok((exit, witness));
                }
                Ok(false) => {
                    pause_reap_attempt(attempt, clock);
                    continue;
                }
                Err(err) => return Err(ProcessError::IoFailed(err.to_string())),
            }
        }
        match child.try_wait_exit() {
            Ok(Some(exit)) => {
                *reap_state = ChildReapState::FullyReaped(exit);
                let witness = mint_reaped_group_witness(child);
                child
                    .finalize_containment()
                    .map_err(|err| ProcessError::IoFailed(err.to_string()))?;
                return Ok((exit, witness));
            }
            Ok(None) => pause_reap_attempt(attempt, clock),
            Err(err) => return Err(ProcessError::IoFailed(err.to_string())),
        }
    }
    if !group_confirmed {
        return Err(ProcessError::IoFailed(
            "live process group members remained after termination signal".to_owned(),
        ));
    }
    Err(ProcessError::IoFailed(
        "child process did not exit within bounded reap window after termination signal".to_owned(),
    ))
}

pub(super) const MAX_SYNC_CLEANUP_RETRIES: usize = 16;

pub(super) fn confirm_managed_abort<C: ManagedChildPort, Clk: ClockPort>(
    managed: &mut ManagedProcess<C, Clk>,
    _primary_err: Option<&ProcessError>,
) -> Result<(), String> {
    let mut attempt = 0;
    loop {
        if !managed.is_active() {
            return Ok(());
        }
        match managed.kill() {
            Ok(()) => return Ok(()),
            Err(err) => {
                if managed.poll_stop_status().is_confirmed() {
                    return Ok(());
                }
                if attempt == MAX_SYNC_CLEANUP_RETRIES {
                    if managed.poll_stop_status_after_kill_exhaustion().is_confirmed() {
                        return Ok(());
                    }
                    return Err(format!("cleanup retries exhausted: {err}"));
                }
                managed.clock.sleep(Duration::from_millis(BOUNDED_REAP_SLEEP_MS));
                attempt += 1;
            }
        }
    }
}

fn drive_managed_step<C: ManagedChildPort, Clk: ClockPort>(
    managed: &mut ManagedProcess<C, Clk>,
    yields: &mut u8,
) -> Result<Option<ProcessOutput>, ProcessError> {
    match managed.try_wait() {
        Ok(Some(output)) => Ok(Some(output)),
        Ok(None) => {
            if *yields < 8 {
                *yields += 1;
                thread::yield_now();
            } else {
                managed.clock.sleep(Duration::from_millis(1));
            }
            Ok(None)
        }
        Err(err) => {
            if !managed.is_active() {
                return Err(err);
            }
            let hit_deadline = managed.clock.now().has_reached(managed.deadline);
            confirm_managed_abort(managed, Some(&err))
                .map_err(ProcessError::UnconfirmedTermination)?;
            if hit_deadline {
                return Err(ProcessError::TimedOut { timeout: managed.timeout });
            }
            Err(err)
        }
    }
}

pub(super) fn drive_managed_to_completion_uncancellable<C: ManagedChildPort, Clk: ClockPort>(
    managed: &mut ManagedProcess<C, Clk>,
) -> Result<ProcessOutput, ProcessError> {
    let mut yields = 0u8;
    loop {
        if let Some(output) = drive_managed_step(managed, &mut yields)? {
            return Ok(output);
        }
    }
}

pub(super) fn drive_managed_to_completion<C: ManagedChildPort, Clk: ClockPort>(
    managed: &mut ManagedProcess<C, Clk>,
    cancelled: Option<&AtomicBool>,
) -> Result<Option<ProcessOutput>, ProcessError> {
    let mut yields = 0u8;
    loop {
        if cancelled.is_some_and(|flag| flag.load(AtomicOrdering::Acquire)) {
            confirm_managed_abort(managed, None).map_err(ProcessError::UnconfirmedTermination)?;
            return Ok(None);
        }
        if let Some(output) = drive_managed_step(managed, &mut yields)? {
            return Ok(Some(output));
        }
    }
}

pub(super) fn cleanup_managed_on_init_error<C: ManagedChildPort, Clk: ClockPort>(
    managed: &mut ManagedProcess<C, Clk>,
    init_err: &io::Error,
) -> ProcessError {
    match confirm_managed_abort(managed, None) {
        Ok(()) => ProcessError::IoFailed(init_err.to_string()),
        Err(detail) => ProcessError::UnconfirmedTermination(format!("{init_err}; {detail}")),
    }
}

#[cfg(test)]
pub(super) fn kill_and_reap<C: ManagedChildPort, Clk: ClockPort>(child: &mut C, clock: &Clk) {
    let mut state = ChildReapState::Unreaped;
    drop(reap_after_group_kill(child, &mut state, clock));
}
