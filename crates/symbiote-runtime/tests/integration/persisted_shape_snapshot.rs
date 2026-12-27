//! Persisted-shape snapshot tests locking durable `FormatVersion` 3 wire schemas.
//!
//! Any addition, removal, or rename of serialized durable fields or `Fact` variants
//! fails these tests loudly until `FormatVersion` is bumped and the snapshots updated.

#![forbid(unsafe_code)]

use core::num::NonZeroU64;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;

use serde_json::{Map, Value, json};
use symbiote_atlas::{ModelName, PatternId, PatternVersion, composite_step, sequence};
use symbiote_context::{Context, ContextId};
use symbiote_event_log::{EventId, EventLog, Proposal};
use symbiote_kernel::{
    ArtifactDigest, CapabilityId, CompositeEntryRejectionReason, ConsumedGuidanceCount,
    EpochMillis, Fact, FailureKind, INITIAL_REVISION_ID, JobId, KernelToken, ROOT_SCOPE_ID,
    RetrySafetyEvidence, RetrySafetyKind, RetryWitnessId, RevisionId, ScopeInstanceId, SessionId,
    SessionRunSalt, SpliceRejectionReason, SteeringGuidance,
};
use symbiote_petri::{
    GuardTag, InputPort, PetriNet, PlaceId, PortKind, Transition, TransitionId, WorkflowNet,
};
use symbiote_runtime::{
    AcceptedReportMetadata, CONTEXT_LOG_FILE_NAME, CONTEXTS_FILE_NAME, ContextStoreSink,
    EVENT_LOG_FILE_NAME, EventLogStore, ExpansionProposalIdentity, FileContextLog,
    FileEventLogStore, FormatVersion, JobReportCursor, JobReportSeq, LogTailHealth,
    PersistedArtifactKind, ProducerDescriptor, ProducerPatternRef, ProviderName,
    SessionPersistence, WorkerReportDigest, save_context_store,
};
use verin::ClosedSet;

fn sorted_object_keys(value: &Value) -> Vec<String> {
    let mut keys: Vec<String> =
        value.as_object().map_or_default(|map| map.keys().cloned().collect());
    keys.sort();
    keys
}

/// Exhaustive shape expectation for every `Fact` variant.
///
/// Adding a new `Fact` variant causes a compile error here so durable event-log
/// schema drift can never bypass `FormatVersion` review.
fn expected_fact_shape(fact: &Fact) -> (&'static str, Vec<&'static str>) {
    match fact {
        Fact::SessionStarted { run_salt, .. } => {
            let mut keys =
                vec!["causes", "entry_outcome", "initial_context_id", "session", "workflow"];
            if run_salt.is_some() {
                keys.push("run_salt");
            }
            keys.sort_unstable();
            ("SessionStarted", keys)
        }
        Fact::JobCreated { .. } => {
            ("JobCreated", vec!["causes", "input_tokens", "job", "revision", "scope", "transition"])
        }
        Fact::CompositeEntered { .. } => (
            "CompositeEntered",
            vec![
                "causes",
                "child_scope",
                "consumed_tokens",
                "entry_context_id",
                "entry_outcome",
                "parent_revision",
                "parent_scope",
                "transition",
            ],
        ),
        Fact::CompositeEntryRejected { .. } => (
            "CompositeEntryRejected",
            vec![
                "causes",
                "consumed_tokens",
                "parent_revision",
                "parent_scope",
                "reason",
                "transition",
            ],
        ),
        Fact::CompositeExited { .. } => {
            ("CompositeExited", vec!["causes", "child_scope", "exit_token", "parent_scope"])
        }
        Fact::JobSubmitted {
            deadline_epoch_ms,
            producer_descriptor_id,
            consumed_guidance_count,
            ..
        } => {
            let mut keys = vec!["causes", "job"];
            if deadline_epoch_ms.is_some() {
                keys.push("deadline_epoch_ms");
            }
            if producer_descriptor_id.is_some() {
                keys.push("producer_descriptor_id");
            }
            if consumed_guidance_count.is_some() {
                keys.push("consumed_guidance_count");
            }
            keys.sort_unstable();
            ("JobSubmitted", keys)
        }
        Fact::JobRunning { .. } => ("JobRunning", vec!["causes", "job"]),
        Fact::JobInDoubt { .. } => ("JobInDoubt", vec!["causes", "job"]),
        Fact::RetryEvidenceRecorded { .. } => {
            ("RetryEvidenceRecorded", vec!["causes", "evidence", "job"])
        }
        Fact::JobRetried { .. } => {
            ("JobRetried", vec!["causes", "evidence_event", "replacement", "superseded"])
        }
        Fact::CancelRequested { .. } => ("CancelRequested", vec!["causes", "job"]),
        Fact::CancelAcknowledged { .. } => ("CancelAcknowledged", vec!["causes", "job"]),
        Fact::JobSucceeded { .. } => (
            "JobSucceeded",
            vec!["causes", "job", "outcome", "output_context_id", "proposed_expansion"],
        ),
        Fact::JobFailed { .. } => ("JobFailed", vec!["causes", "job", "reason"]),
        Fact::JobCancelled { .. } => ("JobCancelled", vec!["causes", "job"]),
        Fact::LateNotificationRecorded { .. } => {
            ("LateNotificationRecorded", vec!["causes", "detail", "job"])
        }
        Fact::SpliceAdmitted { .. } => {
            ("SpliceAdmitted", vec!["causes", "new_revision", "scope", "source_result_event"])
        }
        Fact::SpliceRejected { .. } => {
            ("SpliceRejected", vec!["causes", "reason", "scope", "source_result_event"])
        }
        Fact::AdmissionsPaused { .. }
        | Fact::AdmissionsResumed { .. }
        | Fact::SteeringGuidanceQueued { .. }
        | Fact::SessionCompleted { .. }
        | Fact::SessionCancelled { .. }
        | Fact::ContextUpdated { .. } => expected_session_or_steering_fact_shape(fact),
    }
}

fn expected_session_or_steering_fact_shape(fact: &Fact) -> (&'static str, Vec<&'static str>) {
    let optional_session_keys = |base: &[&'static str], has_session: bool| {
        let mut keys = base.to_vec();
        if has_session {
            keys.push("session");
        }
        keys.sort_unstable();
        keys
    };
    match fact {
        Fact::AdmissionsPaused { session, .. } => {
            ("AdmissionsPaused", optional_session_keys(&["causes"], session.is_some()))
        }
        Fact::AdmissionsResumed { session, .. } => {
            ("AdmissionsResumed", optional_session_keys(&["causes"], session.is_some()))
        }
        Fact::SteeringGuidanceQueued { session, .. } => (
            "SteeringGuidanceQueued",
            optional_session_keys(&["causes", "guidance"], session.is_some()),
        ),
        Fact::SessionCompleted { .. } => {
            ("SessionCompleted", vec!["causes", "head_context_id", "session"])
        }
        Fact::SessionCancelled { .. } => ("SessionCancelled", vec!["causes", "session"]),
        Fact::ContextUpdated { .. } => {
            ("ContextUpdated", vec!["causes", "context_id", "previous_head", "session"])
        }
        _ => ("", Vec::new()),
    }
}

fn build_structural_fact_samples(
    wf: &symbiote_petri::WorkflowNet<CapabilityId, GuardTag>,
    ev1: EventId,
    tok: KernelToken,
    salt: SessionRunSalt,
) -> Vec<Fact> {
    vec![
        Fact::SessionStarted {
            session: SessionId::const_new::<1>(),
            workflow: wf.clone(),
            initial_context_id: ContextId::const_new::<1>(),
            entry_outcome: GuardTag::const_new::<1>(),
            run_salt: None,
            causes: Vec::new(),
        },
        Fact::SessionStarted {
            session: SessionId::const_new::<2>(),
            workflow: wf.clone(),
            initial_context_id: ContextId::const_new::<1>(),
            entry_outcome: GuardTag::const_new::<1>(),
            run_salt: Some(salt),
            causes: Vec::new(),
        },
        Fact::JobCreated {
            scope: ROOT_SCOPE_ID,
            revision: INITIAL_REVISION_ID,
            job: JobId::const_new::<1>(),
            transition: TransitionId::const_new::<1>(),
            input_tokens: vec![(PortKind::Dependency, tok)],
            causes: vec![ev1],
        },
        Fact::CompositeEntered {
            parent_scope: ROOT_SCOPE_ID,
            child_scope: ScopeInstanceId::const_new::<2>(),
            parent_revision: INITIAL_REVISION_ID,
            transition: TransitionId::const_new::<1>(),
            consumed_tokens: vec![tok],
            entry_context_id: ContextId::const_new::<2>(),
            entry_outcome: GuardTag::const_new::<1>(),
            causes: vec![ev1],
        },
        Fact::CompositeEntryRejected {
            parent_scope: ROOT_SCOPE_ID,
            parent_revision: INITIAL_REVISION_ID,
            transition: TransitionId::const_new::<1>(),
            consumed_tokens: vec![tok],
            reason: CompositeEntryRejectionReason::ContextLimitExceeded,
            causes: vec![ev1],
        },
        Fact::CompositeExited {
            parent_scope: ROOT_SCOPE_ID,
            child_scope: ScopeInstanceId::const_new::<2>(),
            exit_token: tok,
            causes: vec![ev1],
        },
    ]
}

fn build_all_fact_samples() -> Option<Vec<Fact>> {
    let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
    let ev1 = EventId::try_new(1, 1).ok()?;
    let ev2 = EventId::try_new(1, 2).ok()?;
    let tok = KernelToken::new(ev1, ContextId::const_new::<1>(), GuardTag::const_new::<1>());
    let salt = SessionRunSalt::try_new(NonZeroU64::new(7)?).ok()?;
    let digest = ArtifactDigest::from_bytes(b"snapshot-producer-descriptor").ok()?;

    let mut samples = build_structural_fact_samples(&wf, ev1, tok, salt);
    samples.extend([
        Fact::JobSubmitted {
            job: JobId::const_new::<1>(),
            deadline_epoch_ms: None,
            producer_descriptor_id: None,
            consumed_guidance_count: None,
            causes: vec![ev1],
        },
        Fact::JobSubmitted {
            job: JobId::const_new::<1>(),
            deadline_epoch_ms: Some(EpochMillis::from_millis(1_700_000_000_000)),
            producer_descriptor_id: Some(digest),
            consumed_guidance_count: Some(ConsumedGuidanceCount::const_new::<2>()),
            causes: vec![ev1],
        },
        Fact::JobRunning { job: JobId::const_new::<1>(), causes: vec![ev1] },
        Fact::JobInDoubt { job: JobId::const_new::<1>(), causes: vec![ev1] },
        Fact::RetryEvidenceRecorded {
            job: JobId::const_new::<1>(),
            evidence: RetrySafetyEvidence::explicit_policy(RetryWitnessId::const_new::<1>()),
            causes: vec![ev1],
        },
        Fact::JobRetried {
            superseded: JobId::const_new::<1>(),
            replacement: JobId::const_new::<2>(),
            evidence_event: ev2,
            causes: vec![ev1, ev2],
        },
        Fact::CancelRequested { job: JobId::const_new::<1>(), causes: vec![ev1] },
        Fact::CancelAcknowledged { job: JobId::const_new::<1>(), causes: vec![ev1] },
        Fact::JobSucceeded {
            job: JobId::const_new::<1>(),
            outcome: GuardTag::const_new::<1>(),
            output_context_id: ContextId::const_new::<2>(),
            proposed_expansion: Some(wf),
            causes: vec![ev1],
        },
        Fact::JobFailed {
            job: JobId::const_new::<1>(),
            reason: FailureKind::CapabilityError,
            causes: vec![ev1],
        },
        Fact::JobCancelled { job: JobId::const_new::<1>(), causes: vec![ev1] },
        Fact::LateNotificationRecorded {
            job: JobId::const_new::<1>(),
            detail: "late".to_owned(),
            causes: vec![ev1],
        },
        Fact::SpliceAdmitted {
            scope: ROOT_SCOPE_ID,
            source_result_event: ev2,
            new_revision: RevisionId::const_new::<2>(),
            causes: vec![ev2],
        },
        Fact::SpliceRejected {
            scope: ROOT_SCOPE_ID,
            source_result_event: ev2,
            reason: SpliceRejectionReason::PlaceLimitExceeded,
            causes: vec![ev2],
        },
        Fact::AdmissionsPaused { session: None, causes: vec![ev1] },
        Fact::AdmissionsPaused { session: Some(SessionId::const_new::<1>()), causes: vec![ev1] },
        Fact::AdmissionsResumed { session: None, causes: vec![ev2] },
        Fact::AdmissionsResumed { session: Some(SessionId::const_new::<1>()), causes: vec![ev2] },
        Fact::SteeringGuidanceQueued {
            session: None,
            guidance: SteeringGuidance::try_new("focus".to_owned()).ok()?,
            causes: vec![ev1],
        },
        Fact::SteeringGuidanceQueued {
            session: Some(SessionId::const_new::<1>()),
            guidance: SteeringGuidance::try_new("focus".to_owned()).ok()?,
            causes: vec![ev1],
        },
        Fact::SessionCompleted {
            session: SessionId::const_new::<1>(),
            head_context_id: ContextId::const_new::<2>(),
            causes: vec![ev2],
        },
        Fact::SessionCancelled { session: SessionId::const_new::<2>(), causes: vec![ev2] },
        Fact::ContextUpdated {
            session: SessionId::const_new::<1>(),
            previous_head: ContextId::const_new::<1>(),
            context_id: ContextId::const_new::<2>(),
            causes: vec![ev1],
        },
    ]);
    Some(samples)
}

#[test]
fn format_version_current_is_locked_at_v3() {
    assert_eq!(FormatVersion::LEGACY_V0.as_u8(), 0);
    assert_eq!(FormatVersion::V1.as_u8(), 1);
    assert_eq!(FormatVersion::V2.as_u8(), 2);
    assert_eq!(FormatVersion::CURRENT.as_u8(), 3);
}

#[test]
fn fact_persisted_shape_snapshot_covers_every_variant_exhaustively() {
    let checked = build_all_fact_samples().map(|samples| {
        let mut seen_variants = BTreeSet::new();
        for fact in &samples {
            let (expected_variant, expected_fields) = expected_fact_shape(fact);
            let _ = seen_variants.insert(expected_variant);
            let serialized = serde_json::to_value(fact).ok();
            let obj = serialized.as_ref().and_then(Value::as_object);
            assert!(obj.is_some());
            if let Some(map) = obj {
                assert_eq!(map.len(), 1);
                let inner = map.get(expected_variant);
                assert!(inner.is_some(), "missing expected Fact variant key `{expected_variant}`");
                if let Some(body) = inner {
                    assert_eq!(
                        sorted_object_keys(body),
                        expected_fields,
                        "Fact::{expected_variant} serialized keys drifted without FormatVersion bump"
                    );
                }
            }
        }
        assert_eq!(seen_variants.len(), 24);
    });
    assert_eq!(checked, Some(()));
}

fn write_event_log_snapshot_records(dir: &std::path::Path) -> Option<()> {
    let mut store = FileEventLogStore::open(dir).ok()?;

    let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
    let mut log = EventLog::<Fact>::new();
    let ev1 = log
        .admit(
            Proposal::<Fact, ()>::new(
                EventId::try_new(1, 1).ok()?,
                Fact::SessionStarted {
                    session: SessionId::const_new::<1>(),
                    workflow: wf.clone(),
                    initial_context_id: ContextId::const_new::<1>(),
                    entry_outcome: GuardTag::const_new::<1>(),
                    run_salt: None,
                    causes: Vec::new(),
                },
            ),
            |_, _| Ok::<(), ()>(()),
        )
        .ok()?
        .clone();
    let ev2 = log
        .admit(
            Proposal::<Fact, ()>::new(
                EventId::try_new(2, 1).ok()?,
                Fact::JobSucceeded {
                    job: JobId::const_new::<1>(),
                    outcome: GuardTag::const_new::<1>(),
                    output_context_id: ContextId::const_new::<2>(),
                    proposed_expansion: Some(wf),
                    causes: vec![ev1.id()],
                },
            ),
            |_, _| Ok::<(), ()>(()),
        )
        .ok()?
        .clone();

    store.persist_accepted(&ev1).ok()?;
    let meta = AcceptedReportMetadata {
        report_digest: Some(WorkerReportDigest::from_u128(
            0x0102_0304_0506_0708_090a_0b0c_0d0e_0f10,
        )),
        expansion_identity: Some(ExpansionProposalIdentity::Inline),
        resolved_pattern: None,
        succeeded_outcome: Some(GuardTag::const_new::<1>()),
        job_report_cursor: Some((
            JobId::const_new::<1>(),
            JobReportCursor::Next(JobReportSeq::const_new::<2>()),
        )),
    };
    store.persist_accepted_with_metadata(&ev2, &meta).ok()?;
    store.persist_rejected(EventId::try_new(2, 2).ok()?, "stale").ok()?;
    store
        .persist_rejected_with_cursor(
            EventId::try_new(2, 3).ok()?,
            "stale-cursor",
            Some((JobId::const_new::<1>(), JobReportCursor::Next(JobReportSeq::const_new::<3>()))),
        )
        .ok()?;
    store
        .persist_job_report_cursor(
            JobId::const_new::<1>(),
            JobReportCursor::Next(JobReportSeq::const_new::<4>()),
        )
        .ok()?;
    Some(())
}

#[test]
fn event_log_record_persisted_shape_snapshot() {
    let checked = (|| -> Option<()> {
        let dir =
            std::env::temp_dir().join(format!("symbiote-snapshot-evlog-{}", std::process::id()));
        drop(fs::remove_dir_all(&dir));
        write_event_log_snapshot_records(&dir)?;

        let lines: Vec<Value> = fs::read_to_string(dir.join(EVENT_LOG_FILE_NAME))
            .ok()?
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .collect();
        assert_eq!(lines.len(), 5);
        for line in &lines {
            assert_eq!(line["format_version"], Value::from(FormatVersion::CURRENT.as_u8()));
        }

        assert_eq!(
            sorted_object_keys(&lines[0]),
            vec!["event", "format_version", "kind", "line_digest"]
        );
        assert_eq!(lines[0]["kind"], "accepted");
        assert_eq!(sorted_object_keys(&lines[0]["event"]), vec!["depth", "id", "payload"]);

        assert_eq!(
            sorted_object_keys(&lines[1]),
            vec![
                "event",
                "expansion_identity",
                "format_version",
                "job_report_cursor",
                "kind",
                "line_digest",
                "report_digest",
                "succeeded_outcome",
            ]
        );
        assert_eq!(lines[1]["kind"], "accepted");

        assert_eq!(
            sorted_object_keys(&lines[2]),
            vec!["format_version", "id", "kind", "line_digest", "reason"]
        );
        assert_eq!(lines[2]["kind"], "rejected");

        assert_eq!(
            sorted_object_keys(&lines[3]),
            vec!["format_version", "id", "job_report_cursor", "kind", "line_digest", "reason"]
        );
        assert_eq!(lines[3]["kind"], "rejected");

        assert_eq!(
            sorted_object_keys(&lines[4]),
            vec!["format_version", "job", "kind", "line_digest", "next_expected"]
        );
        assert_eq!(lines[4]["kind"], "report_cursor");

        drop(fs::remove_dir_all(&dir));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn context_log_and_snapshot_persisted_shape_snapshot() {
    let checked = (|| -> Option<()> {
        let dir =
            std::env::temp_dir().join(format!("symbiote-snapshot-ctx-{}", std::process::id()));
        drop(fs::remove_dir_all(&dir));
        fs::create_dir_all(&dir).ok()?;

        let (mut ctx_log, mut store) = FileContextLog::<String>::open(&dir).ok()?;
        let ctx = Context::try_new(vec!["snapshot-item".to_owned()]).ok()?;
        let id = store.intern(ctx.clone()).ok()?;
        ctx_log.persist_context(id, &ctx).ok()?;
        ctx_log.persist_watermark(store.next_id()).ok()?;
        drop(ctx_log);

        let snap_path = dir.join(CONTEXTS_FILE_NAME);
        save_context_store(&snap_path, &store).ok()?;

        let log_lines: Vec<Value> = fs::read_to_string(dir.join(CONTEXT_LOG_FILE_NAME))
            .ok()?
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .collect();
        assert_eq!(log_lines.len(), 2);
        assert_eq!(
            sorted_object_keys(&log_lines[0]),
            vec!["context", "format_version", "id", "kind", "line_digest"]
        );
        assert_eq!(log_lines[0]["kind"], "entry");
        assert_eq!(log_lines[0]["format_version"], Value::from(FormatVersion::CURRENT.as_u8()));

        assert_eq!(
            sorted_object_keys(&log_lines[1]),
            vec!["format_version", "kind", "line_digest", "next_id"]
        );
        assert_eq!(log_lines[1]["kind"], "watermark");
        assert_eq!(log_lines[1]["format_version"], Value::from(FormatVersion::CURRENT.as_u8()));

        let snap: Value = serde_json::from_slice(&fs::read(&snap_path).ok()?).ok()?;
        assert_eq!(sorted_object_keys(&snap), vec!["entries", "format_version", "next_id"]);
        assert_eq!(snap["format_version"], Value::from(FormatVersion::CURRENT.as_u8()));
        assert_eq!(sorted_object_keys(&snap["entries"][0]), vec!["context", "id"]);

        drop(fs::remove_dir_all(&dir));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn producer_descriptor_persisted_shape_snapshot() {
    let checked = (|| -> Option<()> {
        let minimal = ProducerDescriptor::new(
            ProviderName::try_new("codex".to_owned()).ok()?,
            None,
            None,
            None,
        );
        let min_bytes = minimal.encode_canonical_json();
        assert_eq!(serde_json::to_vec(&minimal).ok(), Some(min_bytes.clone()));
        let min_val: Value = serde_json::from_slice(&min_bytes).ok()?;
        assert_eq!(sorted_object_keys(&min_val), vec!["format_version", "provider"]);
        assert_eq!(min_val["format_version"], Value::from(FormatVersion::CURRENT.as_u8()));

        let full = ProducerDescriptor::new(
            ProviderName::try_new("codex".to_owned()).ok()?,
            Some(ModelName::try_new("gpt-5".to_owned()).ok()?),
            Some(ArtifactDigest::from_bytes(b"standing-policy").ok()?),
            Some(ArtifactDigest::from_bytes(b"rendered-prompt").ok()?),
        )
        .with_pattern(ProducerPatternRef::new(
            PatternId::try_new("remediation".to_owned()).ok()?,
            PatternVersion::const_new::<1>(),
        ));
        let full_bytes = full.encode_canonical_json();
        assert_eq!(serde_json::to_vec(&full).ok(), Some(full_bytes.clone()));
        let full_val: Value = serde_json::from_slice(&full_bytes).ok()?;
        assert_eq!(
            sorted_object_keys(&full_val),
            vec![
                "format_version",
                "instruction_digest",
                "model",
                "pattern",
                "prompt_digest",
                "provider",
            ]
        );
        assert_eq!(full_val["format_version"], Value::from(FormatVersion::CURRENT.as_u8()));
        assert_eq!(sorted_object_keys(&full_val["pattern"]), vec!["id", "version"]);
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

const FORMAT_V3_SCHEMA_MANIFEST: &str = include_str!("../fixtures/format_v3.schema.json");

fn live_closed_set_wire_values<E: ClosedSet + serde::Serialize>() -> Option<Vec<String>> {
    let mut values = Vec::with_capacity(E::members().len());
    for member in E::members() {
        let serialized = serde_json::to_value(member).ok()?;
        let wire = serialized.as_str()?;
        assert_eq!(wire, member.as_str());
        values.push(wire.to_owned());
    }
    Some(values)
}

fn assert_closed_set_variants_exhaustive() {
    for member in PersistedArtifactKind::members() {
        match member {
            PersistedArtifactKind::EventLog
            | PersistedArtifactKind::ContextLog
            | PersistedArtifactKind::ContextSnapshot
            | PersistedArtifactKind::PlanBindings
            | PersistedArtifactKind::ProducerDescriptor => {}
        }
    }
    for member in PortKind::members() {
        match member {
            PortKind::Dependency | PortKind::Control => {}
        }
    }
    for member in CompositeEntryRejectionReason::members() {
        match member {
            CompositeEntryRejectionReason::ContextLimitExceeded
            | CompositeEntryRejectionReason::RecordTooLarge
            | CompositeEntryRejectionReason::InvalidRecord => {}
        }
    }
    for member in FailureKind::members() {
        match member {
            FailureKind::CapabilityError
            | FailureKind::ValidationRejected
            | FailureKind::TimedOut
            | FailureKind::Cancelled => {}
        }
    }
    for member in RetrySafetyKind::members() {
        match member {
            RetrySafetyKind::TypedSemantics | RetrySafetyKind::ExplicitPolicy => {}
        }
    }
    for member in SpliceRejectionReason::members() {
        match member {
            SpliceRejectionReason::UnknownTargetTransition
            | SpliceRejectionReason::PlaceLimitExceeded
            | SpliceRejectionReason::TransitionLimitExceeded
            | SpliceRejectionReason::OutputPortLimitExceeded
            | SpliceRejectionReason::TerminalInDegreeExceeded
            | SpliceRejectionReason::RevisionSpaceExhausted
            | SpliceRejectionReason::InvalidTargetOutputs => {}
        }
    }
}

fn infer_recursive_shape(value: &Value, parent_key: Option<&str>) -> Value {
    match value {
        Value::Null => Value::String("null".to_owned()),
        Value::Bool(_) => Value::String("boolean".to_owned()),
        Value::Number(num) => {
            if parent_key == Some("format_version") {
                json!({ "const": num, "type": "integer" })
            } else {
                Value::String("integer".to_owned())
            }
        }
        Value::String(text) => {
            if parent_key == Some("kind") {
                json!({ "const": text, "type": "string" })
            } else {
                Value::String("string".to_owned())
            }
        }
        Value::Array(items) => {
            let mut seen = BTreeMap::new();
            for item in items {
                let shape = infer_recursive_shape(item, None);
                if let Ok(key) = serde_json::to_string(&shape) {
                    drop(seen.insert(key, shape));
                }
            }
            json!({
                "items": seen.into_values().collect::<Vec<_>>(),
                "type": "array",
            })
        }
        Value::Object(map) => {
            let mut fields = Map::new();
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            for key in keys {
                if let Some(val) = map.get(key) {
                    drop(fields.insert(key.clone(), infer_recursive_shape(val, Some(key))));
                }
            }
            json!({
                "fields": fields,
                "type": "object",
            })
        }
    }
}

fn build_rich_workflow() -> Option<WorkflowNet<CapabilityId, GuardTag>> {
    let inner = sequence(vec![CapabilityId::const_new::<2>()]).ok()?;
    let p1 = PlaceId::const_new::<1>();
    let p2 = PlaceId::const_new::<2>();
    let p3 = PlaceId::const_new::<3>();
    let p4 = PlaceId::const_new::<4>();
    let p5 = PlaceId::const_new::<5>();
    let t1 = Transition::try_atomic(
        TransitionId::const_new::<1>(),
        vec![InputPort::dependency(p1, None)],
        vec![p2, p3],
        CapabilityId::const_new::<1>(),
    )
    .ok()?;
    let t2 = Transition::try_composite(
        TransitionId::const_new::<2>(),
        vec![
            InputPort::dependency(p2, Some(GuardTag::const_new::<1>())),
            InputPort::control(p3, Some(GuardTag::const_new::<2>())),
        ],
        vec![p4, p5],
        inner,
    )
    .ok()?;
    let net = PetriNet::try_new(vec![p1, p2, p3, p4, p5], vec![t1, t2]).ok()?;
    WorkflowNet::try_new(net, p1, p4, vec![p5]).ok()
}

fn build_nested_enum_shapes() -> Option<Map<String, Value>> {
    let mut enums = Map::new();

    let exp_samples = [
        ExpansionProposalIdentity::None,
        ExpansionProposalIdentity::Inline,
        ExpansionProposalIdentity::PatternRef {
            id: PatternId::try_new("remediation".to_owned()).ok()?,
            version: None,
        },
        ExpansionProposalIdentity::PatternRef {
            id: PatternId::try_new("remediation".to_owned()).ok()?,
            version: Some(PatternVersion::const_new::<1>()),
        },
    ];
    let mut exp_shapes = Vec::new();
    for sample in &exp_samples {
        match sample {
            ExpansionProposalIdentity::None
            | ExpansionProposalIdentity::Inline
            | ExpansionProposalIdentity::PatternRef { .. } => {}
        }
        exp_shapes.push(infer_recursive_shape(&serde_json::to_value(sample).ok()?, None));
    }
    drop(enums.insert("ExpansionProposalIdentity".to_owned(), Value::Array(exp_shapes)));

    let mut evidence_shapes = Vec::new();
    for kind in RetrySafetyKind::members() {
        let ev = match kind {
            RetrySafetyKind::TypedSemantics => {
                RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<1>())
            }
            RetrySafetyKind::ExplicitPolicy => {
                RetrySafetyEvidence::explicit_policy(RetryWitnessId::const_new::<1>())
            }
        };
        evidence_shapes.push(infer_recursive_shape(&serde_json::to_value(ev).ok()?, None));
    }
    drop(enums.insert("RetrySafetyEvidence".to_owned(), Value::Array(evidence_shapes)));

    let atomic_wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
    let comp_wf = composite_step(atomic_wf.clone()).ok()?;
    let atomic_body =
        serde_json::to_value(&atomic_wf).ok()?["net"]["transitions"][0]["body"].clone();
    let comp_body = serde_json::to_value(&comp_wf).ok()?["net"]["transitions"][0]["body"].clone();
    drop(enums.insert(
        "TransitionBody".to_owned(),
        Value::Array(vec![
            infer_recursive_shape(&atomic_body, None),
            infer_recursive_shape(&comp_body, None),
        ]),
    ));

    Some(enums)
}

fn build_exhaustive_fact_manifest_samples() -> Option<Vec<Fact>> {
    let wf = build_rich_workflow()?;
    let ev1 = EventId::try_new(1, 1).ok()?;
    let ev2 = EventId::try_new(1, 2).ok()?;
    let tok = KernelToken::new(ev1, ContextId::const_new::<1>(), GuardTag::const_new::<1>());
    let salt = SessionRunSalt::try_new(NonZeroU64::new(7)?).ok()?;
    let digest = ArtifactDigest::from_bytes(b"manifest-producer-descriptor").ok()?;

    let mut samples = build_structural_fact_samples(&wf, ev1, tok, salt);
    samples.push(Fact::JobCreated {
        scope: ROOT_SCOPE_ID,
        revision: INITIAL_REVISION_ID,
        job: JobId::const_new::<2>(),
        transition: TransitionId::const_new::<1>(),
        input_tokens: PortKind::members().iter().map(|&kind| (kind, tok)).collect(),
        causes: vec![ev1],
    });
    for &reason in CompositeEntryRejectionReason::members() {
        samples.push(Fact::CompositeEntryRejected {
            parent_scope: ROOT_SCOPE_ID,
            parent_revision: INITIAL_REVISION_ID,
            transition: TransitionId::const_new::<1>(),
            consumed_tokens: vec![tok],
            reason,
            causes: vec![ev1],
        });
    }
    append_lifecycle_and_splice_manifest_samples(&mut samples, wf, ev1, ev2, digest);
    Some(samples)
}

fn append_lifecycle_and_splice_manifest_samples(
    samples: &mut Vec<Fact>,
    wf: WorkflowNet<CapabilityId, GuardTag>,
    ev1: EventId,
    ev2: EventId,
    digest: ArtifactDigest,
) {
    samples.extend([
        Fact::JobSubmitted {
            job: JobId::const_new::<1>(),
            deadline_epoch_ms: None,
            producer_descriptor_id: None,
            consumed_guidance_count: None,
            causes: vec![ev1],
        },
        Fact::JobSubmitted {
            job: JobId::const_new::<1>(),
            deadline_epoch_ms: Some(EpochMillis::from_millis(1_700_000_000_000)),
            producer_descriptor_id: Some(digest),
            consumed_guidance_count: Some(ConsumedGuidanceCount::const_new::<2>()),
            causes: vec![ev1],
        },
        Fact::JobRunning { job: JobId::const_new::<1>(), causes: vec![ev1] },
        Fact::JobInDoubt { job: JobId::const_new::<1>(), causes: vec![ev1] },
    ]);
    for kind in RetrySafetyKind::members() {
        let evidence = match kind {
            RetrySafetyKind::TypedSemantics => {
                RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<1>())
            }
            RetrySafetyKind::ExplicitPolicy => {
                RetrySafetyEvidence::explicit_policy(RetryWitnessId::const_new::<2>())
            }
        };
        samples.push(Fact::RetryEvidenceRecorded {
            job: JobId::const_new::<1>(),
            evidence,
            causes: vec![ev1],
        });
    }
    samples.extend([
        Fact::JobRetried {
            superseded: JobId::const_new::<1>(),
            replacement: JobId::const_new::<2>(),
            evidence_event: ev2,
            causes: vec![ev1, ev2],
        },
        Fact::CancelRequested { job: JobId::const_new::<1>(), causes: vec![ev1] },
        Fact::CancelAcknowledged { job: JobId::const_new::<1>(), causes: vec![ev1] },
        Fact::JobSucceeded {
            job: JobId::const_new::<1>(),
            outcome: GuardTag::const_new::<1>(),
            output_context_id: ContextId::const_new::<2>(),
            proposed_expansion: None,
            causes: vec![ev1],
        },
        Fact::JobSucceeded {
            job: JobId::const_new::<1>(),
            outcome: GuardTag::const_new::<1>(),
            output_context_id: ContextId::const_new::<2>(),
            proposed_expansion: Some(wf),
            causes: vec![ev1],
        },
    ]);
    for &reason in FailureKind::members() {
        samples.push(Fact::JobFailed { job: JobId::const_new::<1>(), reason, causes: vec![ev1] });
    }
    samples.extend([
        Fact::JobCancelled { job: JobId::const_new::<1>(), causes: vec![ev1] },
        Fact::LateNotificationRecorded {
            job: JobId::const_new::<1>(),
            detail: "late".to_owned(),
            causes: vec![ev1],
        },
        Fact::SpliceAdmitted {
            scope: ROOT_SCOPE_ID,
            source_result_event: ev2,
            new_revision: RevisionId::const_new::<2>(),
            causes: vec![ev2],
        },
    ]);
    for &reason in SpliceRejectionReason::members() {
        samples.push(Fact::SpliceRejected {
            scope: ROOT_SCOPE_ID,
            source_result_event: ev2,
            reason,
            causes: vec![ev2],
        });
    }
    append_session_and_steering_manifest_samples(samples, ev1, ev2);
}

fn append_session_and_steering_manifest_samples(
    samples: &mut Vec<Fact>,
    ev1: EventId,
    ev2: EventId,
) {
    let s42 = SessionId::const_new::<42>();
    samples.push(Fact::AdmissionsPaused { session: None, causes: vec![ev1] });
    samples.push(Fact::AdmissionsPaused { session: Some(s42), causes: vec![ev1] });
    samples.push(Fact::AdmissionsResumed { session: None, causes: vec![ev2] });
    samples.push(Fact::AdmissionsResumed { session: Some(s42), causes: vec![ev2] });
    if let Ok(guidance) = SteeringGuidance::try_new("focus".to_owned()) {
        samples.push(Fact::SteeringGuidanceQueued {
            session: None,
            guidance: guidance.clone(),
            causes: vec![ev1],
        });
        samples.push(Fact::SteeringGuidanceQueued {
            session: Some(s42),
            guidance,
            causes: vec![ev1],
        });
    }
    samples.push(Fact::SessionCompleted {
        session: s42,
        head_context_id: ContextId::const_new::<2>(),
        causes: vec![ev2],
    });
    samples.push(Fact::SessionCancelled { session: s42, causes: vec![ev2] });
    samples.push(Fact::ContextUpdated {
        session: s42,
        previous_head: ContextId::const_new::<1>(),
        context_id: ContextId::const_new::<2>(),
        causes: vec![ev1],
    });
}

fn attach_nested_closed_sets_for_fact_variant(
    entry: &mut Map<String, Value>,
    variant: &str,
) -> Option<()> {
    let nested = match variant {
        "JobCreated" => {
            Some(json!({ "input_tokens[*][0]": live_closed_set_wire_values::<PortKind>()? }))
        }
        "SessionStarted" | "JobSucceeded" => Some(json!({
            "workflow.net.transitions[*].inputs[*].kind": live_closed_set_wire_values::<PortKind>()?
        })),
        "CompositeEntryRejected" => Some(json!({
            "reason": live_closed_set_wire_values::<CompositeEntryRejectionReason>()?
        })),
        "RetryEvidenceRecorded" => Some(json!({
            "evidence.<variant>": live_closed_set_wire_values::<RetrySafetyKind>()?
        })),
        "JobFailed" => Some(json!({ "reason": live_closed_set_wire_values::<FailureKind>()? })),
        "SpliceRejected" => {
            Some(json!({ "reason": live_closed_set_wire_values::<SpliceRejectionReason>()? }))
        }
        _ => None,
    };
    if let Some(value) = nested {
        drop(entry.insert("nested_closed_sets".to_owned(), value));
    }
    Some(())
}

fn build_fact_variant_shapes() -> Option<Map<String, Value>> {
    let samples = build_exhaustive_fact_manifest_samples()?;
    let mut per_variant: BTreeMap<String, BTreeMap<String, Value>> = BTreeMap::new();
    for fact in &samples {
        let (variant_name, _) = expected_fact_shape(fact);
        let serialized = serde_json::to_value(fact).ok()?;
        let body = serialized.as_object()?.get(variant_name)?;
        let shape = infer_recursive_shape(body, None);
        let key = serde_json::to_string(&shape).ok()?;
        drop(per_variant.entry(variant_name.to_owned()).or_default().insert(key, shape));
    }
    assert_eq!(per_variant.len(), 24);

    let mut out = Map::new();
    for (variant, shapes) in per_variant {
        let mut entry = Map::new();
        drop(entry.insert("shapes".to_owned(), Value::Array(shapes.into_values().collect())));
        attach_nested_closed_sets_for_fact_variant(&mut entry, &variant)?;
        drop(out.insert(variant, Value::Object(entry)));
    }
    Some(out)
}

fn build_event_log_record_shapes() -> Option<Value> {
    let dir = std::env::temp_dir().join(format!("symbiote-manifest-evlog-{}", std::process::id()));
    drop(fs::remove_dir_all(&dir));
    let mut store = FileEventLogStore::open(&dir).ok()?;

    let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
    let mut log = EventLog::<Fact>::new();
    let ev1 = log
        .admit(
            Proposal::<Fact, ()>::new(
                EventId::try_new(1, 1).ok()?,
                Fact::SessionStarted {
                    session: SessionId::const_new::<1>(),
                    workflow: wf.clone(),
                    initial_context_id: ContextId::const_new::<1>(),
                    entry_outcome: GuardTag::const_new::<1>(),
                    run_salt: None,
                    causes: Vec::new(),
                },
            ),
            |_, _| Ok::<(), ()>(()),
        )
        .ok()?
        .clone();
    let ev2 = log
        .admit(
            Proposal::<Fact, ()>::new(
                EventId::try_new(2, 1).ok()?,
                Fact::JobSucceeded {
                    job: JobId::const_new::<1>(),
                    outcome: GuardTag::const_new::<1>(),
                    output_context_id: ContextId::const_new::<2>(),
                    proposed_expansion: Some(wf),
                    causes: vec![ev1.id()],
                },
            ),
            |_, _| Ok::<(), ()>(()),
        )
        .ok()?
        .clone();

    store.persist_accepted(&ev1).ok()?;
    let meta = AcceptedReportMetadata {
        report_digest: Some(WorkerReportDigest::from_u128(
            0x0102_0304_0506_0708_090a_0b0c_0d0e_0f10,
        )),
        expansion_identity: Some(ExpansionProposalIdentity::PatternRef {
            id: PatternId::try_new("remediation".to_owned()).ok()?,
            version: Some(PatternVersion::const_new::<1>()),
        }),
        resolved_pattern: Some((
            PatternId::try_new("remediation".to_owned()).ok()?,
            PatternVersion::const_new::<1>(),
        )),
        succeeded_outcome: Some(GuardTag::const_new::<1>()),
        job_report_cursor: Some((
            JobId::const_new::<1>(),
            JobReportCursor::Next(JobReportSeq::const_new::<2>()),
        )),
    };
    store.persist_accepted_with_metadata(&ev2, &meta).ok()?;
    store.persist_rejected(EventId::try_new(2, 2).ok()?, "stale").ok()?;
    store
        .persist_rejected_with_cursor(
            EventId::try_new(2, 3).ok()?,
            "stale-cursor",
            Some((JobId::const_new::<1>(), JobReportCursor::Next(JobReportSeq::const_new::<3>()))),
        )
        .ok()?;
    store
        .persist_job_report_cursor(
            JobId::const_new::<1>(),
            JobReportCursor::Next(JobReportSeq::const_new::<4>()),
        )
        .ok()?;
    store.persist_job_report_cursor(JobId::const_new::<1>(), JobReportCursor::Exhausted).ok()?;
    drop(store);

    let lines: Vec<Value> = fs::read_to_string(dir.join(EVENT_LOG_FILE_NAME))
        .ok()?
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .collect();
    drop(fs::remove_dir_all(&dir));

    Some(json!({
        "accepted": infer_recursive_shape(lines.first()?, None),
        "accepted_with_metadata": infer_recursive_shape(lines.get(1)?, None),
        "rejected": infer_recursive_shape(lines.get(2)?, None),
        "rejected_with_cursor": infer_recursive_shape(lines.get(3)?, None),
        "report_cursor": infer_recursive_shape(lines.get(4)?, None),
        "report_cursor_exhausted": infer_recursive_shape(lines.get(5)?, None),
    }))
}

fn build_context_record_shapes() -> Option<(Value, Value)> {
    let dir = std::env::temp_dir().join(format!("symbiote-manifest-ctx-{}", std::process::id()));
    drop(fs::remove_dir_all(&dir));
    fs::create_dir_all(&dir).ok()?;

    let (mut ctx_log, mut store) = FileContextLog::<String>::open(&dir).ok()?;
    let ctx = Context::try_new(vec!["manifest-item".to_owned()]).ok()?;
    let id = store.intern(ctx.clone()).ok()?;
    ctx_log.persist_context(id, &ctx).ok()?;
    ctx_log.persist_watermark(store.next_id()).ok()?;
    ctx_log.persist_watermark(None).ok()?;
    drop(ctx_log);

    let snap_path = dir.join(CONTEXTS_FILE_NAME);
    save_context_store(&snap_path, &store).ok()?;

    let log_lines: Vec<Value> = fs::read_to_string(dir.join(CONTEXT_LOG_FILE_NAME))
        .ok()?
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .collect();
    let snap: Value = serde_json::from_slice(&fs::read(&snap_path).ok()?).ok()?;
    drop(fs::remove_dir_all(&dir));

    let context_log = json!({
        "entry": infer_recursive_shape(log_lines.first()?, None),
        "watermark_none": infer_recursive_shape(log_lines.get(2)?, None),
        "watermark_some": infer_recursive_shape(log_lines.get(1)?, None),
    });
    let context_snapshot = infer_recursive_shape(&snap, None);
    Some((context_log, context_snapshot))
}

fn build_producer_record_shapes() -> Option<Value> {
    let minimal =
        ProducerDescriptor::new(ProviderName::try_new("codex".to_owned()).ok()?, None, None, None);
    let full = ProducerDescriptor::new(
        ProviderName::try_new("codex".to_owned()).ok()?,
        Some(ModelName::try_new("gpt-5".to_owned()).ok()?),
        Some(ArtifactDigest::from_bytes(b"standing-policy").ok()?),
        Some(ArtifactDigest::from_bytes(b"rendered-prompt").ok()?),
    )
    .with_pattern(ProducerPatternRef::new(
        PatternId::try_new("remediation".to_owned()).ok()?,
        PatternVersion::const_new::<1>(),
    ));
    let min_val: Value = serde_json::from_slice(&minimal.encode_canonical_json()).ok()?;
    let full_val: Value = serde_json::from_slice(&full.encode_canonical_json()).ok()?;
    Some(json!({
        "full": infer_recursive_shape(&full_val, None),
        "minimal": infer_recursive_shape(&min_val, None),
    }))
}

fn build_live_wire_schema_manifest() -> Option<Value> {
    assert_closed_set_variants_exhaustive();
    let (context_log, context_snapshot) = build_context_record_shapes()?;
    Some(json!({
        "closed_sets": {
            "CompositeEntryRejectionReason": live_closed_set_wire_values::<CompositeEntryRejectionReason>()?,
            "FailureKind": live_closed_set_wire_values::<FailureKind>()?,
            "PortKind": live_closed_set_wire_values::<PortKind>()?,
            "RetrySafetyKind": live_closed_set_wire_values::<RetrySafetyKind>()?,
            "SpliceRejectionReason": live_closed_set_wire_values::<SpliceRejectionReason>()?,
        },
        "format_version": FormatVersion::CURRENT.as_u8(),
        "nested_enums": build_nested_enum_shapes()?,
        "persisted_artifacts": live_closed_set_wire_values::<PersistedArtifactKind>()?,
        "records": {
            "context_log": context_log,
            "context_snapshot": context_snapshot,
            "event_log": build_event_log_record_shapes()?,
            "facts": build_fact_variant_shapes()?,
            "producer_descriptor": build_producer_record_shapes()?,
        },
    }))
}

#[test]
fn recursive_persisted_wire_schema_manifest_matches_format_version_current() {
    let checked = (|| -> Option<()> {
        let live = build_live_wire_schema_manifest()?;
        assert_eq!(live["format_version"], Value::from(FormatVersion::CURRENT.as_u8()));
        let expected: Value = serde_json::from_str(FORMAT_V3_SCHEMA_MANIFEST).ok()?;
        assert_eq!(
            live,
            expected,
            "live FormatVersion::CURRENT wire schema diverged from fixtures/format_v3.schema.json; live:\n{}",
            serde_json::to_string_pretty(&live).unwrap_or_default()
        );

        // Negative control: renaming any nested persisted closed-set wire string fails parity.
        let mut mutated_splice = live.clone();
        mutated_splice["records"]["facts"]["SpliceRejected"]["nested_closed_sets"]["reason"][4] =
            Value::String("terminal_in_degree_exceeded_renamed".to_owned());
        assert_ne!(mutated_splice, expected);

        let mut mutated_composite = live.clone();
        mutated_composite["closed_sets"]["CompositeEntryRejectionReason"][1] =
            Value::String("record_oversized".to_owned());
        assert_ne!(mutated_composite, expected);

        let mut mutated_version = live;
        mutated_version["format_version"] = Value::from(FormatVersion::CURRENT.as_u8() + 1);
        assert_ne!(mutated_version, expected);
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

const EVENT_LOG_V2_ALL_FACTS: &str = include_str!("../fixtures/event_log_v2_all_facts.jsonl");
const EVENT_LOG_V3_ALL_FACTS: &str = include_str!("../fixtures/event_log_v3_all_facts.jsonl");

fn sample_all_facts_v2_metadata() -> Option<AcceptedReportMetadata> {
    let pid = PatternId::try_new("remediation".to_owned()).ok()?;
    let v1 = PatternVersion::const_new::<1>();
    Some(AcceptedReportMetadata {
        report_digest: Some(WorkerReportDigest::from_u128(
            0xc20c_cd32_66d5_4f95_6a0f_247c_9cf1_7986,
        )),
        expansion_identity: Some(ExpansionProposalIdentity::PatternRef {
            id: pid.clone(),
            version: Some(v1),
        }),
        resolved_pattern: Some((pid, v1)),
        succeeded_outcome: Some(GuardTag::const_new::<1>()),
        job_report_cursor: Some((
            JobId::const_new::<1>(),
            JobReportCursor::Next(JobReportSeq::const_new::<2>()),
        )),
    })
}

fn build_all_facts_v2_jsonl() -> Option<String> {
    let dir = std::env::temp_dir().join(format!("symbiote-all-facts-gen-{}", std::process::id()));
    drop(fs::remove_dir_all(&dir));
    let mut store = FileEventLogStore::open(&dir).ok()?;

    let wf = build_rich_workflow()?;
    let ev1 = EventId::try_new(1, 1).ok()?;
    let ev2 = EventId::try_new(1, 2).ok()?;
    let tok = KernelToken::new(ev1, ContextId::const_new::<1>(), GuardTag::const_new::<1>());
    let salt = SessionRunSalt::try_new(NonZeroU64::new(7)?).ok()?;
    let digest = ArtifactDigest::from_bytes(b"v2-all-facts-producer-descriptor").ok()?;

    let mut facts = vec![
        Fact::SessionStarted {
            session: SessionId::const_new::<42>(),
            workflow: wf.clone(),
            initial_context_id: ContextId::const_new::<1>(),
            entry_outcome: GuardTag::const_new::<1>(),
            run_salt: Some(salt),
            causes: Vec::new(),
        },
        Fact::JobCreated {
            scope: ROOT_SCOPE_ID,
            revision: INITIAL_REVISION_ID,
            job: JobId::const_new::<1>(),
            transition: TransitionId::const_new::<1>(),
            input_tokens: PortKind::members().iter().map(|&kind| (kind, tok)).collect(),
            causes: vec![ev1],
        },
        Fact::CompositeEntered {
            parent_scope: ROOT_SCOPE_ID,
            child_scope: ScopeInstanceId::const_new::<2>(),
            parent_revision: INITIAL_REVISION_ID,
            transition: TransitionId::const_new::<2>(),
            consumed_tokens: vec![tok],
            entry_context_id: ContextId::const_new::<2>(),
            entry_outcome: GuardTag::const_new::<1>(),
            causes: vec![ev1],
        },
    ];
    for &reason in CompositeEntryRejectionReason::members() {
        facts.push(Fact::CompositeEntryRejected {
            parent_scope: ROOT_SCOPE_ID,
            parent_revision: INITIAL_REVISION_ID,
            transition: TransitionId::const_new::<2>(),
            consumed_tokens: vec![tok],
            reason,
            causes: vec![ev1],
        });
    }
    facts.push(Fact::CompositeExited {
        parent_scope: ROOT_SCOPE_ID,
        child_scope: ScopeInstanceId::const_new::<2>(),
        exit_token: tok,
        causes: vec![ev1],
    });
    append_lifecycle_and_splice_manifest_samples(&mut facts, wf, ev1, ev2, digest);

    let mut log = EventLog::<Fact>::new();
    for (idx, fact) in facts.into_iter().enumerate() {
        let seq = u64::try_from(idx + 1).ok()?;
        let has_metadata = matches!(fact, Fact::JobSucceeded { proposed_expansion: Some(_), .. });
        let producer = if has_metadata { 2 } else { 1 };
        let id = EventId::try_new(producer, seq).ok()?;
        let accepted =
            log.admit(Proposal::<Fact, ()>::new(id, fact), |_, _| Ok::<(), ()>(())).ok()?.clone();
        if has_metadata {
            let meta = sample_all_facts_v2_metadata()?;
            store.persist_accepted_with_metadata(&accepted, &meta).ok()?;
        } else {
            store.persist_accepted(&accepted).ok()?;
        }
    }
    store
        .persist_rejected_with_cursor(
            EventId::try_new(2, 1).ok()?,
            "v2-fixture-stale-report",
            Some((JobId::const_new::<1>(), JobReportCursor::Next(JobReportSeq::const_new::<3>()))),
        )
        .ok()?;
    store
        .persist_job_report_cursor(
            JobId::const_new::<1>(),
            JobReportCursor::Next(JobReportSeq::const_new::<4>()),
        )
        .ok()?;
    drop(store);

    let text = fs::read_to_string(dir.join(EVENT_LOG_FILE_NAME)).ok()?;
    drop(fs::remove_dir_all(&dir));
    Some(text)
}

fn assert_v2_all_facts_parity(loaded: &symbiote_runtime::EventLogSnapshot) -> Option<()> {
    let v2_dir = std::env::temp_dir().join(format!("symbiote-all-facts-v2-{}", std::process::id()));
    drop(fs::remove_dir_all(&v2_dir));
    fs::create_dir_all(&v2_dir).ok()?;
    fs::write(v2_dir.join(EVENT_LOG_FILE_NAME), EVENT_LOG_V2_ALL_FACTS).ok()?;
    let v2_loaded =
        SessionPersistence::open_readonly(&v2_dir).ok()?.load_readonly_event_log_snapshot().ok()?;
    assert_eq!(&v2_loaded, loaded);
    drop(fs::remove_dir_all(&v2_dir));
    Some(())
}

#[test]
fn v3_all_facts_event_log_fixture_covers_all_24_variants_and_round_trips() {
    let checked = (|| -> Option<()> {
        let expected_jsonl = build_all_facts_v2_jsonl()?;
        assert_eq!(
            EVENT_LOG_V3_ALL_FACTS, expected_jsonl,
            "fixtures/event_log_v3_all_facts.jsonl drifted from live FileEventLogStore v3 output;\nEXPECTED_ALL_FACTS_START\n{expected_jsonl}EXPECTED_ALL_FACTS_END"
        );

        let dir =
            std::env::temp_dir().join(format!("symbiote-all-facts-load-{}", std::process::id()));
        drop(fs::remove_dir_all(&dir));
        fs::create_dir_all(&dir).ok()?;
        fs::write(dir.join(EVENT_LOG_FILE_NAME), EVENT_LOG_V3_ALL_FACTS).ok()?;

        let persistence = SessionPersistence::open_readonly(&dir).ok()?;
        let (ro_loaded, tail_health) =
            persistence.load_readonly_event_log_snapshot_with_health().ok()?;
        let store = FileEventLogStore::open(&dir).ok()?;
        let loaded = store.load_snapshot().ok()?;
        assert_eq!(ro_loaded, loaded);
        assert_eq!(tail_health, LogTailHealth::Clean);

        // Legacy v2 all-facts fixture remains readable with identical replayed snapshot.
        assert_v2_all_facts_parity(&loaded)?;

        let mut seen_variants = BTreeSet::new();
        let mut seen_ports = BTreeSet::new();
        let mut seen_comp_rejects = BTreeSet::new();
        let mut seen_retry_kinds = BTreeSet::new();
        let mut seen_failures = BTreeSet::new();
        let mut seen_splice_rejects = BTreeSet::new();

        for accepted in &loaded.accepted {
            let (variant, _) = expected_fact_shape(accepted.payload());
            let _ = seen_variants.insert(variant);
            match accepted.payload() {
                Fact::JobCreated { input_tokens, .. } => {
                    for &(kind, _) in input_tokens {
                        let _ = seen_ports.insert(kind);
                    }
                }
                Fact::CompositeEntryRejected { reason, .. } => {
                    let _ = seen_comp_rejects.insert(*reason);
                }
                Fact::RetryEvidenceRecorded { evidence, .. } => {
                    let _ = seen_retry_kinds.insert(evidence.kind());
                }
                Fact::JobFailed { reason, .. } => {
                    let _ = seen_failures.insert(*reason);
                }
                Fact::SpliceRejected { reason, .. } => {
                    let _ = seen_splice_rejects.insert(*reason);
                }
                _ => {}
            }
        }

        assert_eq!(seen_variants.len(), 24);
        assert_eq!(seen_ports.len(), PortKind::members().len());
        assert_eq!(seen_comp_rejects.len(), CompositeEntryRejectionReason::members().len());
        assert_eq!(seen_retry_kinds.len(), RetrySafetyKind::members().len());
        assert_eq!(seen_failures.len(), FailureKind::members().len());
        assert_eq!(seen_splice_rejects.len(), SpliceRejectionReason::members().len());
        assert_eq!(loaded.rejected.len(), 1);
        assert_eq!(
            store.job_report_cursors().get(&JobId::const_new::<1>()),
            Some(&JobReportCursor::Next(JobReportSeq::const_new::<4>()))
        );

        // Round-trip every decoded record back through a fresh FileEventLogStore.
        let rt_dir =
            std::env::temp_dir().join(format!("symbiote-all-facts-rt-{}", std::process::id()));
        drop(fs::remove_dir_all(&rt_dir));
        let mut rt_store = FileEventLogStore::open(&rt_dir).ok()?;
        for accepted in &loaded.accepted {
            if let Some(meta) = store.accepted_report_metadata(accepted.id()) {
                rt_store.persist_accepted_with_metadata(accepted, &meta).ok()?;
            } else {
                rt_store.persist_accepted(accepted).ok()?;
            }
        }
        for (id, reason) in store.rejected_reasons() {
            rt_store
                .persist_rejected_with_cursor(
                    *id,
                    reason,
                    Some((
                        JobId::const_new::<1>(),
                        JobReportCursor::Next(JobReportSeq::const_new::<3>()),
                    )),
                )
                .ok()?;
        }
        for (job, next_expected) in store.job_report_cursors() {
            rt_store.persist_job_report_cursor(job, next_expected).ok()?;
        }
        let reloaded = rt_store.load_snapshot().ok()?;
        assert_eq!(reloaded, loaded);
        assert_eq!(rt_store.job_report_cursors(), store.job_report_cursors());

        drop(fs::remove_dir_all(&dir));
        drop(fs::remove_dir_all(&rt_dir));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

const PRODUCER_DESCRIPTOR_V0_FIXTURE: &str =
    include_str!("../fixtures/producer_descriptor_v0.json");
const PRODUCER_DESCRIPTOR_V1_FIXTURE: &str =
    include_str!("../fixtures/producer_descriptor_v1.json");
const PRODUCER_DESCRIPTOR_V2_FIXTURE: &str =
    include_str!("../fixtures/producer_descriptor_v2.json");
const PRODUCER_DESCRIPTOR_V2_SHA256_FIXTURE: &str =
    include_str!("../fixtures/producer_descriptor_v2_sha256.json");
const PRODUCER_DESCRIPTOR_V3_FIXTURE: &str =
    include_str!("../fixtures/producer_descriptor_v3.json");
const PRODUCER_DESCRIPTOR_V3_SHA256_FIXTURE: &str =
    include_str!("../fixtures/producer_descriptor_v3_sha256.json");

#[test]
fn producer_descriptor_fixtures_preserve_v0_v1_v2_v3_compatibility_and_support_sha256_fail_closed()
{
    let checked = (|| -> Option<()> {
        let v0 = ProducerDescriptor::decode_json(PRODUCER_DESCRIPTOR_V0_FIXTURE.as_bytes()).ok()?;
        let v1 = ProducerDescriptor::decode_json(PRODUCER_DESCRIPTOR_V1_FIXTURE.as_bytes()).ok()?;
        let v2 = ProducerDescriptor::decode_json(PRODUCER_DESCRIPTOR_V2_FIXTURE.as_bytes()).ok()?;
        let v2_sha =
            ProducerDescriptor::decode_json(PRODUCER_DESCRIPTOR_V2_SHA256_FIXTURE.as_bytes())
                .ok()?;
        let v3 = ProducerDescriptor::decode_json(PRODUCER_DESCRIPTOR_V3_FIXTURE.as_bytes()).ok()?;
        let v3_sha =
            ProducerDescriptor::decode_json(PRODUCER_DESCRIPTOR_V3_SHA256_FIXTURE.as_bytes())
                .ok()?;

        assert_eq!(v0.format_version(), FormatVersion::LEGACY_V0);
        assert_eq!(v1.format_version(), FormatVersion::V1);
        assert_eq!(v2.format_version(), FormatVersion::V2);
        assert_eq!(v2_sha.format_version(), FormatVersion::V2);
        assert_eq!(v3.format_version(), FormatVersion::CURRENT);
        assert_eq!(v3_sha.format_version(), FormatVersion::CURRENT);
        assert!(!v0.instruction_digest()?.is_labeled());
        assert!(!v1.instruction_digest()?.is_labeled());
        assert!(!v2.prompt_digest()?.is_labeled());
        assert!(v2_sha.instruction_digest()?.is_cryptographic());
        assert!(v2_sha.prompt_digest()?.is_cryptographic());
        assert!(v2_sha.instruction_digest()?.verify_bytes(b"standing-policy-v2"));
        assert!(v2_sha.prompt_digest()?.verify_bytes(b"rendered-prompt-v2"));
        assert_eq!(
            ProducerDescriptor::decode_canonical_json(
                PRODUCER_DESCRIPTOR_V2_SHA256_FIXTURE.as_bytes()
            )
            .ok(),
            Some(v2_sha)
        );
        assert!(v3_sha.instruction_digest()?.is_cryptographic());
        assert!(v3_sha.prompt_digest()?.is_cryptographic());
        assert_eq!(
            ProducerDescriptor::decode_canonical_json(
                PRODUCER_DESCRIPTOR_V3_SHA256_FIXTURE.as_bytes()
            )
            .ok(),
            Some(v3_sha)
        );

        // Unknown prefixes fail closed.
        for unknown in [
            r#"{"format_version":2,"provider":"codex","prompt_digest":"md5:0123456789abcdef0123456789abcdef"}"#,
            r#"{"format_version":2,"provider":"codex","prompt_digest":"sha1:0123456789abcdef0123456789abcdef01234567"}"#,
            r#"{"format_version":2,"provider":"codex","prompt_digest":"blake2:14a49c0f5709b07fec5f64b88a2d176f892f583e87f632d9b2f79950b9f08e34"}"#,
        ] {
            assert!(ProducerDescriptor::decode_json(unknown.as_bytes()).is_err());
            assert!(ProducerDescriptor::decode_canonical_json(unknown.as_bytes()).is_err());
        }
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

const BABL_SIGNAL_LOG_V1_FIXTURE: &str = include_str!("../fixtures/babl_signal_log_v1.jsonl");
const BABL_SIGNAL_LOG_V2_UNSUPPORTED_FIXTURE: &str =
    include_str!("../fixtures/babl_signal_log_v2_unsupported.jsonl");

#[test]
fn babl_signal_log_v1_golden_fixture_locks_shape_and_rejects_v2() {
    let checked = (|| -> Option<()> {
        let log = symbiote_runtime::decode_babl_signal_log(BABL_SIGNAL_LOG_V1_FIXTURE).ok()?;
        assert_eq!(log.len(), 5);
        for (line, accepted) in BABL_SIGNAL_LOG_V1_FIXTURE.lines().zip(log.accepted().iter()) {
            let val: Value = serde_json::from_str(line).ok()?;
            assert_eq!(
                sorted_object_keys(&val),
                vec!["depth", "event", "event_id", "format_version"]
            );
            assert_eq!(val["format_version"], Value::from(1));
            assert_eq!(val["event"]["format_version"], Value::from(1));
            assert_eq!(val["event"]["status"], Value::from("observed"));
            let reencoded = symbiote_runtime::encode_babl_signal_record(accepted);
            let reparsed = symbiote_runtime::decode_babl_signal_record(&reencoded, 1).ok()?;
            assert_eq!(reparsed.event(), accepted.payload());
            assert_eq!(reparsed.depth(), accepted.depth());
        }
        assert!(
            symbiote_runtime::decode_babl_signal_log(BABL_SIGNAL_LOG_V2_UNSUPPORTED_FIXTURE)
                .is_err()
        );
        Some(())
    })();
    assert_eq!(checked, Some(()));
}
