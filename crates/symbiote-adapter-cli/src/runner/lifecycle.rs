//! Managed child process lifecycle state machine, timeout, and reaping logic.

use core::num::NonZeroU8;
use core::time::Duration;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::thread;

use symbiote_runtime::{ClockPort, MonotonicInstant};
#[cfg(verus_keep_ghost)]
use vstd::prelude::nat;

use super::containment::{ConfirmedTermination, ProcessError, ProcessOutput, StdinDeliveryState};
use super::ports::{ManagedChildPort, ProcessStopStatus};
use super::process_group::{GroupKillOutcome, GroupProbeStatus, LeaderPollStatus};
use super::streams::{StdinPoll, StreamPollStatus, StreamSlots};
use super::types::{CliTimeoutSecs, ProcessExit};

/// Maximum number of additional post-exit process-group stop confirmation
/// polls allowed after the first reap window still observes live members
/// (`16`, matching `MAX_SYNC_CLEANUP_RETRIES` for 17 total attempts).
pub const MAX_POST_EXIT_GROUP_REAP_RETRIES: u8 = 16;

/// Strictly positive remaining post-exit process-group stop confirmation
/// retry count (`1..=16`).
///
/// Backed by [`NonZeroU8`] so `0` is unrepresentable in confirming states and
/// `Option<PostExitGroupReapRetries>` carries zero size overhead.
#[verin::domain(1..=16)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PostExitGroupReapRetries(NonZeroU8);

const _: () = assert!(
    core::mem::size_of::<Option<PostExitGroupReapRetries>>()
        == core::mem::size_of::<PostExitGroupReapRetries>()
);

impl PostExitGroupReapRetries {
    /// Initial bounded retry budget (`16`).
    pub const MAX: Self = Self::const_new::<MAX_POST_EXIT_GROUP_REAP_RETRIES>();

    /// Return the remaining post-exit group-stop confirmation retries (`1..=16`).
    #[inline]
    #[must_use]
    pub const fn as_u8(self) -> u8 {
        self.verified_as_u8()
    }

    /// Consume one retry attempt, returning `None` when the last retry (`1`)
    /// is exhausted.
    #[inline]
    #[must_use]
    pub fn decrement(self) -> Option<Self> {
        self.verified_decrement()
    }
}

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
    /// Post-exit process-group stop confirmation state held by an active child
    /// whose leader exited on its own.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub enum PostExitGroupReapState {
        /// No post-exit group-stop confirmation retry has been needed yet.
        Idle,
        /// A post-exit group kill succeeded, but live group members remained
        /// after a bounded reap window; `remaining` (`1..=16`) follow-up polls
        /// remain before failing with unconfirmed termination.
        Confirming {
            /// Remaining follow-up confirmation attempts (`1..=16`).
            remaining: PostExitGroupReapRetries,
        },
        /// All bounded post-exit group-stop confirmation attempts were
        /// exhausted with live members still present.
        Exhausted,
    }

    /// Outcome of recording one bounded reap window where live process-group
    /// members remained after a natural leader exit.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub enum PostExitGroupReapStep {
        /// Keep the child active, preserve captured output, and return
        /// `Ok(None)` so the next poll continues confirming group termination.
        ContinueWaiting(PostExitGroupReapState),
        /// Bounded retry budget is exhausted; fail closed with an explicit
        /// unconfirmed-termination error without releasing output.
        Exhausted(PostExitGroupReapState),
    }

    impl PostExitGroupReapRetries {
        /// Verus-verified implementation of [`Self::as_u8`].
        #[inline]
        pub(crate) const fn verified_as_u8(self) -> (out: u8)
            ensures
                out == self@,
                1 <= out && out <= 16,
        {
            self.as_inner().get()
        }

        /// Verus-verified implementation of [`Self::decrement`].
        #[inline]
        pub(crate) fn verified_decrement(self) -> (out: Option<Self>)
            ensures
                self@ == 1 <==> out is None,
                out matches Some(next) ==> next@ == self@ - 1 && 1 <= next@ && next@ < 16,
        {
            let prev = self.verified_as_u8() - 1;
            let nz = NonZeroU8::new(prev)?;
            Self::try_new(nz).ok()
        }
    }

    impl PostExitGroupReapState {
        /// Spec measure of remaining confirmation retries (`17` before the
        /// first retry starts, `remaining@` while confirming, `0` once exhausted).
        pub open spec fn spec_remaining_measure(self) -> nat {
            match self {
                PostExitGroupReapState::Idle => 17,
                PostExitGroupReapState::Confirming { remaining } => remaining@ as nat,
                PostExitGroupReapState::Exhausted => 0,
            }
        }

        /// Spec predicate for [`Self::is_confirming`].
        pub open spec fn spec_is_confirming(self) -> bool {
            self matches PostExitGroupReapState::Confirming { .. }
        }

        /// Spec predicate for [`Self::is_exhausted`].
        pub open spec fn spec_is_exhausted(self) -> bool {
            self == PostExitGroupReapState::Exhausted
        }

        /// Verus-verified implementation of [`Self::is_confirming`].
        #[inline]
        pub(crate) const fn verified_is_confirming(self) -> (out: bool)
            ensures
                out == self.spec_is_confirming(),
        {
            matches!(self, Self::Confirming { .. })
        }

        /// Verus-verified implementation of [`Self::is_exhausted`].
        #[inline]
        pub(crate) const fn verified_is_exhausted(self) -> (out: bool)
            ensures
                out == self.spec_is_exhausted(),
        {
            matches!(self, Self::Exhausted)
        }

        /// Verus-verified implementation of [`Self::on_group_members_remaining`].
        ///
        /// Strictly decreases `spec_remaining_measure` on every non-exhausted
        /// step, guaranteeing bounded termination after at most `17` attempts
        /// (`Idle -> Confirming(16) -> ... -> Confirming(1) -> Exhausted`).
        pub(crate) fn verified_on_group_members_remaining(self) -> (out: PostExitGroupReapStep)
            ensures
                match self {
                    PostExitGroupReapState::Idle => {
                        out matches PostExitGroupReapStep::ContinueWaiting(next)
                            && next.spec_is_confirming()
                            && next.spec_remaining_measure() == 16
                            && next.spec_remaining_measure() < self.spec_remaining_measure()
                    }
                    PostExitGroupReapState::Confirming { remaining } => {
                        if remaining@ == 1 {
                            out == PostExitGroupReapStep::Exhausted(PostExitGroupReapState::Exhausted)
                                && PostExitGroupReapState::Exhausted.spec_remaining_measure()
                                    < self.spec_remaining_measure()
                        } else {
                            out matches PostExitGroupReapStep::ContinueWaiting(next)
                                && next.spec_is_confirming()
                                && next.spec_remaining_measure() == remaining@ - 1
                                && next.spec_remaining_measure() < self.spec_remaining_measure()
                        }
                    }
                    PostExitGroupReapState::Exhausted => {
                        out == PostExitGroupReapStep::Exhausted(PostExitGroupReapState::Exhausted)
                    }
                },
        {
            match self {
                Self::Idle => PostExitGroupReapStep::ContinueWaiting(Self::Confirming {
                    remaining: PostExitGroupReapRetries::const_new::<16>(),
                }),
                Self::Confirming { remaining } => match remaining.verified_decrement() {
                    Some(next) => {
                        PostExitGroupReapStep::ContinueWaiting(Self::Confirming { remaining: next })
                    }
                    None => PostExitGroupReapStep::Exhausted(Self::Exhausted),
                },
                Self::Exhausted => PostExitGroupReapStep::Exhausted(Self::Exhausted),
            }
        }
    }

    /// Formal proof that [`PostExitGroupReapState`] is cleanly partitioned
    /// between idle, confirming, and exhausted, and that `Exhausted` is
    /// absorbing with measure `0`.
    pub proof fn lemma_post_exit_group_reap_state_partition(tracked state: &PostExitGroupReapState)
        ensures
            !(state.spec_is_confirming() && state.spec_is_exhausted()),
            state.spec_is_exhausted() <==> state.spec_remaining_measure() == 0,
            state.spec_is_confirming()
                <==> (1 <= state.spec_remaining_measure() && state.spec_remaining_measure() <= 16),
            *state == PostExitGroupReapState::Idle <==> state.spec_remaining_measure() == 17,
    {
        match state {
            PostExitGroupReapState::Confirming { remaining } => {
                vstd::prelude::use_type_invariant(remaining);
            }
            PostExitGroupReapState::Idle | PostExitGroupReapState::Exhausted => {}
        }
    }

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

impl PostExitGroupReapState {
    /// Return `true` while post-exit process-group stop confirmation is
    /// actively waiting for slow-exiting descendants within the bounded retry limit.
    #[inline]
    #[must_use]
    pub const fn is_confirming(self) -> bool {
        self.verified_is_confirming()
    }

    /// Return `true` once all bounded post-exit process-group stop confirmation
    /// attempts have been exhausted.
    #[inline]
    #[must_use]
    pub const fn is_exhausted(self) -> bool {
        self.verified_is_exhausted()
    }

    /// Advance the post-exit confirmation state after one bounded reap window
    /// still observed live process-group members.
    #[inline]
    #[must_use]
    pub fn on_group_members_remaining(self) -> PostExitGroupReapStep {
        self.verified_on_group_members_remaining()
    }
}

/// Typed outcome of one bounded process-group kill-and-reap window.
///
/// Separates slow-exiting process-group descendants ([`Self::GroupMembersRemaining`])
/// and slow leader exit ([`Self::LeaderNotReaped`]) from refused kills, probe errors,
/// and containment finalization errors ([`Self::Failed`]) so callers never rely on
/// string matching over [`ProcessError::IoFailed`].
#[derive(Debug, PartialEq, Eq)]
pub(super) enum TerminateOutcome {
    /// Process group stopped, direct leader reaped, and containment finalized.
    Confirmed(ProcessExit, ConfirmedTermination),
    /// Termination signal succeeded and probes returned no error, but live
    /// process-group members remained after one bounded reap window.
    GroupMembersRemaining,
    /// Termination signal succeeded and the process group had no live members,
    /// but the direct child could not be reaped within one bounded reap window.
    LeaderNotReaped,
    /// Signaling, probing, reaping, or containment finalization failed with an error.
    Failed(ProcessError),
}

const LIVE_GROUP_MEMBERS_REMAINED_MSG: &str =
    "live process group members remained after termination signal";
const LEADER_NOT_REAPED_MSG: &str =
    "child process did not exit within bounded reap window after termination signal";

impl TerminateOutcome {
    fn into_result(self) -> Result<(ProcessExit, ConfirmedTermination), ProcessError> {
        match self {
            Self::Confirmed(exit, witness) => Ok((exit, witness)),
            Self::GroupMembersRemaining => {
                Err(ProcessError::IoFailed(LIVE_GROUP_MEMBERS_REMAINED_MSG.to_owned()))
            }
            Self::LeaderNotReaped => Err(ProcessError::IoFailed(LEADER_NOT_REAPED_MSG.to_owned())),
            Self::Failed(err) => Err(err),
        }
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
    /// Bounded post-exit process-group stop confirmation state after a natural leader exit.
    pub(super) post_exit_group_reap: PostExitGroupReapState,
}

impl<C> ActiveChild<C> {
    pub(super) const fn running(child: C) -> Self {
        Self {
            child,
            reap_state: ChildReapState::Unreaped,
            leader_end: LeaderEnd::Unknown,
            exited_at: None,
            kill_refused: false,
            post_exit_group_reap: PostExitGroupReapState::Idle,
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
    fn terminate<Clk: ClockPort>(&mut self, clock: &Clk) -> TerminateOutcome {
        if let ChildReapState::FullyReaped(exit) = self.reap_state {
            let witness = mint_reaped_group_witness(&self.child);
            return match self.child.finalize_containment() {
                Ok(()) => TerminateOutcome::Confirmed(exit, witness),
                Err(err) => TerminateOutcome::Failed(ProcessError::IoFailed(err.to_string())),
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

    pub(super) const fn is_awaiting_post_exit_confirmation(&self) -> bool {
        match &self.lifecycle {
            ManagedLifecycle::Active(active) => matches!(active.leader_end, LeaderEnd::ByItself),
            ManagedLifecycle::Draining { .. } => true,
            ManagedLifecycle::Confirmed { .. } | ManagedLifecycle::OrphanAdopted => false,
        }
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
            let (_, witness) = active.terminate(&self.clock).into_result().inspect_err(|_| {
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
        // Attempt immediate cleanup while preserving the original stream error;
        // if cleanup needs follow-up attempts, `self.is_active()` stays `true`
        // so callers finish confirming termination without falsely claiming
        // cleanup failed when a later attempt succeeds.
        drop(self.abort());
        err
    }

    fn confirm_post_exit_termination(
        active: &mut ActiveChild<C>,
        streams: &mut StreamSlots,
        clock: &Clk,
    ) -> Result<Option<(ProcessExit, ConfirmedTermination)>, ProcessError> {
        match active.terminate(clock) {
            TerminateOutcome::Confirmed(exit, witness) => Ok(Some((exit, witness))),
            TerminateOutcome::GroupMembersRemaining => {
                match active.post_exit_group_reap.on_group_members_remaining() {
                    PostExitGroupReapStep::ContinueWaiting(next) => {
                        active.post_exit_group_reap = next;
                        Ok(None)
                    }
                    PostExitGroupReapStep::Exhausted(next) => {
                        active.post_exit_group_reap = next;
                        // Discard captured output and mark the leader end as no longer
                        // eligible for answer release so a later stop confirmation cannot
                        // resurrect output after failing closed.
                        active.leader_end = LeaderEnd::Signalled;
                        streams.clear();
                        Err(ProcessError::UnconfirmedTermination(
                            "live process group members remained after bounded post-exit termination attempts"
                                .to_owned(),
                        ))
                    }
                }
            }
            TerminateOutcome::LeaderNotReaped => {
                Err(ProcessError::IoFailed(LEADER_NOT_REAPED_MSG.to_owned()))
            }
            TerminateOutcome::Failed(err) => Err(err),
        }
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
        let Some((exit, witness)) =
            Self::confirm_post_exit_termination(active, &mut self.streams, &self.clock)?
        else {
            return Ok(None);
        };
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
            let (_, witness) = active.terminate(&self.clock).into_result().inspect_err(|_| {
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

fn finalize_confirmed_exit<C: ManagedChildPort>(
    child: &mut C,
    exit: ProcessExit,
    witness: ConfirmedTermination,
) -> TerminateOutcome {
    match child.finalize_containment() {
        Ok(()) => TerminateOutcome::Confirmed(exit, witness),
        Err(err) => TerminateOutcome::Failed(ProcessError::IoFailed(err.to_string())),
    }
}

fn reap_confirmed_leader<C: ManagedChildPort, Clk: ClockPort>(
    child: &mut C,
    reap_state: &mut ChildReapState,
    clock: &Clk,
) -> TerminateOutcome {
    for attempt in 0..BOUNDED_REAP_ATTEMPTS {
        match child.try_wait_exit() {
            Ok(Some(exit)) => {
                *reap_state = ChildReapState::FullyReaped(exit);
                let witness = mint_reaped_group_witness(child);
                return finalize_confirmed_exit(child, exit, witness);
            }
            Ok(None) => pause_reap_attempt(attempt, clock),
            Err(err) => return TerminateOutcome::Failed(ProcessError::IoFailed(err.to_string())),
        }
    }
    TerminateOutcome::LeaderNotReaped
}

fn probe_awaiting_group_absent<C: ManagedChildPort, Clk: ClockPort>(
    child: &mut C,
    exit: ProcessExit,
    attempt: usize,
    clock: &Clk,
) -> Option<TerminateOutcome> {
    match child.probe_reaped_group_absent() {
        Ok(true) => {
            let witness = mint_reaped_group_absent_witness(child);
            Some(finalize_confirmed_exit(child, exit, witness))
        }
        Ok(false) => {
            pause_reap_attempt(attempt, clock);
            None
        }
        Err(err) => Some(TerminateOutcome::Failed(ProcessError::IoFailed(err.to_string()))),
    }
}

enum ReapLoopPhase {
    GroupKillSentUnreaped,
    LeaderReapedAfterGroupKill(ProcessExit),
    LeaderReapedAwaitingGroup(ProcessExit),
}

fn reap_after_group_kill<C: ManagedChildPort, Clk: ClockPort>(
    child: &mut C,
    reap_state: &mut ChildReapState,
    clock: &Clk,
    kill_refused: &mut bool,
) -> TerminateOutcome {
    let mut phase = match *reap_state {
        ChildReapState::Unreaped | ChildReapState::GroupKillSentUnreaped => {
            if let Err(err) = kill_group(child, kill_refused) {
                return TerminateOutcome::Failed(err);
            }
            *reap_state = ChildReapState::GroupKillSentUnreaped;
            ReapLoopPhase::GroupKillSentUnreaped
        }
        ChildReapState::LeaderReapedUnkilled(exit)
        | ChildReapState::LeaderReapedAfterGroupKill(exit) => {
            if let Err(err) = kill_group(child, kill_refused) {
                return TerminateOutcome::Failed(err);
            }
            *reap_state = ChildReapState::LeaderReapedAfterGroupKill(exit);
            ReapLoopPhase::LeaderReapedAfterGroupKill(exit)
        }
        ChildReapState::LeaderReapedAwaitingGroup(exit) | ChildReapState::FullyReaped(exit) => {
            ReapLoopPhase::LeaderReapedAwaitingGroup(exit)
        }
    };
    for attempt in 0..BOUNDED_REAP_ATTEMPTS {
        let awaiting_exit = match phase {
            ReapLoopPhase::LeaderReapedAfterGroupKill(exit) => match child.probe_group_stopped() {
                Ok(GroupProbeStatus::NoLiveMembers) => {
                    *reap_state = ChildReapState::FullyReaped(exit);
                    let witness = mint_reaped_group_witness(child);
                    return finalize_confirmed_exit(child, exit, witness);
                }
                Ok(GroupProbeStatus::LiveMembersRemain) => {
                    pause_reap_attempt(attempt, clock);
                    continue;
                }
                Ok(GroupProbeStatus::RestrictedVisibility) => {
                    *reap_state = ChildReapState::LeaderReapedAwaitingGroup(exit);
                    phase = ReapLoopPhase::LeaderReapedAwaitingGroup(exit);
                    exit
                }
                Err(err) => {
                    return TerminateOutcome::Failed(ProcessError::IoFailed(err.to_string()));
                }
            },
            ReapLoopPhase::GroupKillSentUnreaped => match child.probe_group_stopped() {
                Ok(GroupProbeStatus::NoLiveMembers) => {
                    return reap_confirmed_leader(child, reap_state, clock);
                }
                Ok(GroupProbeStatus::LiveMembersRemain) => {
                    pause_reap_attempt(attempt, clock);
                    continue;
                }
                Ok(GroupProbeStatus::RestrictedVisibility) => match child.try_wait_exit() {
                    Ok(Some(exit)) => {
                        *reap_state = ChildReapState::LeaderReapedAwaitingGroup(exit);
                        phase = ReapLoopPhase::LeaderReapedAwaitingGroup(exit);
                        exit
                    }
                    Ok(None) => {
                        pause_reap_attempt(attempt, clock);
                        continue;
                    }
                    Err(err) => {
                        return TerminateOutcome::Failed(ProcessError::IoFailed(err.to_string()));
                    }
                },
                Err(err) => {
                    return TerminateOutcome::Failed(ProcessError::IoFailed(err.to_string()));
                }
            },
            ReapLoopPhase::LeaderReapedAwaitingGroup(exit) => exit,
        };
        if let Some(outcome) = probe_awaiting_group_absent(child, awaiting_exit, attempt, clock) {
            return outcome;
        }
    }
    TerminateOutcome::GroupMembersRemaining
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
            if !managed.is_active() || matches!(err, ProcessError::UnconfirmedTermination(_)) {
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
    reap_after_group_kill(child, &mut state, clock, &mut false).into_result()?;
    Ok(())
}

#[cfg(test)]
#[path = "../../tests/unit/runner_lifecycle.rs"]
mod tests;

#[cfg(test)]
#[path = "../../tests/property/runner_lifecycle.rs"]
mod proptests;
