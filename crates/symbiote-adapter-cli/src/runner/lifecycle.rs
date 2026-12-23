//! Managed child process lifecycle state machine, timeout, and reaping logic.

use core::time::Duration;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::thread;

use symbiote_runtime::{ClockPort, MonotonicInstant};

use super::containment::{ConfirmedTermination, ProcessError, ProcessOutput, StdinDeliveryState};
use super::ports::{ManagedChildPort, ProcessStopStatus};
use super::process_group::{GroupKillOutcome, GroupProbeStatus, LeaderPollStatus};
use super::streams::{StdinPoll, StreamPollStatus, StreamSlots};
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
            // confirm every member in the process group is a zombie, or is
            // exiting already, without reaping the leader.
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

verin::verus! {
    /// Return until when the rest of the output of a leader that has exited is waited for.
    ///
    /// A poll and a kill both ask this, so neither can wait longer than the other. It counts from
    /// the first time that the exit was seen, and is never later than the time limit.
    const fn output_wait_ends_at(
        exited_at: MonotonicInstant,
        grace_ms: u64,
        deadline: MonotonicInstant,
    ) -> (out: MonotonicInstant)
        ensures
            out.spec_millis() <= deadline.spec_millis(),
            out.spec_millis() <= exited_at.spec_millis() + grace_ms,
            out == deadline || out.spec_millis() == exited_at.spec_millis() + grace_ms,
    {
        let grace_ends_at = exited_at.saturating_add_millis(grace_ms);
        if grace_ends_at.has_reached(deadline) { deadline } else { grace_ends_at }
    }
}

/// Whether the leader ended by itself. Only then its output may count as an answer.
///
/// The first thing that is known stays. After our first signal the exit of a child doesn't count
/// any more, also if it is 0. A real child can't catch our `KILL`, but one of its descendants may be
/// hit first. Then the leader could see a closed pipe and exit with 0, with an output that we cut
/// off. And a [`ManagedChildPort`] doesn't say which signal it sends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum LeaderEnd {
    /// It was not seen to exit, and got no signal from us.
    Unknown,
    /// It was seen to have exited before we sent a signal.
    ByItself,
    /// We sent a signal before that, or tried to.
    Signalled,
}

/// A child process that may still run, with all that is known about its end.
///
/// The child never leaves this struct while a port or the clock is called: these are injected
/// and may panic. Each step is written down at once, so after a panic `Drop` finds the child and
/// goes on from there.
pub(super) struct ActiveChild<C> {
    pub(super) child: C,
    pub(super) reap_state: ChildReapState,
    pub(super) leader_end: LeaderEnd,
    /// When the leader was first seen to have exited, from which the time for its output counts.
    pub(super) exited_at: Option<MonotonicInstant>,
    /// Whether the last kill was answered "not permitted". Only then may the leader be reaped
    /// without a kill that got through. After that its group id can belong to another group, so
    /// no kill can be sent any more. A kill that failed otherwise may get through later.
    pub(super) kill_refused: bool,
}

impl<C> ActiveChild<C> {
    pub(super) const fn running(child: C) -> Self {
        Self {
            child,
            reap_state: ChildReapState::Unreaped,
            leader_end: LeaderEnd::Unknown,
            exited_at: None,
            kill_refused: false,
        }
    }
}

impl<C: ManagedChildPort> ActiveChild<C> {
    /// Return when the leader was first seen to have exited, or `None` while it runs. Its exit is
    /// kept if it was also reaped.
    pub(super) fn poll_leader_exit<Clk: ClockPort>(
        &mut self,
        clock: &Clk,
    ) -> io::Result<Option<MonotonicInstant>> {
        if !self.probe_leader_exit()? {
            return Ok(None);
        }
        Ok(Some(self.note_exit(clock)))
    }

    /// Note that the leader was seen to have exited, and return when that was seen first.
    fn note_exit<Clk: ClockPort>(&mut self, clock: &Clk) -> MonotonicInstant {
        if self.leader_end == LeaderEnd::Unknown {
            self.leader_end = LeaderEnd::ByItself;
        }
        self.first_seen_exit(clock)
    }

    /// Return when the exit of the leader was first seen. The first time stays, because a later one
    /// would give the output more than its time.
    fn first_seen_exit<Clk: ClockPort>(&mut self, clock: &Clk) -> MonotonicInstant {
        *self.exited_at.get_or_insert_with(|| clock.now())
    }

    fn probe_leader_exit(&mut self) -> io::Result<bool> {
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

    /// Keep the time of the exit if the leader was reaped just now. Returns whether it is reaped.
    fn note_reaped_exit<Clk: ClockPort>(&mut self, clock: &Clk) -> bool {
        let reaped = !matches!(
            self.reap_state,
            ChildReapState::Unreaped | ChildReapState::GroupKillSentUnreaped
        );
        if reaped {
            let _seen = self.first_seen_exit(clock);
        }
        reaped
    }

    /// Return the exit of a leader that ended by itself and was reaped.
    const fn own_exit(&self) -> Option<ProcessExit> {
        match (self.leader_end, self.reap_state) {
            (
                LeaderEnd::ByItself | LeaderEnd::Unknown,
                ChildReapState::LeaderReapedUnkilled(exit)
                | ChildReapState::LeaderReapedAfterGroupKill(exit)
                | ChildReapState::LeaderReapedAwaitingGroup(exit)
                | ChildReapState::FullyReaped(exit),
            ) => Some(exit),
            _ => None,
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
        if self.leader_end == LeaderEnd::Unknown {
            self.leader_end = LeaderEnd::Signalled;
        }
        reap_after_group_kill(&mut self.child, &mut self.reap_state, clock, &mut self.kill_refused)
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

const fn reaped_leader_state(exit: ProcessExit, can_reap_restricted: bool) -> ChildReapState {
    if can_reap_restricted {
        ChildReapState::LeaderReapedAfterGroupKill(exit)
    } else {
        ChildReapState::LeaderReapedUnkilled(exit)
    }
}

fn probe_reaped_leader_stop<C: ManagedChildPort>(
    child: &mut C,
    exit: ProcessExit,
    can_reap_restricted: bool,
    reap_state: &mut ChildReapState,
) -> ProcessStopStatus {
    // The leader is gone for good. Keep that first, because the probes below may panic.
    *reap_state = reaped_leader_state(exit, can_reap_restricted);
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
    /// Nothing is left running. The leader had ended by itself, and the end of its output has not
    /// arrived yet. It is waited for until `until`, which is never after the time limit.
    Draining {
        witness: ConfirmedTermination,
        exit: ProcessExit,
        until: MonotonicInstant,
    },
    /// Nothing is left running. The result stays here until it is given away.
    Confirmed {
        witness: ConfirmedTermination,
        result: Option<Result<ProcessOutput, ProcessError>>,
    },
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
            Self::Draining { .. } | Self::Confirmed { .. } | Self::OrphanAdopted => None,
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

/// The readers are told as soon as the exit is known, before a probe of the group, because a probe
/// can take as long as the whole time of the output.
fn poll_active_stop_status<C: ManagedChildPort, Clk: ClockPort>(
    active: &mut ActiveChild<C>,
    streams: &StreamSlots,
    clock: &Clk,
    allow_reap_without_group_kill: bool,
) -> ProcessStopStatus {
    if active.exited_at.is_some() {
        streams.tell_leader_exit();
    }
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
            let leader = child.poll_leader_state();
            // The time of the output runs from now on, also if the leader can't be reaped yet. If it
            // was reaped just now, that is kept first, because the clock may panic.
            if let Ok(LeaderPollStatus::Reaped(exit)) = leader {
                *reap_state = reaped_leader_state(exit, can_reap_restricted);
            }
            if matches!(leader, Ok(LeaderPollStatus::ExitedUnreaped | LeaderPollStatus::Reaped(_)))
            {
                let _seen = active.note_exit(clock);
                streams.tell_leader_exit();
            }
            let ActiveChild { child, reap_state, .. } = active;
            match leader {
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
    /// Kill the child, and drop its output.
    pub(super) fn abort(&mut self) -> Result<(), ProcessError> {
        if let ManagedLifecycle::Active(active) = &mut self.lifecycle {
            let (_, witness) = active.terminate(&self.clock).inspect_err(|_| {
                let _reaped = active.note_reaped_exit(&self.clock);
            })?;
            self.lifecycle = ManagedLifecycle::Confirmed { witness, result: None };
        }
        self.streams.clear();
        Ok(())
    }

    /// Go on from a child that has stopped. Its output is kept only if it ended by itself.
    fn leave_active(&mut self, witness: ConfirmedTermination) {
        let (own_exit, deadline) = (
            self.lifecycle
                .as_active()
                .and_then(|active| Some((active.own_exit()?, active.exited_at))),
            self.deadline,
        );
        let Some((exit, seen)) = own_exit else {
            self.lifecycle = ManagedLifecycle::Confirmed { witness, result: None };
            self.streams.clear();
            return;
        };
        let exited_at = seen.unwrap_or_else(|| self.clock.now());
        let until = output_wait_ends_at(exited_at, self.post_exit_grace_ms, deadline);
        self.streams.tell_leader_exit();
        self.lifecycle = ManagedLifecycle::Draining { witness, exit, until };
    }

    /// Take in the rest of the output, without waiting. Returns `false` while more may come.
    ///
    /// At the time limit the result is that it was reached, also if the output is complete. When
    /// the own time of the output is over, it counts only if all that the leader wrote is there.
    fn drain(&mut self) -> bool {
        let ManagedLifecycle::Draining { witness, exit, until } = self.lifecycle else {
            return true;
        };
        let polled = self.streams.poll_all();
        let now = self.clock.now();
        let result = match polled {
            _ if now.has_reached(self.deadline) => {
                Some(Err(ProcessError::TimedOut { timeout: self.timeout }))
            }
            Ok(StreamPollStatus { stdin: StdinPoll::Resolved(stdin), outputs_ready: true }) => {
                Some(Ok(self.take_output(exit, witness, stdin)))
            }
            Ok(_) if !now.has_reached(until) || self.streams.answer_may_still_be_whole() => {
                return false;
            }
            Ok(StreamPollStatus { stdin: StdinPoll::Resolved(stdin), .. })
                if self.streams.has_whole_answer() =>
            {
                Some(Ok(self.take_output(exit, witness, stdin)))
            }
            Ok(_) => None,
            Err(err) => Some(Err(err)),
        };
        self.streams.clear();
        self.lifecycle = ManagedLifecycle::Confirmed { witness, result };
        true
    }

    fn take_output(
        &mut self,
        exit: ProcessExit,
        witness: ConfirmedTermination,
        stdin_delivery: StdinDeliveryState,
    ) -> ProcessOutput {
        let (stdout_bytes, stderr_bytes) = self.streams.take_ready_outputs();
        ProcessOutput::new(
            exit,
            String::from_utf8_lossy(&stdout_bytes).into_owned(),
            String::from_utf8_lossy(&stderr_bytes).into_owned(),
        )
        .with_stdin_delivery(stdin_delivery)
        .with_containment_tier(witness.containment_tier())
    }

    fn abort_on_timeout(&mut self) -> ProcessError {
        match self.abort() {
            Ok(()) => ProcessError::TimedOut { timeout: self.timeout },
            Err(kill_err) => kill_err,
        }
    }

    fn abort_on_stream_error(&mut self, err: ProcessError) -> ProcessError {
        if let Err(abort_err) = self.abort() {
            return ProcessError::IoFailed(format!("{err}; cleanup failed: {abort_err}"));
        }
        err
    }

    pub(super) fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
        if !self.drain() {
            return Ok(None);
        }
        let active = match &mut self.lifecycle {
            ManagedLifecycle::Active(active) => active,
            ManagedLifecycle::Confirmed { result, .. } if result.is_some() => {
                return result.take().transpose();
            }
            ManagedLifecycle::Draining { .. }
            | ManagedLifecycle::Confirmed { .. }
            | ManagedLifecycle::OrphanAdopted => {
                return Err(ProcessError::IoFailed("process handle already completed".to_owned()));
            }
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
            let exited = if should_probe {
                self.last_leader_probe = Some(now);
                active
                    .poll_leader_exit(&self.clock)
                    .map_err(|err| ProcessError::IoFailed(err.to_string()))?
            } else {
                None
            };
            let Some(exited_at) = exited else {
                if self.clock.now().has_reached(self.deadline) {
                    return Err(self.abort_on_timeout());
                }
                return Ok(None);
            };
            if !stream_status.all_ready() {
                stream_status = match self.streams.poll_all() {
                    Ok(status) => status,
                    Err(err) => return Err(self.abort_on_stream_error(err)),
                };
            }
            exited_at
        };
        self.streams.tell_leader_exit();

        if self.clock.now().has_reached(self.deadline) {
            return Err(self.abort_on_timeout());
        }

        let wait_ends_at = output_wait_ends_at(exited_at, self.post_exit_grace_ms, self.deadline);
        if !stream_status.all_ready()
            && (!self.clock.now().has_reached(wait_ends_at)
                || self.streams.answer_may_still_be_whole())
        {
            return Ok(None);
        }

        // Terminate any lingering descendants while the zombie leader still pins its PGID,
        // then reap the leader so neither descendants nor blocked reader threads survive.
        let (exit, witness) = active.terminate(&self.clock)?;
        self.lifecycle = ManagedLifecycle::Confirmed { witness, result: None };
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
        // Other systems have no reader that can tell.
        if cfg!(unix) && !self.streams.has_whole_answer() {
            self.streams.clear();
            return Err(ProcessError::IncompleteOutput(
                "the time for it was over before all of stdout was read".to_owned(),
            ));
        }
        Ok(Some(self.take_output(exit, witness, stdin_delivery)))
    }

    /// Kill what is left of the child. If the leader had ended by itself before that, its output
    /// is kept for the next question about the stop.
    ///
    /// This doesn't wait for the end of that output. While it is missing, the kill is an error,
    /// though nothing is left running, so that the caller asks again.
    pub(super) fn kill(&mut self) -> Result<(), ProcessError> {
        if let ManagedLifecycle::Active(active) = &mut self.lifecycle {
            if active.leader_end == LeaderEnd::Unknown {
                // If this can't be known, the output must not count. The kill goes on.
                drop(active.poll_leader_exit(&self.clock));
            }
            // The time of the output runs from now on, also if the group can't be ended yet.
            if active.exited_at.is_some() {
                self.streams.tell_leader_exit();
            }
            let (_, witness) = active.terminate(&self.clock).inspect_err(|_| {
                if active.note_reaped_exit(&self.clock) {
                    self.streams.tell_leader_exit();
                }
            })?;
            self.leave_active(witness);
        }
        if self.drain() {
            Ok(())
        } else {
            Err(ProcessError::IoFailed(
                "the process has ended, but the end of its output has not arrived yet".to_owned(),
            ))
        }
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
        if let ManagedLifecycle::Active(active) = &mut self.lifecycle {
            let allow_reap_without_group_kill =
                allow_reap_without_group_kill && active.kill_refused;
            match poll_active_stop_status(
                active,
                &self.streams,
                &self.clock,
                allow_reap_without_group_kill,
            ) {
                ProcessStopStatus::ConfirmedStopped(witness) => self.leave_active(witness),
                status => {
                    let _reaped = active.note_reaped_exit(&self.clock);
                    if active.exited_at.is_some() {
                        self.streams.tell_leader_exit();
                    }
                    return status;
                }
            }
        }
        let _ended = self.drain();
        match &mut self.lifecycle {
            // The status has no place for an error. It stays for `try_wait`.
            ManagedLifecycle::Confirmed { witness, result } => {
                match result.take_if(|result| result.is_ok()) {
                    Some(Ok(output)) => {
                        ProcessStopStatus::ConfirmedWithOutput { output, termination: *witness }
                    }
                    Some(Err(_)) | None => ProcessStopStatus::ConfirmedStopped(*witness),
                }
            }
            ManagedLifecycle::Draining { .. }
            | ManagedLifecycle::Active(_)
            | ManagedLifecycle::OrphanAdopted => ProcessStopStatus::Inconclusive,
        }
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

/// Kill the group of `child`, and keep whether the kill was refused.
fn kill_group<C: ManagedChildPort>(
    child: &mut C,
    kill_refused: &mut bool,
) -> Result<(), ProcessError> {
    let killed = execute_group_kill(child);
    *kill_refused = killed.as_ref().is_err_and(|err| err.kind() == io::ErrorKind::PermissionDenied);
    killed.map_err(|err| ProcessError::IoFailed(err.to_string()))
}

fn reap_after_group_kill<C: ManagedChildPort, Clk: ClockPort>(
    child: &mut C,
    reap_state: &mut ChildReapState,
    clock: &Clk,
    kill_refused: &mut bool,
) -> Result<(ProcessExit, ConfirmedTermination), ProcessError> {
    match *reap_state {
        ChildReapState::Unreaped | ChildReapState::GroupKillSentUnreaped => {
            kill_group(child, kill_refused)?;
            *reap_state = ChildReapState::GroupKillSentUnreaped;
        }
        ChildReapState::LeaderReapedUnkilled(exit)
        | ChildReapState::LeaderReapedAfterGroupKill(exit) => {
            kill_group(child, kill_refused)?;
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
        match managed.abort() {
            Ok(()) => return Ok(()),
            Err(err) => {
                let _status = managed.poll_stop_status();
                if managed.is_active() && attempt == MAX_SYNC_CLEANUP_RETRIES {
                    let _status = managed.poll_stop_status_after_kill_exhaustion();
                }
                if !managed.is_active() {
                    return Ok(());
                }
                if attempt == MAX_SYNC_CLEANUP_RETRIES {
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
pub(super) fn kill_and_reap<C: ManagedChildPort, Clk: ClockPort>(
    child: &mut C,
    clock: &Clk,
) -> Result<(), ProcessError> {
    let mut state = ChildReapState::Unreaped;
    reap_after_group_kill(child, &mut state, clock, &mut false)?;
    Ok(())
}
