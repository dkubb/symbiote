//! Canonical domain-separated FNV-1a-128 digests, session identity derivation, and worker binding checks.

use symbiote_context::{Context, ContextId, ContextItemBytes, ContextStore};
use symbiote_kernel::{
    CapabilityId, ExecutionView, Fact, FailureKind, JobId, RetrySafetyEvidence, RetrySafetyKind,
};
use symbiote_petri::{GuardTag, PortKind, TransitionBody, WorkflowNet};

use super::RuntimeError;
use crate::domain::{SessionBinding, SessionOriginDigest, WorkerReportDigest, WorkerSessionError};
use crate::event_store::{AcceptedReportMetadata, ContextStoreSink};
use crate::worker::{ExpansionProposal, WorkerPort, WorkerReport};

/// Deterministic byte sink for canonical domain-separated FNV-1a-128 digests.
///
/// Intentionally does **not** implement [`core::hash::Hasher`] so durable
/// runtime digests can never silently depend on unstable Rust `std::hash::Hash`
/// representations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CanonicalDigestEncoder {
    state: u128,
}

impl Default for CanonicalDigestEncoder {
    #[inline]
    fn default() -> Self {
        Self::new()
    }
}

impl CanonicalDigestEncoder {
    const OFFSET_BASIS: u128 = 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d;
    const PRIME: u128 = 0x0000_0000_0100_0000_0000_0000_0000_013b;

    /// Construct a fresh encoder initialized to the FNV-1a-128 offset basis.
    #[inline]
    #[must_use]
    pub const fn new() -> Self {
        Self { state: Self::OFFSET_BASIS }
    }

    /// Feed raw bytes directly into the FNV-1a-128 state.
    #[inline]
    pub fn write_bytes(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.state ^= u128::from(byte);
            self.state = self.state.wrapping_mul(Self::PRIME);
        }
    }

    /// Feed a single `u8` tag or byte.
    #[inline]
    pub fn write_u8(&mut self, value: u8) {
        self.write_bytes(&[value]);
    }

    /// Feed a little-endian `u16`.
    #[inline]
    pub fn write_u16(&mut self, value: u16) {
        self.write_bytes(&value.to_le_bytes());
    }

    /// Feed a little-endian `u64`.
    #[inline]
    pub fn write_u64(&mut self, value: u64) {
        self.write_bytes(&value.to_le_bytes());
    }

    /// Feed a platform-independent `u64` length prefix.
    #[inline]
    pub fn write_len(&mut self, len: usize) {
        self.write_u64(u64::try_from(len).unwrap_or(u64::MAX));
    }

    /// Feed a length-prefixed byte slice.
    #[inline]
    pub fn write_len_prefixed_bytes(&mut self, bytes: &[u8]) {
        self.write_len(bytes.len());
        self.write_bytes(bytes);
    }

    /// Feed a length-prefixed UTF-8 string slice.
    #[inline]
    pub fn write_str(&mut self, value: &str) {
        self.write_len_prefixed_bytes(value.as_bytes());
    }

    /// Feed a context item's deterministic canonical bytes via [`ContextItemBytes`].
    #[inline]
    pub fn write_context_item<Item: ContextItemBytes + ?Sized>(&mut self, item: &Item) {
        item.feed_canonical_bytes(&mut |bytes| self.write_bytes(bytes));
    }

    /// Feed a [`RetrySafetyEvidence`] value using its closed canonical tag and witness ID.
    #[inline]
    pub fn write_retry_safety_evidence(&mut self, evidence: RetrySafetyEvidence) {
        let kind_tag = match evidence.kind() {
            RetrySafetyKind::TypedSemantics => 0u8,
            RetrySafetyKind::ExplicitPolicy => 1u8,
        };
        self.write_u8(kind_tag);
        self.write_u64(evidence.witness_id().as_u64());
    }

    /// Feed a [`FailureKind`] value using its closed canonical discriminant tag.
    #[inline]
    pub fn write_failure_kind(&mut self, reason: FailureKind) {
        let kind_tag = match reason {
            FailureKind::CapabilityError => 0u8,
            FailureKind::ValidationRejected => 1u8,
            FailureKind::TimedOut => 2u8,
            FailureKind::Cancelled => 3u8,
        };
        self.write_u8(kind_tag);
    }

    /// Finalize the 128-bit digest state as a raw `u128`.
    #[inline]
    #[must_use]
    pub const fn finish_u128(&self) -> u128 {
        self.state
    }

    const fn finish_session_origin_digest(&self) -> SessionOriginDigest {
        SessionOriginDigest::from_u128(self.state)
    }
}

impl AcceptedReportMetadata {
    /// Whether this event records an explicit `NotDone` answer for this job.
    #[must_use]
    pub fn is_not_done(&self, job: JobId) -> bool {
        self.report_digest
            == Some(compute_worker_report_digest(&WorkerReport::<String>::NotDone { job }))
    }
}

pub(super) fn compute_worker_report_digest<Item: ContextItemBytes>(
    report: &WorkerReport<Item>,
) -> WorkerReportDigest {
    let mut encoder = CanonicalDigestEncoder::new();
    encoder.write_bytes(b"symbiote:worker-report:v2");
    match report {
        WorkerReport::Started { job } => {
            encoder.write_u8(0);
            encoder.write_u64(job.as_u64());
        }
        WorkerReport::InDoubt { job } => {
            encoder.write_u8(1);
            encoder.write_u64(job.as_u64());
        }
        WorkerReport::Reconciled { job } => {
            encoder.write_u8(2);
            encoder.write_u64(job.as_u64());
        }
        WorkerReport::RetryEvidence { job, evidence } => {
            encoder.write_u8(3);
            encoder.write_u64(job.as_u64());
            encoder.write_retry_safety_evidence(*evidence);
        }
        WorkerReport::CancelAcknowledged { job, cancel_event } => {
            encoder.write_u8(5);
            encoder.write_u64(job.as_u64());
            encoder.write_u16(*cancel_event.producer());
            encoder.write_u64(*cancel_event.seq());
        }
        WorkerReport::Succeeded { job, outcome, context_delta, expansion } => {
            encoder.write_u8(6);
            encoder.write_u64(job.as_u64());
            encoder.write_u16(outcome.as_u16());
            encoder.write_len(context_delta.len());
            for (idx, item) in context_delta.iter().enumerate() {
                encoder.write_len(idx);
                encoder.write_context_item(item);
                encoder.write_u8(0xff);
            }
            match expansion {
                None => encoder.write_u8(0),
                Some(ExpansionProposal::Inline(workflow)) => {
                    encoder.write_u8(1);
                    encode_workflow_net(&mut encoder, workflow);
                }
                Some(ExpansionProposal::PatternRef { id, version }) => {
                    encoder.write_u8(2);
                    encoder.write_str(id.as_str());
                    match version {
                        None => encoder.write_u8(0),
                        Some(ver) => {
                            encoder.write_u8(1);
                            encoder.write_u16(ver.as_u16());
                        }
                    }
                }
            }
        }
        WorkerReport::NotDone { job } => {
            encoder.write_u8(9);
            encoder.write_u64(job.as_u64());
        }
        WorkerReport::Failed { job, reason } => {
            encoder.write_u8(7);
            encoder.write_u64(job.as_u64());
            encoder.write_failure_kind(*reason);
        }
        WorkerReport::LateNotification { job, detail } => {
            encoder.write_u8(8);
            encoder.write_u64(job.as_u64());
            encoder.write_str(detail);
        }
    }
    WorkerReportDigest::from_u128(encoder.finish_u128())
}

fn encode_workflow_net(
    encoder: &mut CanonicalDigestEncoder,
    workflow: &WorkflowNet<CapabilityId, GuardTag>,
) {
    encoder.write_u16(workflow.entry().as_u16());
    encoder.write_u16(workflow.exit().as_u16());
    encoder.write_len(workflow.terminals().len());
    for place in workflow.terminals() {
        encoder.write_u16(place.as_u16());
    }
    encoder.write_len(workflow.net().places().len());
    for place in workflow.net().places() {
        encoder.write_u16(place.as_u16());
    }
    encoder.write_len(workflow.net().transitions().len());
    for transition in workflow.net().transitions() {
        encoder.write_u16(transition.id().as_u16());
        encoder.write_len(transition.inputs().len());
        for port in transition.inputs() {
            encoder.write_u16(port.place().as_u16());
            let kind_tag = match port.kind() {
                PortKind::Dependency => 0u8,
                PortKind::Control => 1u8,
            };
            encoder.write_u8(kind_tag);
            match port.guard() {
                None => encoder.write_u8(0),
                Some(tag) => {
                    encoder.write_u8(1);
                    encoder.write_u16(tag.as_u16());
                }
            }
        }
        encoder.write_len(transition.outputs().len());
        for place in transition.outputs() {
            encoder.write_u16(place.as_u16());
        }
        match transition.body() {
            TransitionBody::Atomic(cap) => {
                encoder.write_u8(0);
                encoder.write_u16(cap.as_u16());
            }
            TransitionBody::Composite(child) => {
                encoder.write_u8(1);
                encode_workflow_net(encoder, child);
            }
        }
    }
}

pub(super) fn derive_session_identity_from_events<'a, Item: ContextItemBytes>(
    accepted_events: &[symbiote_event_log::Accepted<Fact>],
    contexts: &'a ContextStore<Item>,
) -> Option<(SessionBinding, ContextId, &'a Context<Item>)> {
    for accepted in accepted_events {
        if let Fact::SessionStarted {
            session,
            workflow,
            initial_context_id,
            entry_outcome,
            run_salt,
            ..
        } = accepted.payload()
        {
            let initial_context = contexts.get(*initial_context_id)?;
            let mut encoder = CanonicalDigestEncoder::new();
            encoder.write_bytes(b"symbiote:session-binding:v2");
            encoder.write_u16(*accepted.id().producer());
            encoder.write_u64(*accepted.id().seq());
            encoder.write_u64(session.as_u64());
            encoder.write_u16(entry_outcome.as_u16());
            encoder.write_u64(initial_context_id.as_u64());
            encoder.write_len(initial_context.items().len());
            for (idx, item) in initial_context.items().iter().enumerate() {
                encoder.write_len(idx);
                encoder.write_context_item(item);
                encoder.write_u8(0xff);
            }
            encode_workflow_net(&mut encoder, workflow);
            let base_digest = encoder.finish_session_origin_digest();
            let digest = match run_salt {
                Some(salt) => base_digest.with_run_salt(*salt),
                None => base_digest,
            };
            return Some((
                SessionBinding::new(*session, digest),
                *initial_context_id,
                initial_context,
            ));
        }
    }
    None
}

pub(super) fn derive_session_identity<'a, Item: ContextItemBytes>(
    view: ExecutionView<'_>,
    contexts: &'a ContextStore<Item>,
) -> Option<(SessionBinding, ContextId, &'a Context<Item>)> {
    derive_session_identity_from_events(view.event_log().accepted(), contexts)
}

pub(super) fn check_worker_binding_compatible<Item: PartialEq, W: WorkerPort<Item>>(
    worker: &W,
    expected: Option<(SessionBinding, &Context<Item>)>,
) -> Result<(), RuntimeError> {
    match expected {
        None => match worker.session_binding() {
            Some(actual) => Err(RuntimeError::WorkerSessionMismatch { expected: None, actual }),
            None => {
                if worker.retention_state().has_retained_work()
                    || worker.session_initial_context().is_some()
                {
                    Err(RuntimeError::DirtyUnboundWorker { expected: None })
                } else {
                    Ok(())
                }
            }
        },
        Some((expected_binding, initial_context)) => worker
            .verify_session_binding_with_context(expected_binding, initial_context)
            .map_err(|err| match err {
                WorkerSessionError::AlreadyBound(actual) => {
                    RuntimeError::WorkerSessionMismatch { expected: Some(expected_binding), actual }
                }
                WorkerSessionError::DirtyUnbound => {
                    RuntimeError::DirtyUnboundWorker { expected: Some(expected_binding) }
                }
            }),
    }
}

pub(super) fn verify_or_bind_worker<Item: PartialEq, W: WorkerPort<Item>>(
    worker: &mut W,
    expected: Option<(SessionBinding, &Context<Item>)>,
) -> Result<(), RuntimeError> {
    check_worker_binding_compatible(worker, expected)?;
    if let Some((expected_binding, initial_context)) = expected {
        if let Err(err) = worker.bind_session_with_context(expected_binding, initial_context) {
            return Err(match err {
                WorkerSessionError::AlreadyBound(actual) => {
                    RuntimeError::WorkerSessionMismatch { expected: Some(expected_binding), actual }
                }
                WorkerSessionError::DirtyUnbound => {
                    RuntimeError::DirtyUnboundWorker { expected: Some(expected_binding) }
                }
            });
        }
        if let Some(actual) = worker.session_binding()
            && actual != expected_binding
        {
            return Err(RuntimeError::WorkerSessionMismatch {
                expected: Some(expected_binding),
                actual,
            });
        }
        if let Some(actual_ctx) = worker.session_initial_context()
            && actual_ctx != initial_context
        {
            return Err(RuntimeError::WorkerSessionMismatch {
                expected: Some(expected_binding),
                actual: worker.session_binding().unwrap_or(expected_binding),
            });
        }
    }
    Ok(())
}

pub(super) fn verify_recovered_contexts_against_sink<Item, C: ContextStoreSink<Item>>(
    view: ExecutionView<'_>,
    contexts: &ContextStore<Item>,
    context_sink: &mut C,
) -> Result<(), RuntimeError> {
    let mut referenced = Vec::new();
    for accepted in view.event_log().accepted() {
        collect_fact_context_ids(accepted.payload(), &mut referenced);
    }
    for ctx_id in referenced {
        let Some(context) = contexts.get(ctx_id) else {
            return Err(RuntimeError::IncompleteContextRecovery(ctx_id));
        };
        context_sink.ensure_persisted(ctx_id, context).map_err(RuntimeError::Store)?;
    }
    Ok(())
}

pub(super) fn collect_fact_context_ids(fact: &Fact, out: &mut Vec<ContextId>) {
    match fact {
        Fact::SessionStarted { initial_context_id, .. } => out.push(*initial_context_id),
        Fact::SessionCompleted { head_context_id, .. } => out.push(*head_context_id),
        Fact::ContextUpdated { context_id, .. } => out.push(*context_id),
        Fact::JobCreated { input_tokens, .. } => {
            out.extend(input_tokens.iter().map(|(_, token)| *token.data()));
        }
        Fact::CompositeEntered { consumed_tokens, entry_context_id, .. } => {
            out.extend(consumed_tokens.iter().map(|token| *token.data()));
            out.push(*entry_context_id);
        }
        Fact::CompositeEntryRejected { consumed_tokens, .. } => {
            out.extend(consumed_tokens.iter().map(|token| *token.data()));
        }
        Fact::CompositeExited { exit_token, .. } => out.push(*exit_token.data()),
        Fact::JobSucceeded { output_context_id, .. } => out.push(*output_context_id),
        Fact::SessionCancelled { .. }
        | Fact::JobSubmitted { .. }
        | Fact::JobRunning { .. }
        | Fact::JobInDoubt { .. }
        | Fact::RetryEvidenceRecorded { .. }
        | Fact::JobRetried { .. }
        | Fact::CancelRequested { .. }
        | Fact::CancelAcknowledged { .. }
        | Fact::JobFailed { .. }
        | Fact::JobCancelled { .. }
        | Fact::LateNotificationRecorded { .. }
        | Fact::SpliceAdmitted { .. }
        | Fact::SpliceRejected { .. }
        | Fact::AdmissionsPaused { .. }
        | Fact::AdmissionsResumed { .. }
        | Fact::SteeringGuidanceQueued { .. } => {}
    }
}
