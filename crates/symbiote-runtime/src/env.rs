//! Port 5 (`RuntimeEnv`) contract and pure deterministic `DeterministicEnv`.

use core::fmt;
use std::collections::BTreeMap;

use symbiote_event_log::{DiagnosticTimestamp, EventId, LocalSeq, ProducerId};
use symbiote_kernel::{
    ExecutionView, Fact, INITIAL_REVISION_ID, JobId, ROOT_SCOPE_ID, RevisionId, ScopeInstanceId,
};

/// Typed exhaustion error returned when [`RuntimeEnv`] cannot allocate another bounded identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnvError {
    /// Per-producer [`LocalSeq`] range (`1..=i64::MAX`) is exhausted for this producer.
    EventSeqExhausted(ProducerId),
    /// [`JobId`] range (`1..=i64::MAX`) is exhausted.
    JobIdExhausted,
    /// [`ScopeInstanceId`] range (`1..=i64::MAX`) is exhausted.
    ScopeIdExhausted,
    /// [`RevisionId`] range (`1..=i64::MAX`) is exhausted.
    RevisionIdExhausted,
}

impl fmt::Display for EnvError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EventSeqExhausted(producer) => {
                write!(f, "event sequence exhausted for producer {}", producer.as_u16())
            }
            Self::JobIdExhausted => f.write_str("job identifier range exhausted"),
            Self::ScopeIdExhausted => f.write_str("scope instance identifier range exhausted"),
            Self::RevisionIdExhausted => f.write_str("revision identifier range exhausted"),
        }
    }
}

impl core::error::Error for EnvError {}

/// Injectable identifier allocation and diagnostic-only timestamp boundary.
pub trait RuntimeEnv {
    /// Allocate the next fresh [`EventId`] for `producer`.
    ///
    /// # Errors
    ///
    /// Returns [`EnvError::EventSeqExhausted`] if `producer` reached `LocalSeq` maximum.
    fn next_event_id(&mut self, producer: ProducerId) -> Result<EventId, EnvError>;

    /// Allocate the next fresh [`JobId`].
    ///
    /// # Errors
    ///
    /// Returns [`EnvError::JobIdExhausted`] if the `JobId` range is exhausted.
    fn next_job_id(&mut self) -> Result<JobId, EnvError>;

    /// Allocate the next fresh child [`ScopeInstanceId`].
    ///
    /// # Errors
    ///
    /// Returns [`EnvError::ScopeIdExhausted`] if the `ScopeInstanceId` range is exhausted.
    fn next_scope_id(&mut self) -> Result<ScopeInstanceId, EnvError>;

    /// Allocate the next strictly increasing [`RevisionId`].
    ///
    /// # Errors
    ///
    /// Returns [`EnvError::RevisionIdExhausted`] if the `RevisionId` range is exhausted.
    fn next_revision_id(&mut self) -> Result<RevisionId, EnvError>;

    /// Return a non-semantic diagnostic timestamp for proposal metadata.
    #[must_use]
    fn diagnostic_timestamp(&self) -> DiagnosticTimestamp;

    /// Advance all internal counters strictly past every identifier observed in `view`.
    ///
    /// Called by `Coordinator::recover` so newly generated identifiers never
    /// collide with replayed accepted or rejected history.
    fn advance_past_state(&mut self, view: &ExecutionView<'_>);
}

fn advance_opt<T: Ord>(slot: &mut Option<T>, next_needed: Option<T>) {
    match (&*slot, next_needed) {
        (None, _) | (_, None) => *slot = None,
        (Some(current), Some(candidate)) if candidate > *current => *slot = Some(candidate),
        (Some(_), Some(_)) => {}
    }
}

/// Pure, deterministic [`RuntimeEnv`] backed by monotonic counters with zero wall-clock I/O.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeterministicEnv {
    per_producer_next: BTreeMap<ProducerId, Option<LocalSeq>>,
    next_job: Option<JobId>,
    next_scope: Option<ScopeInstanceId>,
    next_revision: Option<RevisionId>,
    diagnostic_nanos: u64,
}

impl Default for DeterministicEnv {
    #[inline]
    fn default() -> Self {
        Self::new()
    }
}

impl DeterministicEnv {
    /// Create a fresh [`DeterministicEnv`].
    ///
    /// Starts `JobId` at `1`, child `ScopeInstanceId` at `2` (after [`ROOT_SCOPE_ID`]),
    /// spliced `RevisionId` at `2` (after [`INITIAL_REVISION_ID`]), and per-producer
    /// `LocalSeq` at `1`.
    #[inline]
    #[must_use]
    pub const fn new() -> Self {
        Self::with_initial_ids(
            JobId::const_new::<1>(),
            ScopeInstanceId::const_new::<2>(),
            RevisionId::const_new::<2>(),
        )
    }

    /// Create a [`DeterministicEnv`] with explicit starting identifier counters.
    #[inline]
    #[must_use]
    pub const fn with_initial_ids(
        next_job: JobId,
        next_scope: ScopeInstanceId,
        next_revision: RevisionId,
    ) -> Self {
        Self {
            per_producer_next: BTreeMap::new(),
            next_job: Some(next_job),
            next_scope: Some(next_scope),
            next_revision: Some(next_revision),
            diagnostic_nanos: 1,
        }
    }

    /// Set the next [`LocalSeq`] for `producer` explicitly.
    pub fn set_producer_next_seq(&mut self, producer: ProducerId, seq: LocalSeq) {
        let _ = self.per_producer_next.insert(producer, Some(seq));
    }

    /// Advance all counters strictly past every identifier observed in `view`.
    pub fn advance_past_state(&mut self, view: &ExecutionView<'_>) {
        for accepted in view.event_log().accepted() {
            self.advance_event_id(accepted.id());
            match accepted.payload() {
                Fact::SessionStarted { .. } => {
                    self.advance_scope(ROOT_SCOPE_ID);
                    self.advance_revision(INITIAL_REVISION_ID);
                }
                Fact::JobCreated { scope, revision, job, .. } => {
                    self.advance_scope(*scope);
                    self.advance_revision(*revision);
                    self.advance_job(*job);
                }
                Fact::CompositeEntered { parent_scope, child_scope, parent_revision, .. } => {
                    self.advance_scope(*parent_scope);
                    self.advance_scope(*child_scope);
                    self.advance_revision(*parent_revision);
                }
                Fact::JobRetried { superseded, replacement, .. } => {
                    self.advance_job(*superseded);
                    self.advance_job(*replacement);
                }
                Fact::SpliceAdmitted { scope, new_revision, .. } => {
                    self.advance_scope(*scope);
                    self.advance_revision(*new_revision);
                }
                _ => {}
            }
        }
        for &rejected_id in view.event_log().rejected() {
            self.advance_event_id(rejected_id);
        }
        for rollup in view.scope_rollup() {
            self.advance_scope(rollup.scope_id);
            self.advance_revision(rollup.revision);
        }
    }

    fn advance_event_id(&mut self, id: EventId) {
        let producer = ProducerId::try_new(*id.producer()).unwrap_or(ProducerId::const_new::<1>());
        let seq = LocalSeq::try_new(*id.seq()).unwrap_or(LocalSeq::const_new::<1>());
        let slot =
            self.per_producer_next.entry(producer).or_insert(Some(LocalSeq::const_new::<1>()));
        advance_opt(slot, seq.next());
    }

    fn advance_job(&mut self, seen: JobId) {
        let next_needed = seen.as_u64().checked_add(1).and_then(|v| JobId::try_new(v).ok());
        advance_opt(&mut self.next_job, next_needed);
    }

    fn advance_scope(&mut self, seen: ScopeInstanceId) {
        let next_needed =
            seen.as_u64().checked_add(1).and_then(|v| ScopeInstanceId::try_new(v).ok());
        advance_opt(&mut self.next_scope, next_needed);
    }

    fn advance_revision(&mut self, seen: RevisionId) {
        let next_needed = seen.as_u64().checked_add(1).and_then(|v| RevisionId::try_new(v).ok());
        advance_opt(&mut self.next_revision, next_needed);
    }
}

impl RuntimeEnv for DeterministicEnv {
    fn next_event_id(&mut self, producer: ProducerId) -> Result<EventId, EnvError> {
        let slot =
            self.per_producer_next.entry(producer).or_insert(Some(LocalSeq::const_new::<1>()));
        let Some(seq) = *slot else {
            return Err(EnvError::EventSeqExhausted(producer));
        };
        *slot = seq.next();
        self.diagnostic_nanos = self.diagnostic_nanos.saturating_add(1);
        EventId::try_new(producer.as_u16(), seq.as_u64())
            .ok()
            .ok_or(EnvError::EventSeqExhausted(producer))
    }

    fn next_job_id(&mut self) -> Result<JobId, EnvError> {
        let Some(id) = self.next_job else {
            return Err(EnvError::JobIdExhausted);
        };
        self.next_job = id.as_u64().checked_add(1).and_then(|v| JobId::try_new(v).ok());
        self.diagnostic_nanos = self.diagnostic_nanos.saturating_add(1);
        Ok(id)
    }

    fn next_scope_id(&mut self) -> Result<ScopeInstanceId, EnvError> {
        let Some(id) = self.next_scope else {
            return Err(EnvError::ScopeIdExhausted);
        };
        self.next_scope = id.as_u64().checked_add(1).and_then(|v| ScopeInstanceId::try_new(v).ok());
        self.diagnostic_nanos = self.diagnostic_nanos.saturating_add(1);
        Ok(id)
    }

    fn next_revision_id(&mut self) -> Result<RevisionId, EnvError> {
        let Some(id) = self.next_revision else {
            return Err(EnvError::RevisionIdExhausted);
        };
        self.next_revision = id.as_u64().checked_add(1).and_then(|v| RevisionId::try_new(v).ok());
        self.diagnostic_nanos = self.diagnostic_nanos.saturating_add(1);
        Ok(id)
    }

    fn diagnostic_timestamp(&self) -> DiagnosticTimestamp {
        DiagnosticTimestamp::new(self.diagnostic_nanos)
    }

    fn advance_past_state(&mut self, view: &ExecutionView<'_>) {
        Self::advance_past_state(self, view);
    }
}

#[cfg(test)]
mod tests {
    use symbiote_atlas::{composite_step, sequence};
    use symbiote_context::ContextId;
    use symbiote_event_log::{EventId, LocalSeq, ProducerId, Proposal};
    use symbiote_kernel::{
        CapabilityId, Command, ExecutionState, JobId, ROOT_SCOPE_ID, RetrySafetyEvidence,
        RevisionId, ScopeInstanceId, SessionId,
    };
    use symbiote_petri::{GuardTag, TransitionId};

    use super::{DeterministicEnv, EnvError, RuntimeEnv};

    const MAX_ID: u64 = 9_223_372_036_854_775_807;

    mod env_error {
        use super::*;

        #[test]
        fn displays_all_variants() {
            assert!(
                EnvError::EventSeqExhausted(ProducerId::const_new::<3>()).to_string().contains('3')
            );
            assert_ne!(EnvError::JobIdExhausted.to_string(), "");
            assert_ne!(EnvError::ScopeIdExhausted.to_string(), "");
            assert_ne!(EnvError::RevisionIdExhausted.to_string(), "");
        }
    }

    fn rich_state_steps(
        wf: symbiote_petri::WorkflowNet<CapabilityId, GuardTag>,
        exp: symbiote_petri::WorkflowNet<CapabilityId, GuardTag>,
        evid_id: EventId,
        succ_id: EventId,
    ) -> Vec<(u16, u64, Command)> {
        let ctx = ContextId::const_new::<1>();
        let tag = GuardTag::const_new::<1>();
        let child_scope = ScopeInstanceId::const_new::<5>();
        let job1 = JobId::const_new::<4>();
        let job2 = JobId::const_new::<9>();
        let rev5 = RevisionId::const_new::<5>();
        vec![
            (
                1,
                1,
                Command::StartSession {
                    session: SessionId::const_new::<1>(),
                    workflow: wf,
                    initial_context_id: ctx,
                    entry_outcome: tag,
                },
            ),
            (
                1,
                2,
                Command::EnterComposite {
                    parent_scope: ROOT_SCOPE_ID,
                    child_scope,
                    transition: TransitionId::const_new::<1>(),
                    selected_indices: vec![0],
                    entry_context_id: ctx,
                    entry_outcome: tag,
                },
            ),
            (
                1,
                3,
                Command::CreateJob {
                    scope: child_scope,
                    job: job1,
                    transition: TransitionId::const_new::<1>(),
                    selected_indices: vec![0],
                },
            ),
            (1, 4, Command::SubmitJob { job: job1 }),
            (2, 5, Command::MarkInDoubt { job: job1 }),
            (
                2,
                6,
                Command::RecordRetryEvidence {
                    job: job1,
                    evidence: RetrySafetyEvidence::typed_semantics(1),
                },
            ),
            (
                1,
                7,
                Command::RetryJob { superseded: job1, replacement: job2, evidence_event: evid_id },
            ),
            (1, 8, Command::SubmitJob { job: job2 }),
            (2, 9, Command::MarkRunning { job: job2 }),
            (
                2,
                10,
                Command::ReportSuccess {
                    job: job2,
                    outcome: tag,
                    output_context_id: ctx,
                    proposed_expansion: Some(exp),
                },
            ),
            (
                1,
                11,
                Command::AdmitSplice {
                    scope: child_scope,
                    source_result_event: succ_id,
                    new_revision: rev5,
                },
            ),
        ]
    }

    fn build_rich_execution_state() -> Option<ExecutionState> {
        let wf = sequence(vec![CapabilityId::const_new::<2>()])
            .ok()
            .and_then(|c| composite_step(c).ok());
        let exp = sequence(vec![CapabilityId::const_new::<3>()]).ok();
        let evid_id = EventId::try_new(2, 6).ok();
        let succ_id = EventId::try_new(2, 10).ok();
        let bad_id = EventId::try_new(2, 12).ok();

        wf.zip(exp).zip(evid_id.zip(succ_id)).zip(bad_id).and_then(
            |(((wf, exp), (evid_id, succ_id)), bad_id)| {
                rich_state_steps(wf, exp, evid_id, succ_id)
                    .into_iter()
                    .try_fold(ExecutionState::new(), |mut st, (prod, seq, cmd)| {
                        EventId::try_new(prod, seq)
                            .ok()
                            .and_then(|eid| st.apply(Proposal::new(eid, cmd)).ok())
                            .map(|_| st)
                    })
                    .map(|mut state| {
                        drop(state.apply(Proposal::new(
                            bad_id,
                            Command::ExitComposite {
                                child_scope: ROOT_SCOPE_ID,
                                exit_token_index: 0,
                            },
                        )));
                        state
                    })
            },
        )
    }

    mod deterministic_env {
        use super::*;

        #[test]
        fn allocates_monotonic_ids_and_reports_exhaustion_cleanly() {
            let mut env = DeterministicEnv::default();
            assert_eq!(env, DeterministicEnv::new());
            let t0 = env.diagnostic_timestamp();

            let p1 = ProducerId::const_new::<1>();
            let p2 = ProducerId::const_new::<2>();
            assert_eq!(env.next_event_id(p1).ok(), EventId::try_new(1, 1).ok());
            assert_eq!(env.next_event_id(p1).ok(), EventId::try_new(1, 2).ok());
            assert_eq!(env.next_event_id(p2).ok(), EventId::try_new(2, 1).ok());
            assert_eq!(env.next_job_id(), Ok(JobId::const_new::<1>()));
            assert_eq!(env.next_job_id(), Ok(JobId::const_new::<2>()));
            assert_eq!(env.next_scope_id(), Ok(ScopeInstanceId::const_new::<2>()));
            assert_eq!(env.next_revision_id(), Ok(RevisionId::const_new::<2>()));
            assert!(env.diagnostic_timestamp() > t0);

            let mut maxed = DeterministicEnv::with_initial_ids(
                JobId::const_new::<MAX_ID>(),
                ScopeInstanceId::const_new::<MAX_ID>(),
                RevisionId::const_new::<MAX_ID>(),
            );
            maxed.set_producer_next_seq(p1, LocalSeq::const_new::<MAX_ID>());
            assert_eq!(maxed.next_event_id(p1).ok(), EventId::try_new(1, MAX_ID).ok());
            assert_eq!(maxed.next_event_id(p1), Err(EnvError::EventSeqExhausted(p1)));
            assert_eq!(maxed.next_job_id(), Ok(JobId::const_new::<MAX_ID>()));
            assert_eq!(maxed.next_job_id(), Err(EnvError::JobIdExhausted));
            assert_eq!(maxed.next_scope_id(), Ok(ScopeInstanceId::const_new::<MAX_ID>()));
            assert_eq!(maxed.next_scope_id(), Err(EnvError::ScopeIdExhausted));
            assert_eq!(maxed.next_revision_id(), Ok(RevisionId::const_new::<MAX_ID>()));
            assert_eq!(maxed.next_revision_id(), Err(EnvError::RevisionIdExhausted));
        }

        #[test]
        fn advance_past_state_skips_replayed_events_jobs_scopes_revisions_and_rejections() {
            let checked = build_rich_execution_state().map(|state| {
                let mut env = DeterministicEnv::new();
                RuntimeEnv::advance_past_state(&mut env, &state.view());
                assert_eq!(env.next_job_id(), Ok(JobId::const_new::<10>()));
                assert_eq!(env.next_scope_id(), Ok(ScopeInstanceId::const_new::<6>()));
                assert_eq!(env.next_revision_id(), Ok(RevisionId::const_new::<6>()));
                assert_eq!(
                    env.next_event_id(ProducerId::const_new::<1>()).ok(),
                    EventId::try_new(1, 12).ok()
                );
                assert_eq!(
                    env.next_event_id(ProducerId::const_new::<2>()).ok(),
                    EventId::try_new(2, 13).ok()
                );

                let mut exhausted = DeterministicEnv::with_initial_ids(
                    JobId::const_new::<MAX_ID>(),
                    ScopeInstanceId::const_new::<MAX_ID>(),
                    RevisionId::const_new::<MAX_ID>(),
                );
                assert!(exhausted.next_job_id().is_ok());
                exhausted.advance_past_state(&state.view());
                assert_eq!(exhausted.next_job_id(), Err(EnvError::JobIdExhausted));
            });
            assert_eq!(checked, Some(()));
        }
    }
}

#[cfg(test)]
mod proptests {
    use proptest::prelude::*;
    use symbiote_event_log::ProducerId;

    use super::{DeterministicEnv, RuntimeEnv};

    mod deterministic_env {
        use super::*;

        proptest! {
            #[test]
            fn generates_strictly_increasing_ids_per_producer(
                producers in prop::collection::vec(1u16..=8, 1..=32)
            ) {
                let mut env = DeterministicEnv::new();
                let mut last_seq = std::collections::BTreeMap::<ProducerId, u64>::new();
                let mut last_ts = env.diagnostic_timestamp();
                for raw_prod in producers {
                    if let Ok(prod) = ProducerId::try_new(raw_prod) {
                        let id = env.next_event_id(prod);
                        prop_assert!(id.is_ok());
                        if let Ok(eid) = id {
                            let prev = last_seq.get(&prod).copied().unwrap_or(0);
                            prop_assert_eq!(*eid.seq(), prev + 1);
                            let _ = last_seq.insert(prod, *eid.seq());
                        }
                        let ts = env.diagnostic_timestamp();
                        prop_assert!(ts > last_ts);
                        last_ts = ts;
                    }
                }
            }
        }
    }
}
