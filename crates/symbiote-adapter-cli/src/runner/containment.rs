//! Process containment, termination proof, output, and error models.

use core::fmt;

use super::ports::BoxedSpawnedProcess;
use super::run_end::RunStopped;
use super::types::{CliTimeoutSecs, ProcessExit};

/// Closed classification recording how child process standard input completed.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum StdinDeliveryState {
    /// No standard input payload was configured for the child process.
    #[verin(wire = "not_provided")]
    NotProvided,
    /// All configured standard input bytes were written and the pipe closed cleanly.
    #[verin(wire = "delivered")]
    Delivered,
    /// Child process closed its standard input pipe early (`BrokenPipe`) before
    /// reading every byte while still completing with an exit outcome.
    #[verin(wire = "child_exited_early")]
    ChildExitedEarly,
}

impl Default for StdinDeliveryState {
    #[inline]
    fn default() -> Self {
        Self::NotProvided
    }
}

/// Closed classification stating the OS process-tree containment tier enforced
/// for a spawned child process.
///
/// Distinguishes unbreakable full-tree containment (such as Linux delegated
/// cgroup v2 `cgroup.kill` + `cgroup.procs` confirmation, which terminates
/// descendants even after `setsid()`) from POSIX process-group isolation
/// (`setpgid` / `kill(-pgid, SIGKILL)`), which cannot reach descendants that
/// invoke `setsid()`.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ContainmentTier {
    /// OS-level full process-tree containment guarantees termination of every
    /// descendant, including processes that invoke `setsid()`.
    #[verin(wire = "full_containment")]
    FullContainment,
    /// POSIX process-group isolation only; terminates same-group descendants
    /// but cannot prevent or reach descendants that escape via `setsid()`.
    #[verin(wire = "process_group_only")]
    ProcessGroupOnly,
}

impl Default for ContainmentTier {
    #[inline]
    fn default() -> Self {
        Self::ProcessGroupOnly
    }
}

/// Closed observation recording whether descendants that invoke `setsid()` were
/// contained, remained unverified under process-group-only isolation, or were
/// observed escaping.
///
/// [`ContainmentTier::ProcessGroupOnly`] can never legally pair with
/// [`Self::Contained`]; callers must fail closed to
/// [`Self::UnverifiedProcessGroupOnly`] or [`Self::EscapeDetected`].
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SessionEscapeStatus {
    /// Full-tree containment confirmed zero surviving descendants, including
    /// any process that called `setsid()`.
    #[verin(wire = "contained")]
    Contained,
    /// Termination ran under [`ContainmentTier::ProcessGroupOnly`], where
    /// `setsid()` descendants cannot be reliably observed or terminated without
    /// racy PID-walking heuristics.
    #[verin(wire = "unverified_process_group_only")]
    UnverifiedProcessGroupOnly,
    /// A `setsid()`-escaping descendant was explicitly observed surviving
    /// process-group-only termination.
    #[verin(wire = "escape_detected")]
    EscapeDetected,
}

impl Default for SessionEscapeStatus {
    #[inline]
    fn default() -> Self {
        Self::UnverifiedProcessGroupOnly
    }
}

/// Closed classification of the mechanical proof basis that confirmed a child
/// process and its managed process subtree or process group are no longer
/// running.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum TerminationProofBasis {
    /// Linux delegated cgroup v2 `cgroup.kill` ran, `<leaf>/cgroup.procs` was
    /// confirmed empty, the leaf directory was removed, and the leader was
    /// reaped.
    #[verin(wire = "cgroup_v2_empty")]
    CgroupV2Empty,
    /// Direct child leader was reaped while process-group inspection confirmed
    /// zero live members remained.
    #[verin(wire = "leader_and_group_reaped")]
    LeaderAndGroupReaped,
    /// Direct child leader was reaped under restricted process visibility and
    /// a post-reap absence probe confirmed the process group is gone.
    #[verin(wire = "leader_reaped_group_absent")]
    LeaderReapedGroupAbsent,
    /// Background worker thread exited with no retained unconfirmed child handle.
    #[verin(wire = "threaded_worker_exited")]
    ThreadedWorkerExited,
    /// A [`super::SpawnedProcess`] handle returned completed [`ProcessOutput`] via
    /// [`super::SpawnedProcess::try_wait`].
    #[verin(wire = "output_reaped")]
    OutputReaped,
}

verin::verus! {
    impl StdinDeliveryState {
        /// Spec predicate for [`Self::is_complete`].
        pub open spec fn spec_is_complete(self) -> bool {
            self == StdinDeliveryState::NotProvided || self == StdinDeliveryState::Delivered
        }

        /// Spec predicate for [`Self::was_interrupted_by_early_exit`].
        pub open spec fn spec_was_interrupted_by_early_exit(self) -> bool {
            self == StdinDeliveryState::ChildExitedEarly
        }

        /// Spec predicate for [`Self::had_payload`].
        pub open spec fn spec_had_payload(self) -> bool {
            self != StdinDeliveryState::NotProvided
        }

        /// Return `true` when standard input either had no payload or finished
        /// writing without hitting an early-exit broken pipe.
        #[inline]
        #[must_use]
        pub const fn is_complete(self) -> (out: bool)
            ensures
                out == self.spec_is_complete(),
        {
            matches!(self, Self::NotProvided | Self::Delivered)
        }

        /// Return `true` if and only if the child exited early before reading
        /// all standard input bytes (`BrokenPipe`).
        #[inline]
        #[must_use]
        pub const fn was_interrupted_by_early_exit(self) -> (out: bool)
            ensures
                out == self.spec_was_interrupted_by_early_exit(),
        {
            matches!(self, Self::ChildExitedEarly)
        }

        /// Return `true` when non-empty standard input bytes were provided.
        #[inline]
        #[must_use]
        pub const fn had_payload(self) -> (out: bool)
            ensures
                out == self.spec_had_payload(),
        {
            !matches!(self, Self::NotProvided)
        }
    }

    /// Formal proof that [`StdinDeliveryState::is_complete`] and
    /// [`StdinDeliveryState::was_interrupted_by_early_exit`] partition all
    /// states cleanly and that early exit implies a payload was provided.
    pub proof fn lemma_stdin_delivery_partition(state: StdinDeliveryState)
        ensures
            state.spec_is_complete() != state.spec_was_interrupted_by_early_exit(),
            state.spec_was_interrupted_by_early_exit() ==> state.spec_had_payload(),
    {
    }

    impl ContainmentTier {
        /// Spec predicate for [`Self::guarantees_full_tree_containment`].
        pub open spec fn spec_guarantees_full_tree_containment(self) -> bool {
            self == ContainmentTier::FullContainment
        }

        /// Spec predicate for [`Self::is_process_group_only`].
        pub open spec fn spec_is_process_group_only(self) -> bool {
            self == ContainmentTier::ProcessGroupOnly
        }

        /// Return `true` if and only if OS-level full process-tree containment
        /// guarantees termination of descendants even after `setsid()`.
        #[inline]
        #[must_use]
        pub const fn guarantees_full_tree_containment(self) -> (out: bool)
            ensures
                out == self.spec_guarantees_full_tree_containment(),
        {
            matches!(self, Self::FullContainment)
        }

        /// Return `true` if and only if containment is limited to POSIX
        /// process-group isolation and cannot guarantee `setsid()` containment.
        #[inline]
        #[must_use]
        pub const fn is_process_group_only(self) -> (out: bool)
            ensures
                out == self.spec_is_process_group_only(),
        {
            matches!(self, Self::ProcessGroupOnly)
        }

        /// Spec predicate stating whether `self` legally permits `status`.
        ///
        /// [`Self::FullContainment`] requires [`SessionEscapeStatus::Contained`],
        /// while [`Self::ProcessGroupOnly`] forbids [`SessionEscapeStatus::Contained`]
        /// and permits only [`SessionEscapeStatus::UnverifiedProcessGroupOnly`] or
        /// [`SessionEscapeStatus::EscapeDetected`].
        pub open spec fn spec_permits_escape_status(self, status: SessionEscapeStatus) -> bool {
            match self {
                ContainmentTier::FullContainment => status == SessionEscapeStatus::Contained,
                ContainmentTier::ProcessGroupOnly => status != SessionEscapeStatus::Contained,
            }
        }

        /// Return `true` if and only if `self` legally permits `status`.
        #[inline]
        #[must_use]
        pub const fn permits_escape_status(self, status: SessionEscapeStatus) -> (out: bool)
            ensures
                out == self.spec_permits_escape_status(status),
        {
            match self {
                Self::FullContainment => matches!(status, SessionEscapeStatus::Contained),
                Self::ProcessGroupOnly => !matches!(status, SessionEscapeStatus::Contained),
            }
        }

        /// Fail-closed normalization pairing a declared [`ContainmentTier`]
        /// with an observed [`SessionEscapeStatus`].
        ///
        /// Guarantees that [`Self::ProcessGroupOnly`] never claims
        /// [`SessionEscapeStatus::Contained`] and that any observed
        /// [`SessionEscapeStatus::EscapeDetected`] downgrades the effective
        /// containment tier to [`Self::ProcessGroupOnly`].
        #[inline]
        #[must_use]
        pub const fn resolve_escape_status(
            self,
            observed: SessionEscapeStatus,
        ) -> (out: (ContainmentTier, SessionEscapeStatus))
            ensures
                out.0.spec_permits_escape_status(out.1),
                self == ContainmentTier::ProcessGroupOnly ==> (
                    out.0 == ContainmentTier::ProcessGroupOnly
                        && out.1 != SessionEscapeStatus::Contained
                ),
                observed == SessionEscapeStatus::EscapeDetected ==> (
                    out.0 == ContainmentTier::ProcessGroupOnly
                        && out.1 == SessionEscapeStatus::EscapeDetected
                ),
                (self == ContainmentTier::FullContainment
                    && observed == SessionEscapeStatus::Contained) ==> (
                    out.0 == ContainmentTier::FullContainment
                        && out.1 == SessionEscapeStatus::Contained
                ),
        {
            match (self, observed) {
                (Self::FullContainment, SessionEscapeStatus::Contained) => {
                    (Self::FullContainment, SessionEscapeStatus::Contained)
                }
                (Self::FullContainment, SessionEscapeStatus::UnverifiedProcessGroupOnly)
                | (
                    Self::ProcessGroupOnly,
                    SessionEscapeStatus::Contained
                    | SessionEscapeStatus::UnverifiedProcessGroupOnly,
                ) => (Self::ProcessGroupOnly, SessionEscapeStatus::UnverifiedProcessGroupOnly),
                (Self::FullContainment | Self::ProcessGroupOnly, SessionEscapeStatus::EscapeDetected) => {
                    (Self::ProcessGroupOnly, SessionEscapeStatus::EscapeDetected)
                }
            }
        }
    }

    impl SessionEscapeStatus {
        /// Spec predicate for [`Self::is_contained`].
        pub open spec fn spec_is_contained(self) -> bool {
            self == SessionEscapeStatus::Contained
        }

        /// Spec predicate for [`Self::is_unverified`].
        pub open spec fn spec_is_unverified(self) -> bool {
            self == SessionEscapeStatus::UnverifiedProcessGroupOnly
        }

        /// Spec predicate for [`Self::is_escape_detected`].
        pub open spec fn spec_is_escape_detected(self) -> bool {
            self == SessionEscapeStatus::EscapeDetected
        }

        /// Return `true` if and only if full-tree containment proved zero
        /// surviving descendants, including `setsid()` children.
        #[inline]
        #[must_use]
        pub const fn is_contained(self) -> (out: bool)
            ensures
                out == self.spec_is_contained(),
        {
            matches!(self, Self::Contained)
        }

        /// Return `true` if and only if termination ran under process-group-only
        /// isolation where `setsid()` descendants cannot be reliably verified.
        #[inline]
        #[must_use]
        pub const fn is_unverified(self) -> (out: bool)
            ensures
                out == self.spec_is_unverified(),
        {
            matches!(self, Self::UnverifiedProcessGroupOnly)
        }

        /// Return `true` if and only if a `setsid()`-escaping descendant was
        /// explicitly observed surviving process-group termination.
        #[inline]
        #[must_use]
        pub const fn is_escape_detected(self) -> (out: bool)
            ensures
                out == self.spec_is_escape_detected(),
        {
            matches!(self, Self::EscapeDetected)
        }
    }

    /// Formal proof that [`ContainmentTier::FullContainment`] and
    /// [`ContainmentTier::ProcessGroupOnly`] cleanly partition all containment
    /// tiers and that [`ContainmentTier::ProcessGroupOnly`] never claims
    /// guaranteed full-tree containment.
    pub proof fn lemma_containment_tier_partition(tier: ContainmentTier)
        ensures
            tier.spec_guarantees_full_tree_containment() != tier.spec_is_process_group_only(),
            ContainmentTier::FullContainment.spec_guarantees_full_tree_containment(),
            !ContainmentTier::ProcessGroupOnly.spec_guarantees_full_tree_containment(),
    {
    }

    /// Formal proof that [`SessionEscapeStatus`] predicates partition all three
    /// variants into mutually exclusive, exhaustive states.
    pub proof fn lemma_session_escape_status_partition(status: SessionEscapeStatus)
        ensures
            status.spec_is_contained() || status.spec_is_unverified() || status.spec_is_escape_detected(),
            !(status.spec_is_contained() && status.spec_is_unverified()),
            !(status.spec_is_contained() && status.spec_is_escape_detected()),
            !(status.spec_is_unverified() && status.spec_is_escape_detected()),
    {
    }

    /// Formal proof that [`ContainmentTier::ProcessGroupOnly`] never permits
    /// [`SessionEscapeStatus::Contained`] and must fail closed as
    /// [`SessionEscapeStatus::UnverifiedProcessGroupOnly`] or
    /// [`SessionEscapeStatus::EscapeDetected`].
    pub proof fn lemma_process_group_only_never_contained(status: SessionEscapeStatus)
        ensures
            ContainmentTier::ProcessGroupOnly.spec_permits_escape_status(status)
                ==> !status.spec_is_contained(),
            !ContainmentTier::ProcessGroupOnly
                .spec_permits_escape_status(SessionEscapeStatus::Contained),
            ContainmentTier::ProcessGroupOnly
                .spec_permits_escape_status(SessionEscapeStatus::UnverifiedProcessGroupOnly),
            ContainmentTier::ProcessGroupOnly
                .spec_permits_escape_status(SessionEscapeStatus::EscapeDetected),
            ContainmentTier::FullContainment
                .spec_permits_escape_status(SessionEscapeStatus::Contained),
    {
    }

    impl TerminationProofBasis {
        /// Spec predicate for [`Self::is_os_group_proof`].
        pub open spec fn spec_is_os_group_proof(self) -> bool {
            self == TerminationProofBasis::CgroupV2Empty
                || self == TerminationProofBasis::LeaderAndGroupReaped
                || self == TerminationProofBasis::LeaderReapedGroupAbsent
        }

        /// Spec predicate for [`Self::is_full_tree_containment_proof`].
        pub open spec fn spec_is_full_tree_containment_proof(self) -> bool {
            self == TerminationProofBasis::CgroupV2Empty
        }

        /// Return `true` when termination was proved at the OS process-group or
        /// delegated cgroup v2 boundary rather than only via a threaded or
        /// synthetic wrapper.
        #[inline]
        #[must_use]
        pub const fn is_os_group_proof(self) -> (out: bool)
            ensures
                out == self.spec_is_os_group_proof(),
        {
            matches!(
                self,
                Self::CgroupV2Empty | Self::LeaderAndGroupReaped | Self::LeaderReapedGroupAbsent
            )
        }

        /// Return `true` if and only if termination was proved by an empty
        /// Linux delegated cgroup v2 leaf (`cgroup.kill` + empty `cgroup.procs`).
        #[inline]
        #[must_use]
        pub const fn is_full_tree_containment_proof(self) -> (out: bool)
            ensures
                out == self.spec_is_full_tree_containment_proof(),
        {
            matches!(self, Self::CgroupV2Empty)
        }
    }

    /// Sealed witness proving a child process and its managed containment scope
    /// reached confirmed termination.
    ///
    /// Fields are private and constructors are crate-sealed so no caller can
    /// fabricate a confirmed stop outcome without executing a verified reap or
    /// termination-confirmation path. A Verus type invariant enforces that
    /// [`ContainmentTier::ProcessGroupOnly`] can never carry
    /// [`SessionEscapeStatus::Contained`].
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub struct ConfirmedTermination {
        basis: TerminationProofBasis,
        containment_tier: ContainmentTier,
        escape_status: SessionEscapeStatus,
    }

    impl ConfirmedTermination {
        #[verifier::type_invariant]
        closed spec fn inv(self) -> bool {
            self.containment_tier.spec_permits_escape_status(self.escape_status)
                && (self.basis == TerminationProofBasis::CgroupV2Empty
                    ==> self.containment_tier == ContainmentTier::FullContainment)
        }

        /// Spec accessor for the proof basis recorded inside this witness.
        pub closed spec fn spec_basis(self) -> TerminationProofBasis {
            self.basis
        }

        /// Spec accessor for the [`ContainmentTier`] recorded inside this witness.
        pub closed spec fn spec_containment_tier(self) -> ContainmentTier {
            self.containment_tier
        }

        /// Spec accessor for the [`SessionEscapeStatus`] recorded inside this witness.
        pub closed spec fn spec_escape_status(self) -> SessionEscapeStatus {
            self.escape_status
        }

        /// Mint a witness after Linux delegated cgroup v2 `cgroup.kill`, empty
        /// `cgroup.procs` confirmation, leaf removal, and leader reaping all
        /// succeeded.
        #[inline]
        #[must_use]
        pub(crate) const fn from_cgroup_v2_reaped() -> (out: Self)
            ensures
                out.spec_basis() == TerminationProofBasis::CgroupV2Empty,
                out.spec_basis().spec_is_os_group_proof(),
                out.spec_basis().spec_is_full_tree_containment_proof(),
                out.spec_containment_tier() == ContainmentTier::FullContainment,
                out.spec_escape_status() == SessionEscapeStatus::Contained,
        {
            Self {
                basis: TerminationProofBasis::CgroupV2Empty,
                containment_tier: ContainmentTier::FullContainment,
                escape_status: SessionEscapeStatus::Contained,
            }
        }

        /// Mint a witness after both containment stop confirmation and leader
        /// reaping succeeded, normalizing `(tier, observed)` fail-closed so
        /// [`ContainmentTier::ProcessGroupOnly`] never claims
        /// [`SessionEscapeStatus::Contained`].
        #[inline]
        #[must_use]
        pub(crate) const fn from_reaped_group(
            tier: ContainmentTier,
            observed: SessionEscapeStatus,
        ) -> (out: Self)
            ensures
                out.spec_basis().spec_is_os_group_proof(),
                out.spec_containment_tier().spec_permits_escape_status(out.spec_escape_status()),
                tier == ContainmentTier::ProcessGroupOnly ==> (
                    out.spec_basis() == TerminationProofBasis::LeaderAndGroupReaped
                        && out.spec_containment_tier() == ContainmentTier::ProcessGroupOnly
                        && !out.spec_escape_status().spec_is_contained()
                ),
                (tier == ContainmentTier::FullContainment
                    && observed == SessionEscapeStatus::Contained) ==> (
                    out.spec_basis() == TerminationProofBasis::CgroupV2Empty
                        && out.spec_containment_tier() == ContainmentTier::FullContainment
                        && out.spec_escape_status() == SessionEscapeStatus::Contained
                ),
        {
            let (effective_tier, effective_escape) = tier.resolve_escape_status(observed);
            match effective_tier {
                ContainmentTier::FullContainment => Self {
                    basis: TerminationProofBasis::CgroupV2Empty,
                    containment_tier: effective_tier,
                    escape_status: effective_escape,
                },
                ContainmentTier::ProcessGroupOnly => Self {
                    basis: TerminationProofBasis::LeaderAndGroupReaped,
                    containment_tier: effective_tier,
                    escape_status: effective_escape,
                },
            }
        }

        /// Mint a witness after leader reaping and post-reap group-absence
        /// confirmation succeeded under restricted process visibility,
        /// failing closed on `(tier, observed)`.
        #[inline]
        #[must_use]
        pub(crate) const fn from_reaped_group_absent(
            tier: ContainmentTier,
            observed: SessionEscapeStatus,
        ) -> (out: Self)
            ensures
                out.spec_basis() == TerminationProofBasis::LeaderReapedGroupAbsent,
                out.spec_basis().spec_is_os_group_proof(),
                out.spec_containment_tier().spec_permits_escape_status(out.spec_escape_status()),
                tier == ContainmentTier::ProcessGroupOnly ==> (
                    out.spec_containment_tier() == ContainmentTier::ProcessGroupOnly
                        && !out.spec_escape_status().spec_is_contained()
                ),
        {
            let (effective_tier, effective_escape) = tier.resolve_escape_status(observed);
            Self {
                basis: TerminationProofBasis::LeaderReapedGroupAbsent,
                containment_tier: effective_tier,
                escape_status: effective_escape,
            }
        }

        /// Mint a witness after a runner call on a background thread, which left nothing
        /// running or was skipped.
        #[inline]
        #[must_use]
        pub(crate) const fn from_threaded_worker_exit(_stopped: RunStopped) -> (out: Self)
            ensures
                out.spec_basis() == TerminationProofBasis::ThreadedWorkerExited,
                !out.spec_basis().spec_is_os_group_proof(),
                out.spec_containment_tier() == ContainmentTier::ProcessGroupOnly,
                out.spec_escape_status() == SessionEscapeStatus::UnverifiedProcessGroupOnly,
        {
            Self {
                basis: TerminationProofBasis::ThreadedWorkerExited,
                containment_tier: ContainmentTier::ProcessGroupOnly,
                escape_status: SessionEscapeStatus::UnverifiedProcessGroupOnly,
            }
        }

        /// Mint a witness when a [`SpawnedProcess`] handle returned completed
        /// [`ProcessOutput`] carrying `tier` from [`SpawnedProcess::try_wait`].
        #[inline]
        #[must_use]
        pub(crate) const fn from_output_reaped(tier: ContainmentTier) -> (out: Self)
            ensures
                out.spec_basis() == TerminationProofBasis::OutputReaped,
                !out.spec_basis().spec_is_os_group_proof(),
                out.spec_containment_tier() == tier,
                out.spec_containment_tier().spec_permits_escape_status(out.spec_escape_status()),
        {
            let escape_status = match tier {
                ContainmentTier::FullContainment => SessionEscapeStatus::Contained,
                ContainmentTier::ProcessGroupOnly => {
                    SessionEscapeStatus::UnverifiedProcessGroupOnly
                }
            };
            Self { basis: TerminationProofBasis::OutputReaped, containment_tier: tier, escape_status }
        }

        /// Return the mechanical [`TerminationProofBasis`] that minted this witness.
        #[inline]
        #[must_use]
        pub const fn basis(self) -> (out: TerminationProofBasis)
            ensures
                out == self.spec_basis(),
        {
            self.basis
        }

        /// Return the [`ContainmentTier`] established by this witness.
        #[inline]
        #[must_use]
        pub fn containment_tier(self) -> (out: ContainmentTier)
            ensures
                out == self.spec_containment_tier(),
                out.spec_permits_escape_status(self.spec_escape_status()),
        {
            proof {
                vstd::prelude::use_type_invariant(&self);
            }
            self.containment_tier
        }

        /// Return the [`SessionEscapeStatus`] established by this witness.
        #[inline]
        #[must_use]
        pub fn escape_status(self) -> (out: SessionEscapeStatus)
            ensures
                out == self.spec_escape_status(),
                self.spec_containment_tier().spec_permits_escape_status(out),
                self.spec_containment_tier() == ContainmentTier::ProcessGroupOnly
                    ==> !out.spec_is_contained(),
        {
            proof {
                vstd::prelude::use_type_invariant(&self);
            }
            self.escape_status
        }

        /// Return `true` when this witness was minted by an OS cgroup v2 or
        /// process-group reaping or post-reap absence proof.
        #[inline]
        #[must_use]
        pub const fn is_os_group_confirmed(self) -> (out: bool)
            ensures
                out == self.spec_basis().spec_is_os_group_proof(),
        {
            self.basis.is_os_group_proof()
        }

        /// Return `true` if and only if this witness guarantees full-tree
        /// containment (including `setsid()` descendants).
        #[inline]
        #[must_use]
        pub fn guarantees_full_tree_containment(self) -> (out: bool)
            ensures
                out == self.spec_containment_tier().spec_guarantees_full_tree_containment(),
                out <==> self.spec_escape_status().spec_is_contained(),
        {
            proof {
                vstd::prelude::use_type_invariant(&self);
            }
            self.containment_tier.guarantees_full_tree_containment()
        }
    }

    /// Formal proof that OS containment proof bases are classified as
    /// OS-confirmed while threaded and synthetic output bases are not, and
    /// only [`TerminationProofBasis::CgroupV2Empty`] proves full-tree
    /// containment.
    pub proof fn lemma_os_group_witnesses_are_confirmed()
        ensures
            TerminationProofBasis::CgroupV2Empty.spec_is_os_group_proof(),
            TerminationProofBasis::CgroupV2Empty.spec_is_full_tree_containment_proof(),
            TerminationProofBasis::LeaderAndGroupReaped.spec_is_os_group_proof(),
            !TerminationProofBasis::LeaderAndGroupReaped.spec_is_full_tree_containment_proof(),
            TerminationProofBasis::LeaderReapedGroupAbsent.spec_is_os_group_proof(),
            !TerminationProofBasis::LeaderReapedGroupAbsent.spec_is_full_tree_containment_proof(),
            !TerminationProofBasis::ThreadedWorkerExited.spec_is_os_group_proof(),
            !TerminationProofBasis::ThreadedWorkerExited.spec_is_full_tree_containment_proof(),
            !TerminationProofBasis::OutputReaped.spec_is_os_group_proof(),
            !TerminationProofBasis::OutputReaped.spec_is_full_tree_containment_proof(),
    {
    }

    /// Formal proof that every [`ConfirmedTermination`] witness satisfies the
    /// containment-honesty invariant: [`ContainmentTier::ProcessGroupOnly`]
    /// never carries [`SessionEscapeStatus::Contained`], and
    /// [`SessionEscapeStatus::Contained`] implies
    /// [`ContainmentTier::FullContainment`].
    pub proof fn lemma_confirmed_termination_honesty(tracked witness: &ConfirmedTermination)
        ensures
            witness.spec_containment_tier().spec_permits_escape_status(witness.spec_escape_status()),
            witness.spec_containment_tier().spec_is_process_group_only()
                ==> !witness.spec_escape_status().spec_is_contained(),
            witness.spec_escape_status().spec_is_contained()
                ==> witness.spec_containment_tier().spec_guarantees_full_tree_containment(),
            witness.spec_basis().spec_is_full_tree_containment_proof()
                ==> witness.spec_containment_tier().spec_guarantees_full_tree_containment(),
    {
        vstd::prelude::use_type_invariant(witness);
    }
}

/// Captured termination status, stdin delivery classification, containment
/// tier, and UTF-8 output streams from a completed child process.
///
/// The recorded [`ContainmentTier`] is crate-sealed so external callers cannot
/// forge [`ContainmentTier::FullContainment`] without completing through a
/// verified process-control confirmation path:
///
/// ```compile_fail
/// use symbiote_adapter_cli::{ContainmentTier, ProcessExit, ProcessOutput};
///
/// let _forged = ProcessOutput::new(ProcessExit::SUCCESS, "", "")
///     .with_containment_tier(ContainmentTier::FullContainment);
/// ```
///
/// ```compile_fail
/// use symbiote_adapter_cli::{ContainmentTier, ProcessExit, ProcessOutput};
///
/// let mut out = ProcessOutput::new(ProcessExit::SUCCESS, "", "");
/// out.containment_tier = ContainmentTier::FullContainment;
/// ```
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessOutput {
    /// Structured process exit outcome (bounded [`super::ExitCode`] or signal termination).
    pub exit: ProcessExit,
    /// Captured standard output decoded lossily to UTF-8.
    pub stdout: String,
    /// Captured standard error decoded lossily to UTF-8.
    pub stderr: String,
    /// Closed classification recording how standard input bytes completed.
    pub stdin_delivery: StdinDeliveryState,
    /// Closed classification recording the OS process-tree containment tier
    /// enforced for this process invocation.
    containment_tier: ContainmentTier,
}

impl ProcessOutput {
    /// Construct a [`ProcessOutput`] with [`StdinDeliveryState::NotProvided`]
    /// and fail-closed [`ContainmentTier::ProcessGroupOnly`].
    #[inline]
    #[must_use]
    pub fn new(exit: ProcessExit, stdout: impl Into<String>, stderr: impl Into<String>) -> Self {
        Self {
            exit,
            stdout: stdout.into(),
            stderr: stderr.into(),
            stdin_delivery: StdinDeliveryState::NotProvided,
            containment_tier: ContainmentTier::ProcessGroupOnly,
        }
    }

    /// Return the verified [`ContainmentTier`] recorded for this completed
    /// process invocation.
    #[inline]
    #[must_use]
    pub const fn containment_tier(&self) -> ContainmentTier {
        self.containment_tier
    }

    /// Override the recorded [`StdinDeliveryState`] on this [`ProcessOutput`].
    #[inline]
    #[must_use]
    pub const fn with_stdin_delivery(mut self, stdin_delivery: StdinDeliveryState) -> Self {
        self.stdin_delivery = stdin_delivery;
        self
    }

    /// Override the recorded [`ContainmentTier`] on this [`ProcessOutput`].
    ///
    /// Crate-sealed so only verified process-control confirmation paths can
    /// stamp [`ContainmentTier::FullContainment`].
    #[inline]
    #[must_use]
    pub(crate) const fn with_containment_tier(mut self, containment_tier: ContainmentTier) -> Self {
        self.containment_tier = containment_tier;
        self
    }
}

/// Typed error returned when [`super::ProcessRunner::run`] cannot complete an invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProcessError {
    /// Spawning the executable failed.
    SpawnFailed {
        /// Executable program name attempted.
        program: String,
        /// Diagnostic failure detail.
        detail: String,
    },
    /// Nothing was started, because too many earlier runs can't be confirmed as stopped. It can be
    /// tried again when some of them have ended.
    TooManyOrphans,
    /// Writing to standard input or waiting for output failed.
    IoFailed(String),
    /// Child process exceeded its bounded wall-clock timeout and was terminated.
    TimedOut {
        /// Enforced wall-clock timeout bound.
        timeout: CliTimeoutSecs,
    },
    /// Child process termination could not be confirmed after bounded cleanup
    /// retries; callers must retain scheduler capacity until stop is confirmed.
    UnconfirmedTermination(String),
    /// The process ended, but nobody knows whether all of its output was read. So what was read is
    /// no answer.
    IncompleteOutput(String),
    /// Scripted [`super::FakeProcessRunner`] had no queued outcome for the invocation.
    NoScriptedResponse,
    /// The runner panicked during the invocation, so its child process may still run.
    RunnerPanicked,
}

impl fmt::Display for ProcessError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SpawnFailed { program, detail } => {
                write!(f, "failed to spawn `{program}`: {detail}")
            }
            Self::IoFailed(detail) => write!(f, "process stream I/O failed: {detail}"),
            Self::TimedOut { timeout } => {
                write!(f, "process exceeded wall-clock timeout of {}s", timeout.as_u16())
            }
            Self::UnconfirmedTermination(detail) => {
                write!(f, "unconfirmed process termination: {detail}")
            }
            Self::TooManyOrphans => write!(
                f,
                "no process was started: too many earlier ones can't be confirmed as stopped"
            ),
            Self::IncompleteOutput(detail) => write!(f, "process output is incomplete: {detail}"),
            Self::NoScriptedResponse => write!(f, "no scripted process response remaining"),
            Self::RunnerPanicked => {
                write!(f, "process runner panicked; its process may still run")
            }
        }
    }
}

impl core::error::Error for ProcessError {}

/// Execution failure separating confirmed terminal errors from unconfirmed
/// terminations that may carry a still-live child handle.
#[derive(Debug)]
pub enum ProcessFailure {
    /// Execution failed with confirmed termination and no live child handle.
    Terminal(ProcessError),
    /// Termination remains unconfirmed; callers must retain capacity until any
    /// attached stop handle confirms termination.
    Unconfirmed {
        /// Structured process execution error.
        error: ProcessError,
        /// Still-live child handle retained atomically alongside `error` when
        /// termination remains unconfirmed.
        stop_handle: Option<BoxedSpawnedProcess>,
    },
}

impl ProcessFailure {
    /// Wrap a [`ProcessError`] with no retained unconfirmed stop handle.
    ///
    /// An error that leaves open whether the process still runs maps to
    /// [`Self::Unconfirmed`] with `stop_handle: None`; all others to [`Self::Terminal`].
    #[inline]
    #[must_use]
    pub fn from_error(error: ProcessError) -> Self {
        if error.confirms_stop() {
            Self::Terminal(error)
        } else {
            Self::Unconfirmed { error, stop_handle: None }
        }
    }

    /// Wrap a [`ProcessError`] together with its still-live child handle.
    #[inline]
    #[must_use]
    pub const fn with_unconfirmed_stop(error: ProcessError, handle: BoxedSpawnedProcess) -> Self {
        Self::Unconfirmed { error, stop_handle: Some(handle) }
    }
}
