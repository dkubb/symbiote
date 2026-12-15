//! Persisted-shape snapshot tests locking durable `FormatVersion` 2 wire schemas.
//!
//! Any addition, removal, or rename of serialized durable fields or `Fact` variants
//! fails these tests loudly until `FormatVersion` is bumped and the snapshots updated.

#![forbid(unsafe_code)]

use core::num::NonZeroU64;
use std::collections::BTreeSet;
use std::fs;

use serde_json::Value;
use symbiote_atlas::{ModelName, PatternId, PatternVersion, sequence};
use symbiote_context::{Context, ContextId};
use symbiote_event_log::{EventId, EventLog, Proposal};
use symbiote_kernel::{
    ArtifactDigest, CapabilityId, CompositeEntryRejectionReason, EpochMillis, Fact, FailureKind,
    INITIAL_REVISION_ID, JobId, KernelToken, ROOT_SCOPE_ID, RetrySafetyEvidence, RetryWitnessId,
    RevisionId, ScopeInstanceId, SessionId, SessionRunSalt, SpliceRejectionReason,
};
use symbiote_petri::{GuardTag, PortKind, TransitionId};
use symbiote_runtime::{
    AcceptedReportMetadata, CONTEXT_LOG_FILE_NAME, CONTEXTS_FILE_NAME, ContextStoreSink,
    EVENT_LOG_FILE_NAME, EventLogStore, ExpansionProposalIdentity, FileContextLog,
    FileEventLogStore, FormatVersion, JobReportSeq, ProducerDescriptor, ProducerPatternRef,
    ProviderName, WorkerReportDigest, save_context_store,
};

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
        Fact::JobSubmitted { deadline_epoch_ms, producer_descriptor_id, .. } => {
            let mut keys = vec!["causes", "job"];
            if deadline_epoch_ms.is_some() {
                keys.push("deadline_epoch_ms");
            }
            if producer_descriptor_id.is_some() {
                keys.push("producer_descriptor_id");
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
            causes: vec![ev1],
        },
        Fact::JobSubmitted {
            job: JobId::const_new::<1>(),
            deadline_epoch_ms: Some(EpochMillis::from_millis(1_700_000_000_000)),
            producer_descriptor_id: Some(digest),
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
    ]);
    Some(samples)
}

#[test]
fn format_version_current_is_locked_at_v2() {
    assert_eq!(FormatVersion::LEGACY_V0.as_u16(), 0);
    assert_eq!(FormatVersion::V1.as_u16(), 1);
    assert_eq!(FormatVersion::CURRENT.as_u16(), 2);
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
        assert_eq!(seen_variants.len(), 18);
    });
    assert_eq!(checked, Some(()));
}

#[test]
fn event_log_record_persisted_shape_snapshot() {
    let checked = (|| -> Option<()> {
        let dir =
            std::env::temp_dir().join(format!("symbiote-snapshot-evlog-{}", std::process::id()));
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
                        workflow: wf,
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
                    EventId::try_new(1, 2).ok()?,
                    Fact::JobRunning { job: JobId::const_new::<1>(), causes: vec![ev1.id()] },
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
            succeeded_outcome: Some(GuardTag::const_new::<1>()),
            job_report_cursor: Some((JobId::const_new::<1>(), JobReportSeq::const_new::<2>())),
        };
        store.persist_accepted_with_metadata(&ev2, &meta).ok()?;
        store.persist_rejected(EventId::try_new(2, 1).ok()?, "stale").ok()?;
        store
            .persist_rejected_with_cursor(
                EventId::try_new(2, 2).ok()?,
                "stale-cursor",
                Some((JobId::const_new::<1>(), JobReportSeq::const_new::<3>())),
            )
            .ok()?;
        store
            .persist_job_report_cursor(JobId::const_new::<1>(), JobReportSeq::const_new::<4>())
            .ok()?;
        drop(store);

        let lines: Vec<Value> = fs::read_to_string(dir.join(EVENT_LOG_FILE_NAME))
            .ok()?
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .collect();
        assert_eq!(lines.len(), 5);
        for line in &lines {
            assert_eq!(line["format_version"], Value::from(FormatVersion::CURRENT.as_u16()));
        }

        assert_eq!(sorted_object_keys(&lines[0]), vec!["event", "format_version", "kind"]);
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
                "report_digest",
                "succeeded_outcome",
            ]
        );
        assert_eq!(lines[1]["kind"], "accepted");

        assert_eq!(sorted_object_keys(&lines[2]), vec!["format_version", "id", "kind", "reason"]);
        assert_eq!(lines[2]["kind"], "rejected");

        assert_eq!(
            sorted_object_keys(&lines[3]),
            vec!["format_version", "id", "job_report_cursor", "kind", "reason"]
        );
        assert_eq!(lines[3]["kind"], "rejected");

        assert_eq!(
            sorted_object_keys(&lines[4]),
            vec!["format_version", "job", "kind", "next_expected"]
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
            vec!["context", "format_version", "id", "kind"]
        );
        assert_eq!(log_lines[0]["kind"], "entry");
        assert_eq!(log_lines[0]["format_version"], Value::from(FormatVersion::CURRENT.as_u16()));

        assert_eq!(sorted_object_keys(&log_lines[1]), vec!["format_version", "kind", "next_id"]);
        assert_eq!(log_lines[1]["kind"], "watermark");
        assert_eq!(log_lines[1]["format_version"], Value::from(FormatVersion::CURRENT.as_u16()));

        let snap: Value = serde_json::from_slice(&fs::read(&snap_path).ok()?).ok()?;
        assert_eq!(sorted_object_keys(&snap), vec!["entries", "format_version", "next_id"]);
        assert_eq!(snap["format_version"], Value::from(FormatVersion::CURRENT.as_u16()));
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
        assert_eq!(min_val["format_version"], Value::from(FormatVersion::CURRENT.as_u16()));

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
        assert_eq!(full_val["format_version"], Value::from(FormatVersion::CURRENT.as_u16()));
        assert_eq!(sorted_object_keys(&full_val["pattern"]), vec!["id", "version"]);
        Some(())
    })();
    assert_eq!(checked, Some(()));
}
