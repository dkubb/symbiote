use std::collections::BTreeMap;

use symbiote_context::ContextId;
use symbiote_event_log::{Accepted, EventId, Proposal};
use symbiote_kernel::{CapabilityId, Command, ExecutionState, Fact, FailureKind, JobId, SessionId};
use symbiote_petri::{
    GuardTag, InputPort, PetriNet, PlaceId, Transition, TransitionId, WorkflowNet,
};

use super::{
    AcceptedReportMetadata, EventLogSnapshot, EventLogStore, ExpansionProposalIdentity,
    InMemoryEventLogStore, StoreCausalViolation, StoreContextIntegrityError, StoreError,
};
use crate::domain::{
    CorruptLogReason, InvalidRecordReason, JobReportCursor, JobReportSeq, PersistedArtifactKind,
    StoreCapacityResource, StoreCausalRefusalKind, StoreErrorKind, StoreFailureClass,
    StoreIdentityTarget, StoreIoErrorKind, StoreIoOp, StoreKind, StorePathError,
    StoreRollbackPhase, StoreUnsupportedOperation, WorkerReportDigest,
};
use crate::worker::ExpansionProposal;

fn sample_workflow() -> Option<WorkflowNet<CapabilityId, GuardTag>> {
    let p1 = PlaceId::const_new::<1>();
    let p2 = PlaceId::const_new::<2>();
    let t1 = TransitionId::const_new::<1>();
    let tr = Transition::try_atomic(
        t1,
        vec![InputPort::dependency(p1, None)],
        vec![p2],
        CapabilityId::const_new::<1>(),
    )
    .ok()?;
    let net = PetriNet::try_new(vec![p1, p2], vec![tr]).ok()?;
    WorkflowNet::try_new(net, p1, p2, Vec::new()).ok()
}

fn sample_accepted(seq: u64) -> Option<Accepted<Fact>> {
    let workflow = sample_workflow()?;
    let id = EventId::try_new(1, seq).ok()?;
    let mut state = ExecutionState::new();
    state
        .apply(Proposal::new(
            id,
            Command::StartSession {
                session: SessionId::const_new::<1>(),
                workflow,
                initial_context_id: ContextId::const_new::<1>(),
                entry_outcome: GuardTag::const_new::<1>(),
                run_salt: None,
            },
        ))
        .ok()
}

fn sample_worker_fact(seq: u64, fact: Fact) -> Option<Accepted<Fact>> {
    let id = EventId::try_new(2, seq).ok()?;
    let mut log = symbiote_event_log::EventLog::<Fact>::new();
    log.admit(Proposal::<Fact, ()>::new(id, fact), |_, _| Ok::<(), ()>(())).ok()
}

fn sample_worker_succeeded(
    seq: u64,
    job: JobId,
    outcome: GuardTag,
    with_expansion: bool,
) -> Option<Accepted<Fact>> {
    let wf = sample_workflow()?;
    sample_worker_fact(
        seq,
        Fact::JobSucceeded {
            job,
            outcome,
            output_context_id: ContextId::const_new::<2>(),
            proposed_expansion: with_expansion.then_some(wf),
            causes: Vec::new(),
        },
    )
}

mod event_log_store {
    use super::*;

    struct MinimalStore {
        accepted: Vec<EventId>,
        rejected: Vec<(EventId, String)>,
    }

    impl EventLogStore for MinimalStore {
        fn load_snapshot(&self) -> Result<EventLogSnapshot, StoreError> {
            Ok(EventLogSnapshot::new())
        }

        fn persist_accepted(&mut self, event: &Accepted<Fact>) -> Result<(), StoreError> {
            self.accepted.push(event.id());
            Ok(())
        }

        fn persist_rejected(&mut self, id: EventId, reason: &str) -> Result<(), StoreError> {
            self.rejected.push((id, reason.to_owned()));
            Ok(())
        }
    }

    mod persist_accepted_with_metadata {
        use super::*;

        #[test]
        fn delegates_empty_metadata_and_fails_closed_on_non_empty_metadata() {
            let checked = (|| -> Option<()> {
                let ev = sample_accepted(1)?;
                let succ = sample_worker_succeeded(
                    1,
                    JobId::const_new::<1>(),
                    GuardTag::const_new::<1>(),
                    false,
                )?;
                let mut store = MinimalStore { accepted: Vec::new(), rejected: Vec::new() };
                assert_eq!(
                    store.persist_accepted_with_metadata(&ev, &AcceptedReportMetadata::default()),
                    Ok(())
                );
                assert_eq!(store.accepted, vec![ev.id()]);

                let non_empty = AcceptedReportMetadata {
                    report_digest: Some(WorkerReportDigest::from_u128(7)),
                    ..AcceptedReportMetadata::default()
                };
                assert_eq!(
                    store.persist_accepted_with_metadata(&succ, &non_empty),
                    Err(StoreError::UnsupportedOperation(
                        StoreUnsupportedOperation::AcceptedReportMetadata
                    ))
                );
                assert_eq!(store.accepted, vec![ev.id()]);
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }

    mod accepted_report_metadata {
        use super::*;

        #[test]
        fn defaults_to_none_on_minimal_store() {
            let checked = EventId::try_new(2, 1).ok().map(|id| {
                let store = MinimalStore { accepted: Vec::new(), rejected: Vec::new() };
                assert_eq!(store.accepted_report_metadata(id), None);
            });
            assert_eq!(checked, Some(()));
        }
    }

    mod persist_rejected_with_cursor {
        use super::*;

        #[test]
        fn delegates_none_cursor_and_fails_closed_on_some_cursor() {
            let checked = EventId::try_new(2, 1).ok().map(|rej| {
                let j1 = JobId::const_new::<1>();
                let c2 = JobReportCursor::Next(JobReportSeq::const_new::<2>());
                let mut store = MinimalStore { accepted: Vec::new(), rejected: Vec::new() };
                assert_eq!(store.persist_rejected_with_cursor(rej, "refused", None), Ok(()));
                assert_eq!(store.rejected, vec![(rej, "refused".to_owned())]);
                assert_eq!(
                    store.persist_rejected_with_cursor(rej, "refused", Some((j1, c2))),
                    Err(StoreError::UnsupportedOperation(
                        StoreUnsupportedOperation::RejectedReportCursor
                    ))
                );
                assert_eq!(store.rejected.len(), 1);
            });
            assert_eq!(checked, Some(()));
        }
    }

    mod persist_job_report_cursor {
        use super::*;

        #[test]
        fn fails_closed_on_minimal_store() {
            let mut store = MinimalStore { accepted: Vec::new(), rejected: Vec::new() };
            assert_eq!(
                store.persist_job_report_cursor(
                    JobId::const_new::<1>(),
                    JobReportCursor::Next(JobReportSeq::const_new::<2>()),
                ),
                Err(StoreError::UnsupportedOperation(StoreUnsupportedOperation::JobReportCursor))
            );
        }
    }

    mod job_report_cursors {
        use super::*;

        #[test]
        fn defaults_to_empty_map_on_minimal_store() {
            let store = MinimalStore { accepted: Vec::new(), rejected: Vec::new() };
            assert!(store.job_report_cursors().is_empty());
        }
    }
}

mod event_log_snapshot {
    use super::*;

    #[test]
    fn starts_empty_and_reports_non_empty_after_insert() {
        let mut snap = EventLogSnapshot::new();
        assert!(snap.is_empty());
        assert_eq!(snap, EventLogSnapshot::default());
        let checked = EventId::try_new(1, 1).ok().zip(sample_accepted(2)).map(|(eid, ev)| {
            snap.rejected.push(eid);
            assert!(!snap.is_empty());
            let with_acc = EventLogSnapshot { accepted: vec![ev], rejected: Vec::new() };
            assert!(!with_acc.is_empty());
        });
        assert_eq!(checked, Some(()));
    }
}

mod store_error {
    use super::*;

    #[test]
    fn displays_and_classifies_permanent_payload_and_domain_variants() {
        let checked = EventId::try_new(1, 7).ok().map(|id| {
            let cid = ContextId::const_new::<3>();
            let dup = StoreError::DuplicateEvent(id);
            assert_eq!(dup.kind(), StoreErrorKind::DuplicateEvent);
            assert_eq!(dup.failure_class(), StoreFailureClass::Permanent);
            assert!(dup.is_permanent() && !dup.is_transient() && !dup.is_permanent_record_error());
            assert!(dup.to_string().contains("1:7"));

            let too_large = StoreError::RecordTooLarge { actual: 5_000_000, limit: 4_194_304 };
            assert_eq!(too_large.kind(), StoreErrorKind::RecordTooLarge);
            assert!(too_large.is_permanent() && too_large.is_permanent_record_error());
            assert!(too_large.to_string().contains("5000000"));
            assert!(too_large.to_string().contains("4194304"));

            let invalid = StoreError::InvalidRecord(InvalidRecordReason::JsonNestingDepthExceeded);
            assert_eq!(invalid.kind(), StoreErrorKind::InvalidRecord);
            assert!(invalid.is_permanent() && invalid.is_permanent_record_error());
            assert!(invalid.to_string().contains("json_nesting_depth_exceeded"));

            if let Err(ver_err) =
                crate::FormatVersion::decode_optional(PersistedArtifactKind::EventLog, Some(3))
            {
                let unsupported = StoreError::UnsupportedFormatVersion(ver_err);
                assert_eq!(unsupported.kind(), StoreErrorKind::UnsupportedFormatVersion);
                assert!(unsupported.is_permanent() && !unsupported.is_permanent_record_error());
                assert!(unsupported.to_string().contains("unsupported format_version 3"));
            }

            let cap = StoreError::CapacityExceeded {
                resource: StoreCapacityResource::RejectedEvents,
                limit: 16,
            };
            assert_eq!(cap.kind(), StoreErrorKind::CapacityExceeded);
            assert!(cap.is_permanent() && cap.is_refusals_full());
            assert!(cap.to_string().contains("rejected_events"));
            assert!(
                StoreError::CapacityExceeded {
                    resource: StoreCapacityResource::RejectedReasonBytes,
                    limit: 64,
                }
                .is_refusals_full()
            );
            assert!(
                !StoreError::CapacityExceeded {
                    resource: StoreCapacityResource::AcceptedEvents,
                    limit: 16,
                }
                .is_refusals_full()
            );
            assert!(!dup.is_refusals_full());

            let unsup_op =
                StoreError::UnsupportedOperation(StoreUnsupportedOperation::AcceptedReportMetadata);
            assert_eq!(unsup_op.kind(), StoreErrorKind::UnsupportedOperation);
            assert!(unsup_op.to_string().contains("accepted_report_metadata"));

            let depth_err =
                StoreError::CausalViolation(StoreCausalViolation::CausalDepthMismatch {
                    id,
                    expected: symbiote_event_log::CausalDepth::const_new::<1>(),
                    actual: symbiote_event_log::CausalDepth::const_new::<2>(),
                });
            assert_eq!(depth_err.kind(), StoreErrorKind::CausalViolation);
            assert!(depth_err.to_string().contains("causal depth mismatch"));

            let causal_err =
                StoreError::CausalViolation(StoreCausalViolation::InvalidCausalEvent {
                    id,
                    kind: StoreCausalRefusalKind::MissingCause,
                });
            assert!(causal_err.to_string().contains("missing_cause"));

            for ctx_err in [
                StoreContextIntegrityError::DuplicateContextId(cid),
                StoreContextIntegrityError::DuplicateContextValue { existing: cid },
                StoreContextIntegrityError::ContextMismatch(cid),
                StoreContextIntegrityError::MissingDurableContext(cid),
            ] {
                let err = StoreError::ContextIntegrity(ctx_err);
                assert_eq!(err.kind(), StoreErrorKind::ContextIntegrity);
                assert!(err.is_permanent());
                assert_ne!(err.to_string(), "");
            }
        });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn displays_and_classifies_filesystem_corruption_and_transient_variants() {
        let corrupt_line = StoreError::CorruptLog {
            artifact: PersistedArtifactKind::EventLog,
            reason: CorruptLogReason::MalformedJson,
            line: Some(4),
        };
        assert_eq!(corrupt_line.kind(), StoreErrorKind::CorruptLog);
        assert!(corrupt_line.is_permanent() && corrupt_line.to_string().contains("line 4"));

        let corrupt_whole = StoreError::CorruptLog {
            artifact: PersistedArtifactKind::ContextSnapshot,
            reason: CorruptLogReason::SnapshotTooLarge,
            line: None,
        };
        assert!(corrupt_whole.to_string().contains("snapshot_too_large"));

        let path_err = StoreError::InvalidPath(StorePathError::EmptyPath);
        assert_eq!(path_err.kind(), StoreErrorKind::InvalidPath);
        assert!(path_err.is_permanent() && path_err.to_string().contains("empty_path"));

        let poisoned = StoreError::Poisoned(StoreKind::EventLog);
        assert_eq!(poisoned.kind(), StoreErrorKind::Poisoned);
        assert!(poisoned.is_permanent() && poisoned.to_string().contains("event_log"));

        let id_lost = StoreError::IdentityLost(StoreIdentityTarget::SessionDirectory);
        assert_eq!(id_lost.kind(), StoreErrorKind::IdentityLost);
        assert!(id_lost.is_permanent() && id_lost.to_string().contains("session_directory"));

        let rb_with_primary = StoreError::RollbackFailed {
            primary: Some(StoreErrorKind::Io),
            phase: StoreRollbackPhase::TempFileCleanup,
        };
        assert_eq!(rb_with_primary.kind(), StoreErrorKind::RollbackFailed);
        assert!(
            rb_with_primary.is_permanent()
                && rb_with_primary.to_string().contains("temp_file_cleanup")
        );

        let rb_no_primary =
            StoreError::RollbackFailed { primary: None, phase: StoreRollbackPhase::DirectorySync };
        assert!(rb_no_primary.to_string().contains("directory_sync"));

        let lock_held = StoreError::LockHeld;
        assert_eq!(lock_held.kind(), StoreErrorKind::LockHeld);
        assert_eq!(lock_held.failure_class(), StoreFailureClass::Transient);
        assert!(
            lock_held.is_transient()
                && !lock_held.is_permanent()
                && !lock_held.is_permanent_record_error()
        );
        assert!(lock_held.to_string().contains("lock"));

        let io_err =
            StoreError::Io { op: StoreIoOp::WriteFile, kind: StoreIoErrorKind::StorageFull };
        assert_eq!(io_err.kind(), StoreErrorKind::Io);
        assert_eq!(io_err.failure_class(), StoreFailureClass::Transient);
        assert!(io_err.is_transient() && !io_err.is_permanent_record_error());
        assert!(io_err.to_string().contains("write_file"));
        assert!(io_err.to_string().contains("storage_full"));
    }
}

mod expansion_proposal_identity {
    use symbiote_atlas::{PatternId, PatternVersion, sequence};

    use super::*;

    mod from_proposal {
        use super::*;

        #[test]
        fn preserves_none_inline_and_pattern_ref_provenance() {
            let checked = (|| -> Option<()> {
                let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                let pid = PatternId::try_new("pat/a".to_owned()).ok()?;
                let ver = PatternVersion::const_new::<2>();
                assert_eq!(
                    ExpansionProposalIdentity::from_proposal(None),
                    ExpansionProposalIdentity::None
                );
                assert_eq!(
                    ExpansionProposalIdentity::from_proposal(Some(&ExpansionProposal::Inline(wf))),
                    ExpansionProposalIdentity::Inline
                );
                assert_eq!(
                    ExpansionProposalIdentity::from_proposal(Some(
                        &ExpansionProposal::PatternRef { id: pid.clone(), version: Some(ver) }
                    )),
                    ExpansionProposalIdentity::PatternRef { id: pid, version: Some(ver) }
                );
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }
}

mod accepted_report_metadata {
    use super::*;

    mod is_empty {
        use super::*;

        #[test]
        fn returns_true_only_when_every_field_is_none() {
            let empty = AcceptedReportMetadata::default();
            assert!(empty.is_empty());
            assert!(
                !AcceptedReportMetadata {
                    report_digest: Some(WorkerReportDigest::from_u128(1)),
                    ..AcceptedReportMetadata::default()
                }
                .is_empty()
            );
            assert!(
                !AcceptedReportMetadata {
                    expansion_identity: Some(ExpansionProposalIdentity::None),
                    ..AcceptedReportMetadata::default()
                }
                .is_empty()
            );
            let checked_pat =
                symbiote_atlas::PatternId::try_new("pat/x".to_owned()).ok().map(|p| {
                    assert!(
                        !AcceptedReportMetadata {
                            resolved_pattern: Some((
                                p,
                                symbiote_atlas::PatternVersion::const_new::<1>()
                            )),
                            ..AcceptedReportMetadata::default()
                        }
                        .is_empty()
                    );
                });
            assert_eq!(checked_pat, Some(()));
            assert!(
                !AcceptedReportMetadata {
                    succeeded_outcome: Some(GuardTag::const_new::<1>()),
                    ..AcceptedReportMetadata::default()
                }
                .is_empty()
            );
            assert!(
                !AcceptedReportMetadata {
                    job_report_cursor: Some((JobId::const_new::<1>(), JobReportCursor::INITIAL)),
                    ..AcceptedReportMetadata::default()
                }
                .is_empty()
            );
        }
    }
}

mod in_memory_event_log_store {
    use super::*;

    mod with_report_cursor_limit {
        use super::*;

        #[test]
        fn caps_standalone_cursor_records_at_configured_limit() {
            let j1 = JobId::const_new::<1>();
            let mut store = InMemoryEventLogStore::new().with_report_cursor_limit(1);
            assert_eq!(
                store.persist_job_report_cursor(
                    j1,
                    JobReportCursor::Next(JobReportSeq::const_new::<2>()),
                ),
                Ok(())
            );
            assert_eq!(
                store.persist_job_report_cursor(
                    j1,
                    JobReportCursor::Next(JobReportSeq::const_new::<3>()),
                ),
                Err(StoreError::CapacityExceeded {
                    resource: StoreCapacityResource::ReportCursorRecords,
                    limit: 1,
                })
            );
        }
    }

    mod event_log_store {
        use symbiote_atlas::{PatternId, PatternVersion};

        use super::*;

        mod persist_accepted {
            use super::*;

            #[test]
            fn persists_valid_causal_events_and_rejects_duplicates_or_missing_causes() {
                let checked = sample_accepted(1).map(|ev| {
                    let mut store = InMemoryEventLogStore::new();
                    assert_eq!(store.persist_accepted(&ev), Ok(()));
                    assert_eq!(store.accepted_report_metadata(ev.id()), None);
                    assert_eq!(
                        store.persist_accepted(&ev),
                        Err(StoreError::DuplicateEvent(ev.id()))
                    );
                });
                assert_eq!(checked, Some(()));
            }
        }

        mod persist_accepted_with_metadata {
            use super::*;

            #[test]
            fn stores_metadata_atomically_on_success_and_rejects_duplicates_or_mismatches() {
                let checked = (|| -> Option<()> {
                    let j1 = JobId::const_new::<1>();
                    let j2 = JobId::const_new::<2>();
                    let outcome = GuardTag::const_new::<2>();
                    let ev = sample_worker_succeeded(1, j1, outcome, true)?;
                    let pid = PatternId::try_new("pat/a".to_owned()).ok()?;
                    let c2 = JobReportCursor::Next(JobReportSeq::const_new::<2>());
                    let meta = AcceptedReportMetadata {
                        report_digest: Some(WorkerReportDigest::from_parts(7, 9)),
                        expansion_identity: Some(ExpansionProposalIdentity::PatternRef {
                            id: pid.clone(),
                            version: Some(PatternVersion::const_new::<1>()),
                        }),
                        resolved_pattern: Some((pid.clone(), PatternVersion::const_new::<1>())),
                        succeeded_outcome: Some(outcome),
                        job_report_cursor: Some((j1, c2)),
                    };
                    let mut store = InMemoryEventLogStore::new();
                    assert_eq!(store.persist_accepted_with_metadata(&ev, &meta), Ok(()));
                    assert_eq!(store.accepted_report_metadata(ev.id()), Some(meta.clone()));
                    assert_eq!(store.job_report_cursors(), BTreeMap::from([(j1, c2)]));
                    assert_eq!(
                        store.persist_accepted_with_metadata(&ev, &meta),
                        Err(StoreError::DuplicateEvent(ev.id()))
                    );

                    // Rejects non-worker producer, non-worker fact, wrong job cursor, mismatched
                    // outcome, and contradicting resolved_pattern.
                    let coord_ev = sample_accepted(1)?;
                    let mut invalid = InMemoryEventLogStore::new();
                    assert!(matches!(
                        invalid.persist_accepted_with_metadata(&coord_ev, &meta),
                        Err(StoreError::InvalidRecord(_))
                    ));
                    let wrong_job = AcceptedReportMetadata {
                        job_report_cursor: Some((j2, c2)),
                        ..meta.clone()
                    };
                    assert!(matches!(
                        invalid.persist_accepted_with_metadata(&ev, &wrong_job),
                        Err(StoreError::InvalidRecord(_))
                    ));
                    let wrong_outcome = AcceptedReportMetadata {
                        succeeded_outcome: Some(GuardTag::const_new::<1>()),
                        ..meta.clone()
                    };
                    assert!(matches!(
                        invalid.persist_accepted_with_metadata(&ev, &wrong_outcome),
                        Err(StoreError::InvalidRecord(_))
                    ));
                    let wrong_resolved_ver = AcceptedReportMetadata {
                        resolved_pattern: Some((pid.clone(), PatternVersion::const_new::<2>())),
                        ..meta.clone()
                    };
                    assert!(matches!(
                        invalid.persist_accepted_with_metadata(&ev, &wrong_resolved_ver),
                        Err(StoreError::InvalidRecord(_))
                    ));
                    let no_exp_ev = sample_worker_succeeded(2, j1, outcome, false)?;
                    let resolved_without_exp = AcceptedReportMetadata {
                        expansion_identity: Some(ExpansionProposalIdentity::None),
                        resolved_pattern: Some((pid, PatternVersion::const_new::<1>())),
                        ..meta
                    };
                    assert!(matches!(
                        invalid.persist_accepted_with_metadata(&no_exp_ev, &resolved_without_exp),
                        Err(StoreError::InvalidRecord(_))
                    ));
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn validates_job_succeeded_resolved_pattern_and_non_worker_fact_metadata() {
                let checked = (|| -> Option<()> {
                    let j1 = JobId::const_new::<1>();
                    let outcome = GuardTag::const_new::<2>();
                    let pid_a = PatternId::try_new("pat-a".to_owned()).ok()?;
                    let pid_b = PatternId::try_new("pat-b".to_owned()).ok()?;
                    let v1 = PatternVersion::const_new::<1>();
                    let wf = sample_workflow()?;

                    // JobSucceeded with resolved_pattern and omitted expansion_identity is valid.
                    let succ_ev = sample_worker_succeeded(1, j1, outcome, true)?;
                    let resolved_only = AcceptedReportMetadata {
                        resolved_pattern: Some((pid_a.clone(), v1)),
                        ..AcceptedReportMetadata::default()
                    };
                    let mut valid_store = InMemoryEventLogStore::new();
                    assert_eq!(
                        valid_store.persist_accepted_with_metadata(&succ_ev, &resolved_only),
                        Ok(())
                    );

                    // JobSucceeded rejects mismatched PatternId and absent expansion_identity when expanded.
                    let mut invalid = InMemoryEventLogStore::new();
                    let wrong_pid = AcceptedReportMetadata {
                        expansion_identity: Some(ExpansionProposalIdentity::PatternRef {
                            id: pid_a,
                            version: None,
                        }),
                        resolved_pattern: Some((pid_b, v1)),
                        ..AcceptedReportMetadata::default()
                    };
                    assert!(matches!(
                        invalid.persist_accepted_with_metadata(&succ_ev, &wrong_pid),
                        Err(StoreError::InvalidRecord(_))
                    ));
                    let missing_exp_identity = AcceptedReportMetadata {
                        expansion_identity: Some(ExpansionProposalIdentity::None),
                        ..AcceptedReportMetadata::default()
                    };
                    assert!(matches!(
                        invalid.persist_accepted_with_metadata(&succ_ev, &missing_exp_identity),
                        Err(StoreError::InvalidRecord(_))
                    ));

                    // Non-worker fact carrying WORKER_PRODUCER fails closed when metadata is non-empty.
                    let non_worker_ev = sample_worker_fact(
                        2,
                        Fact::SessionStarted {
                            session: SessionId::const_new::<1>(),
                            workflow: wf,
                            initial_context_id: ContextId::const_new::<1>(),
                            entry_outcome: GuardTag::const_new::<1>(),
                            run_salt: None,
                            causes: Vec::new(),
                        },
                    )?;
                    assert!(matches!(
                        invalid.persist_accepted_with_metadata(&non_worker_ev, &resolved_only),
                        Err(StoreError::InvalidRecord(_))
                    ));
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn validates_validation_rejected_and_other_worker_fact_metadata() {
                let checked = (|| -> Option<()> {
                    let j1 = JobId::const_new::<1>();
                    let outcome = GuardTag::const_new::<2>();
                    let pid_a = PatternId::try_new("pat-a".to_owned()).ok()?;
                    let v1 = PatternVersion::const_new::<1>();
                    let v2 = PatternVersion::const_new::<2>();
                    let mut invalid = InMemoryEventLogStore::new();

                    // ValidationRejected metadata validation: unpaired fields, orphan resolved_pattern,
                    // contradicting resolved_pattern, matching paired resolved_pattern, and digest-only.
                    let val_rej_ev = sample_worker_fact(
                        3,
                        Fact::JobFailed {
                            job: j1,
                            reason: FailureKind::ValidationRejected,
                            causes: Vec::new(),
                        },
                    )?;
                    let unpaired = AcceptedReportMetadata {
                        expansion_identity: Some(ExpansionProposalIdentity::None),
                        ..AcceptedReportMetadata::default()
                    };
                    assert!(matches!(
                        invalid.persist_accepted_with_metadata(&val_rej_ev, &unpaired),
                        Err(StoreError::InvalidRecord(_))
                    ));
                    let orphan_resolved = AcceptedReportMetadata {
                        resolved_pattern: Some((pid_a.clone(), v1)),
                        ..AcceptedReportMetadata::default()
                    };
                    assert!(matches!(
                        invalid.persist_accepted_with_metadata(&val_rej_ev, &orphan_resolved),
                        Err(StoreError::InvalidRecord(_))
                    ));
                    let contradicting_val_rej = AcceptedReportMetadata {
                        expansion_identity: Some(ExpansionProposalIdentity::PatternRef {
                            id: pid_a.clone(),
                            version: Some(v1),
                        }),
                        resolved_pattern: Some((pid_a.clone(), v2)),
                        succeeded_outcome: Some(outcome),
                        ..AcceptedReportMetadata::default()
                    };
                    assert!(matches!(
                        invalid.persist_accepted_with_metadata(&val_rej_ev, &contradicting_val_rej),
                        Err(StoreError::InvalidRecord(_))
                    ));
                    let matching_val_rej = AcceptedReportMetadata {
                        expansion_identity: Some(ExpansionProposalIdentity::PatternRef {
                            id: pid_a.clone(),
                            version: Some(v1),
                        }),
                        resolved_pattern: Some((pid_a.clone(), v1)),
                        succeeded_outcome: Some(outcome),
                        ..AcceptedReportMetadata::default()
                    };
                    let mut val_rej_store = InMemoryEventLogStore::new();
                    assert_eq!(
                        val_rej_store
                            .persist_accepted_with_metadata(&val_rej_ev, &matching_val_rej),
                        Ok(())
                    );
                    let digest_only = AcceptedReportMetadata {
                        report_digest: Some(WorkerReportDigest::from_u128(9)),
                        ..AcceptedReportMetadata::default()
                    };
                    let mut val_rej_digest_store = InMemoryEventLogStore::new();
                    assert_eq!(
                        val_rej_digest_store
                            .persist_accepted_with_metadata(&val_rej_ev, &digest_only),
                        Ok(())
                    );
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn rejects_succeeded_only_metadata_fields_on_other_worker_facts() {
                let checked = (|| -> Option<()> {
                    let j1 = JobId::const_new::<1>();
                    let outcome = GuardTag::const_new::<2>();
                    let pid_a = PatternId::try_new("pat-a".to_owned()).ok()?;
                    let v1 = PatternVersion::const_new::<1>();
                    let running_ev =
                        sample_worker_fact(4, Fact::JobRunning { job: j1, causes: Vec::new() })?;
                    let digest_only = AcceptedReportMetadata {
                        report_digest: Some(WorkerReportDigest::from_u128(9)),
                        ..AcceptedReportMetadata::default()
                    };
                    let mut running_store = InMemoryEventLogStore::new();
                    assert_eq!(
                        running_store.persist_accepted_with_metadata(&running_ev, &digest_only),
                        Ok(())
                    );

                    let mut invalid = InMemoryEventLogStore::new();
                    let with_exp = AcceptedReportMetadata {
                        expansion_identity: Some(ExpansionProposalIdentity::None),
                        ..AcceptedReportMetadata::default()
                    };
                    let with_resolved = AcceptedReportMetadata {
                        resolved_pattern: Some((pid_a, v1)),
                        ..AcceptedReportMetadata::default()
                    };
                    let with_outcome = AcceptedReportMetadata {
                        succeeded_outcome: Some(outcome),
                        ..AcceptedReportMetadata::default()
                    };
                    assert!(matches!(
                        invalid.persist_accepted_with_metadata(&running_ev, &with_exp),
                        Err(StoreError::InvalidRecord(_))
                    ));
                    assert!(matches!(
                        invalid.persist_accepted_with_metadata(&running_ev, &with_resolved),
                        Err(StoreError::InvalidRecord(_))
                    ));
                    assert!(matches!(
                        invalid.persist_accepted_with_metadata(&running_ev, &with_outcome),
                        Err(StoreError::InvalidRecord(_))
                    ));
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }
        }

        mod accepted_report_metadata {
            use super::*;

            #[test]
            fn returns_none_for_unknown_or_empty_metadata_and_some_when_recorded() {
                let checked = (|| -> Option<()> {
                    let j1 = JobId::const_new::<1>();
                    let tag = GuardTag::const_new::<1>();
                    let ev1 = sample_accepted(1)?;
                    let ev2 = sample_worker_succeeded(2, j1, tag, true)?;
                    let mut store = InMemoryEventLogStore::new();
                    assert_eq!(store.accepted_report_metadata(ev1.id()), None);
                    assert_eq!(store.persist_accepted(&ev1), Ok(()));
                    assert_eq!(store.accepted_report_metadata(ev1.id()), None);

                    let mut store2 = InMemoryEventLogStore::new();
                    let meta = AcceptedReportMetadata {
                        report_digest: Some(WorkerReportDigest::from_u128(42)),
                        expansion_identity: Some(ExpansionProposalIdentity::Inline),
                        resolved_pattern: None,
                        succeeded_outcome: Some(tag),
                        job_report_cursor: None,
                    };
                    assert_eq!(store2.persist_accepted_with_metadata(&ev2, &meta), Ok(()));
                    assert_eq!(store2.accepted_report_metadata(ev2.id()), Some(meta));
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }
        }

        mod persist_rejected_with_cursor {
            use super::*;

            #[test]
            fn advances_cursor_atomically_on_new_and_duplicate_rejections_and_validates_producer() {
                let checked = (|| -> Option<()> {
                    let j1 = JobId::const_new::<1>();
                    let c2 = JobReportCursor::Next(JobReportSeq::const_new::<2>());
                    let c3 = JobReportCursor::Next(JobReportSeq::const_new::<3>());
                    let e1 = EventId::try_new(2, 1).ok()?;
                    let coord_id = EventId::try_new(1, 1).ok()?;
                    let mut store = InMemoryEventLogStore::new();

                    assert!(matches!(
                        store.persist_rejected_with_cursor(coord_id, "bad-prod", Some((j1, c2))),
                        Err(StoreError::InvalidRecord(_))
                    ));
                    assert_eq!(
                        store.persist_rejected_with_cursor(e1, "stale", Some((j1, c2))),
                        Ok(())
                    );
                    assert_eq!(store.job_report_cursors(), BTreeMap::from([(j1, c2)]));

                    // Duplicate rejected ID still advances cursor monotonically.
                    assert_eq!(
                        store.persist_rejected_with_cursor(e1, "stale", Some((j1, c3))),
                        Ok(())
                    );
                    assert_eq!(store.job_report_cursors(), BTreeMap::from([(j1, c3)]));
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }
        }

        mod persist_job_report_cursor {
            use super::*;

            #[test]
            fn advances_per_job_cursor_monotonically_and_enforces_record_limit() {
                let j1 = JobId::const_new::<1>();
                let c2 = JobReportCursor::Next(JobReportSeq::const_new::<2>());
                let c5 = JobReportCursor::Next(JobReportSeq::const_new::<5>());
                let mut store = InMemoryEventLogStore::new().with_report_cursor_limit(2);

                assert_eq!(store.persist_job_report_cursor(j1, c5), Ok(()));
                // Non-advancing cursor is an idempotent no-op and consumes zero slots.
                assert_eq!(store.persist_job_report_cursor(j1, c2), Ok(()));
                assert_eq!(store.persist_job_report_cursor(j1, JobReportCursor::Exhausted), Ok(()));
                assert_eq!(
                    store.job_report_cursors(),
                    BTreeMap::from([(j1, JobReportCursor::Exhausted)])
                );
                // Third advancing record fails closed at limit 2.
                assert_eq!(
                    store.persist_job_report_cursor(JobId::const_new::<2>(), c2),
                    Err(StoreError::CapacityExceeded {
                        resource: StoreCapacityResource::ReportCursorRecords,
                        limit: 2,
                    })
                );
            }
        }

        mod job_report_cursors {
            use super::*;

            #[test]
            fn defaults_empty_and_merges_accepted_rejected_and_standalone_cursors() {
                let checked = (|| -> Option<()> {
                    let j1 = JobId::const_new::<1>();
                    let j2 = JobId::const_new::<2>();
                    let c2 = JobReportCursor::Next(JobReportSeq::const_new::<2>());
                    let c3 = JobReportCursor::Next(JobReportSeq::const_new::<3>());
                    let c4 = JobReportCursor::Next(JobReportSeq::const_new::<4>());
                    let ev = sample_worker_succeeded(1, j1, GuardTag::const_new::<1>(), false)?;
                    let rej = EventId::try_new(2, 2).ok()?;
                    let mut store = InMemoryEventLogStore::new();
                    assert!(store.job_report_cursors().is_empty());

                    let meta = AcceptedReportMetadata {
                        job_report_cursor: Some((j1, c2)),
                        ..AcceptedReportMetadata::default()
                    };
                    assert_eq!(store.persist_accepted_with_metadata(&ev, &meta), Ok(()));
                    assert_eq!(
                        store.persist_rejected_with_cursor(rej, "refused", Some((j1, c3))),
                        Ok(())
                    );
                    assert_eq!(store.persist_job_report_cursor(j2, c4), Ok(()));
                    assert_eq!(store.job_report_cursors(), BTreeMap::from([(j1, c3), (j2, c4)]));
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }
        }
    }

    #[test]
    fn persists_accepted_and_rejected_and_detects_conflicts() {
        let mut store = InMemoryEventLogStore::new();
        assert!(store.is_empty());
        assert_eq!(store, InMemoryEventLogStore::default());
        assert_eq!(store.accepted(), &[]);
        assert_eq!(store.rejected_reasons(), &[]);
        assert_eq!(store.load_snapshot(), Ok(EventLogSnapshot::new()));

        let checked = sample_accepted(1)
            .zip(EventId::try_new(2, 1).ok())
            .zip(sample_accepted(2))
            .map(|((ev1, rej_id), ev2)| {
                assert_eq!(store.persist_accepted(&ev1), Ok(()));
                assert!(!store.is_empty());
                assert_eq!(store.accepted(), core::slice::from_ref(&ev1));
                assert_eq!(store.persist_accepted(&ev1), Err(StoreError::DuplicateEvent(ev1.id())));
                assert_eq!(
                    store.persist_rejected(ev1.id(), "conflict"),
                    Err(StoreError::DuplicateEvent(ev1.id()))
                );

                assert_eq!(store.persist_rejected(rej_id, "stale report"), Ok(()));
                assert_eq!(store.persist_rejected(rej_id, "duplicate ignore"), Ok(()));
                assert_eq!(store.rejected_reasons(), &[(rej_id, "stale report".to_owned())]);

                let mut conflict_store = InMemoryEventLogStore::new();
                assert_eq!(conflict_store.persist_rejected(ev2.id(), "rejected first"), Ok(()));
                assert!(!conflict_store.is_empty());
                assert_eq!(
                    conflict_store.persist_accepted(&ev2),
                    Err(StoreError::DuplicateEvent(ev2.id()))
                );

                let snap = store.load_snapshot();
                assert_eq!(
                    snap,
                    Ok(EventLogSnapshot { accepted: vec![ev1], rejected: vec![rej_id] })
                );
            });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn enforces_rejected_event_count_and_reason_byte_caps() {
        let mut count_capped = InMemoryEventLogStore::with_rejected_limits(
            symbiote_event_log::EventCapacity::const_new::<2>(),
            1024,
        );
        let checked = EventId::try_new(3, 1)
            .ok()
            .zip(EventId::try_new(3, 2).ok())
            .zip(EventId::try_new(3, 3).ok())
            .map(|((e1, e2), e3)| {
                assert_eq!(count_capped.persist_rejected(e1, "one"), Ok(()));
                assert_eq!(count_capped.persist_rejected(e2, "two"), Ok(()));
                // Duplicate rejected ID stays idempotent even at the count limit.
                assert_eq!(count_capped.persist_rejected(e1, "ignored"), Ok(()));
                assert_eq!(
                    count_capped.persist_rejected(e3, "three"),
                    Err(StoreError::CapacityExceeded {
                        resource: StoreCapacityResource::RejectedEvents,
                        limit: 2,
                    })
                );
                assert_eq!(count_capped.rejected_reasons().len(), 2);

                let mut byte_capped = InMemoryEventLogStore::with_rejected_limits(
                    symbiote_event_log::EventCapacity::const_new::<10>(),
                    6,
                );
                assert_eq!(byte_capped.persist_rejected(e1, "abcd"), Ok(()));
                assert_eq!(byte_capped.persist_rejected(e1, "ignored-big"), Ok(()));
                assert_eq!(
                    byte_capped.persist_rejected(e2, "efg"),
                    Err(StoreError::CapacityExceeded {
                        resource: StoreCapacityResource::RejectedReasonBytes,
                        limit: 6,
                    })
                );
                assert_eq!(byte_capped.persist_rejected(e2, "ef"), Ok(()));
                assert_eq!(byte_capped.rejected_reasons().len(), 2);
            });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn persist_accepted_fails_closed_on_missing_cause_even_at_rejected_cap() {
        let checked = (|| -> Option<()> {
            let p1 = PlaceId::const_new::<1>();
            let p2 = PlaceId::const_new::<2>();
            let t1 = TransitionId::const_new::<1>();
            let wf = Transition::try_atomic(
                t1,
                vec![InputPort::dependency(p1, None)],
                vec![p2],
                CapabilityId::const_new::<1>(),
            )
            .ok()
            .and_then(|tr| PetriNet::try_new(vec![p1, p2], vec![tr]).ok())
            .and_then(|net| WorkflowNet::try_new(net, p1, p2, Vec::new()).ok())?;
            let mut state = ExecutionState::new();
            let start = state
                .apply(Proposal::new(
                    EventId::try_new(1, 1).ok()?,
                    Command::StartSession {
                        session: SessionId::const_new::<1>(),
                        workflow: wf,
                        initial_context_id: ContextId::const_new::<1>(),
                        entry_outcome: GuardTag::const_new::<1>(),
                        run_salt: None,
                    },
                ))
                .ok()?;
            let created = state
                .apply(Proposal::new(
                    EventId::try_new(1, 2).ok()?,
                    Command::CreateJob {
                        scope: symbiote_kernel::ROOT_SCOPE_ID,
                        job: symbiote_kernel::JobId::const_new::<1>(),
                        transition: t1,
                        selected_indices: vec![0],
                    },
                ))
                .ok()?;
            assert_eq!(start.id(), EventId::try_new(1, 1).ok()?);

            // Exhaust rejection capacity (1 slot filled), then attempt to persist `created`
            // without first persisting its causal parent `start`.
            let mut store = InMemoryEventLogStore::with_rejected_limits(
                symbiote_event_log::EventCapacity::const_new::<1>(),
                64,
            );
            assert_eq!(store.persist_rejected(EventId::try_new(9, 1).ok()?, "at cap"), Ok(()));
            assert_eq!(
                store.persist_accepted(&created),
                Err(StoreError::CausalViolation(StoreCausalViolation::InvalidCausalEvent {
                    id: created.id(),
                    kind: StoreCausalRefusalKind::MissingCause,
                }))
            );
            assert_eq!(store.accepted(), []);

            // With open rejection slots, missing cause still fails closed without persisting.
            let mut open_store = InMemoryEventLogStore::new();
            assert_eq!(
                open_store.persist_accepted(&created),
                Err(StoreError::CausalViolation(StoreCausalViolation::InvalidCausalEvent {
                    id: created.id(),
                    kind: StoreCausalRefusalKind::MissingCause,
                }))
            );
            assert_eq!(open_store.accepted(), []);
            assert_eq!(open_store.rejected_reasons(), []);

            // Persisting in valid causal order succeeds cleanly.
            assert_eq!(open_store.persist_accepted(&start), Ok(()));
            assert_eq!(open_store.persist_accepted(&created), Ok(()));
            assert_eq!(open_store.accepted().len(), 2);
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn persist_accepted_rejects_causal_depth_mismatch() {
        let checked = (|| -> Option<()> {
            let p1 = PlaceId::const_new::<1>();
            let p2 = PlaceId::const_new::<2>();
            let t1 = TransitionId::const_new::<1>();
            let wf = Transition::try_atomic(
                t1,
                vec![InputPort::dependency(p1, None)],
                vec![p2],
                CapabilityId::const_new::<1>(),
            )
            .ok()
            .and_then(|tr| PetriNet::try_new(vec![p1, p2], vec![tr]).ok())
            .and_then(|net| WorkflowNet::try_new(net, p1, p2, Vec::new()).ok())?;
            let mut state = ExecutionState::new();
            let start = state
                .apply(Proposal::new(
                    EventId::try_new(1, 1).ok()?,
                    Command::StartSession {
                        session: SessionId::const_new::<1>(),
                        workflow: wf,
                        initial_context_id: ContextId::const_new::<1>(),
                        entry_outcome: GuardTag::const_new::<1>(),
                        run_salt: None,
                    },
                ))
                .ok()?;
            let _created = state
                .apply(Proposal::new(
                    EventId::try_new(1, 2).ok()?,
                    Command::CreateJob {
                        scope: symbiote_kernel::ROOT_SCOPE_ID,
                        job: JobId::const_new::<1>(),
                        transition: t1,
                        selected_indices: vec![0],
                    },
                ))
                .ok()?;
            let submitted = state
                .apply(Proposal::new(
                    EventId::try_new(1, 3).ok()?,
                    Command::SubmitJob {
                        job: JobId::const_new::<1>(),
                        deadline_epoch_ms: None,
                        producer_descriptor_id: None,
                    },
                ))
                .ok()?;

            // Seed a store with a depth-0 root event carrying EventId (1, 2),
            // which `submitted` (depth 2) declares as its causal parent.
            let fake_parent_at_depth_0 = sample_accepted(2)?;
            assert_eq!(start.depth().as_u32(), 0);
            assert_eq!(submitted.depth().as_u32(), 2);
            let mut store = InMemoryEventLogStore::new();
            assert_eq!(store.persist_accepted(&fake_parent_at_depth_0), Ok(()));
            assert!(matches!(
                store.persist_accepted(&submitted),
                Err(StoreError::CausalViolation(StoreCausalViolation::CausalDepthMismatch { .. }))
            ));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn bound_rejected_reason_counts_two_byte_json_escapes() {
        let mut reason = String::from("\"\\\u{08}\u{0c}\n\r\t");
        reason.push_str(&"x".repeat(800_000));
        let bounded = super::super::bound_rejected_reason(&reason);
        assert_eq!(bounded, reason.as_str());
    }

    #[test]
    fn causal_refusal_kind_maps_repeated_accepted_and_rejected_ids() {
        let checked = (|| -> Option<()> {
            let id = EventId::try_new(1, 1).ok()?;
            assert_eq!(
                super::super::causal_refusal_kind(
                    &symbiote_event_log::Refusal::RepeatedAcceptedId(id),
                ),
                StoreCausalRefusalKind::RepeatedAcceptedId
            );
            assert_eq!(
                super::super::causal_refusal_kind(
                    &symbiote_event_log::Refusal::RepeatedRejectedId(id),
                ),
                StoreCausalRefusalKind::RepeatedRejectedId
            );
            assert_eq!(
                super::super::causal_refusal_kind(&symbiote_event_log::Refusal::CapacityExceeded),
                StoreCausalRefusalKind::CapacityExceeded
            );
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }
}
