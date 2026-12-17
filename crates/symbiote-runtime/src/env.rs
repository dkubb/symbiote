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
        let producer =
            ProducerId::try_from_u16(*id.producer()).unwrap_or(ProducerId::const_new::<1>());
        let seq = LocalSeq::try_from_u64(*id.seq()).unwrap_or(LocalSeq::const_new::<1>());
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
#[path = "../tests/unit/env.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/env.rs"]
mod proptests;
