use std::collections::BTreeMap;

use symbiote_context::ContextId;
use symbiote_event_log::{Accepted, EventId, Proposal};
use symbiote_kernel::{CapabilityId, Command, ExecutionState, Fact, JobId, SessionId};
use symbiote_petri::{
    GuardTag, InputPort, PetriNet, PlaceId, Transition, TransitionId, WorkflowNet,
};

use super::{
    AcceptedReportMetadata, EventLogSnapshot, EventLogStore, ExpansionProposalIdentity,
    InMemoryEventLogStore, StoreError,
};
use crate::domain::{JobReportSeq, WorkerReportDigest};
use crate::worker::ExpansionProposal;

fn sample_accepted(seq: u64) -> Option<Accepted<Fact>> {
    let p1 = PlaceId::const_new::<1>();
    let p2 = PlaceId::const_new::<2>();
    let t1 = TransitionId::const_new::<1>();
    Transition::try_atomic(
        t1,
        vec![InputPort::dependency(p1, None)],
        vec![p2],
        CapabilityId::const_new::<1>(),
    )
    .ok()
    .and_then(|tr| PetriNet::try_new(vec![p1, p2], vec![tr]).ok())
    .and_then(|net| WorkflowNet::try_new(net, p1, p2, Vec::new()).ok())
    .zip(EventId::try_new(1, seq).ok())
    .and_then(|(workflow, id)| {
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
    })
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

    #[test]
    fn default_methods_delegate_cleanly_on_minimal_store() {
        let checked = (|| -> Option<()> {
            let ev = sample_accepted(1)?;
            let rej = EventId::try_new(2, 1).ok()?;
            let j1 = JobId::const_new::<1>();
            let s2 = JobReportSeq::const_new::<2>();
            let mut store = MinimalStore { accepted: Vec::new(), rejected: Vec::new() };
            assert_eq!(
                store.persist_accepted_with_metadata(&ev, &AcceptedReportMetadata::default()),
                Ok(())
            );
            assert_eq!(store.accepted_report_metadata(ev.id()), None);
            assert_eq!(store.persist_rejected_with_cursor(rej, "refused", Some((j1, s2))), Ok(()));
            assert_eq!(store.persist_job_report_cursor(j1, s2), Ok(()));
            assert!(store.job_report_cursors().is_empty());
            assert_eq!(store.accepted, vec![ev.id()]);
            assert_eq!(store.rejected, vec![(rej, "refused".to_owned())]);
            Some(())
        })();
        assert_eq!(checked, Some(()));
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
    fn displays_all_variants() {
        let checked = EventId::try_new(1, 7).ok().map(|id| {
            let dup = StoreError::DuplicateEvent(id);
            assert!(dup.to_string().contains("1:7"));
            let too_large = StoreError::RecordTooLarge { actual: 5_000_000, limit: 4_194_304 };
            assert!(too_large.is_permanent_record_error());
            assert!(too_large.to_string().contains("5000000"));
            let invalid = StoreError::InvalidRecord("nesting depth exceeded".to_owned());
            assert!(invalid.is_permanent_record_error());
            assert!(invalid.to_string().contains("nesting depth exceeded"));
            if let Err(ver_err) = crate::FormatVersion::decode_optional(
                crate::PersistedArtifactKind::EventLog,
                Some(3),
            ) {
                let unsupported = StoreError::UnsupportedFormatVersion(ver_err);
                assert!(!unsupported.is_permanent_record_error());
                assert!(unsupported.to_string().contains("unsupported format_version 3"));
                assert!(unsupported.to_string().contains("event_log.jsonl"));
            }
            assert!(!StoreError::Backend("io".to_owned()).is_permanent_record_error());
            assert!(too_large.to_string().contains("4194304"));
            let backend = StoreError::Backend("disk full".to_owned());
            assert!(backend.to_string().contains("disk full"));
        });
        assert_eq!(checked, Some(()));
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
            assert!(
                !AcceptedReportMetadata {
                    succeeded_outcome: Some(GuardTag::const_new::<1>()),
                    ..AcceptedReportMetadata::default()
                }
                .is_empty()
            );
            assert!(
                !AcceptedReportMetadata {
                    job_report_cursor: Some((JobId::const_new::<1>(), JobReportSeq::INITIAL)),
                    ..AcceptedReportMetadata::default()
                }
                .is_empty()
            );
        }
    }
}

mod in_memory_event_log_store {
    use super::*;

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
            fn stores_metadata_atomically_on_success_and_rejects_duplicates() {
                let checked = (|| -> Option<()> {
                    let ev = sample_accepted(1)?;
                    let pid = PatternId::try_new("pat/a".to_owned()).ok()?;
                    let j1 = JobId::const_new::<1>();
                    let s2 = JobReportSeq::const_new::<2>();
                    let meta = AcceptedReportMetadata {
                        report_digest: Some(WorkerReportDigest::from_parts(7, 9)),
                        expansion_identity: Some(ExpansionProposalIdentity::PatternRef {
                            id: pid,
                            version: Some(PatternVersion::const_new::<1>()),
                        }),
                        succeeded_outcome: Some(GuardTag::const_new::<2>()),
                        job_report_cursor: Some((j1, s2)),
                    };
                    let mut store = InMemoryEventLogStore::new();
                    assert_eq!(store.persist_accepted_with_metadata(&ev, &meta), Ok(()));
                    assert_eq!(store.accepted_report_metadata(ev.id()), Some(meta.clone()));
                    assert_eq!(store.job_report_cursors(), BTreeMap::from([(j1, s2)]));
                    assert_eq!(
                        store.persist_accepted_with_metadata(&ev, &meta),
                        Err(StoreError::DuplicateEvent(ev.id()))
                    );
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
                    let ev1 = sample_accepted(1)?;
                    let ev2 = sample_accepted(2)?;
                    let mut store = InMemoryEventLogStore::new();
                    assert_eq!(store.accepted_report_metadata(ev1.id()), None);
                    assert_eq!(store.persist_accepted(&ev1), Ok(()));
                    assert_eq!(store.accepted_report_metadata(ev1.id()), None);

                    let mut store2 = InMemoryEventLogStore::new();
                    let meta = AcceptedReportMetadata {
                        report_digest: Some(WorkerReportDigest::from_u128(42)),
                        expansion_identity: Some(ExpansionProposalIdentity::Inline),
                        succeeded_outcome: Some(GuardTag::const_new::<1>()),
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
            fn advances_cursor_atomically_on_new_and_duplicate_rejections() {
                let checked = (|| -> Option<()> {
                    let j1 = JobId::const_new::<1>();
                    let s2 = JobReportSeq::const_new::<2>();
                    let s3 = JobReportSeq::const_new::<3>();
                    let e1 = EventId::try_new(2, 1).ok()?;
                    let mut store = InMemoryEventLogStore::new();

                    assert_eq!(
                        store.persist_rejected_with_cursor(e1, "stale", Some((j1, s2))),
                        Ok(())
                    );
                    assert_eq!(store.job_report_cursors(), BTreeMap::from([(j1, s2)]));

                    // Duplicate rejected ID still advances cursor monotonically.
                    assert_eq!(
                        store.persist_rejected_with_cursor(e1, "stale", Some((j1, s3))),
                        Ok(())
                    );
                    assert_eq!(store.job_report_cursors(), BTreeMap::from([(j1, s3)]));
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }
        }

        mod persist_job_report_cursor {
            use super::*;

            #[test]
            fn advances_per_job_cursor_monotonically_without_regression() {
                let j1 = JobId::const_new::<1>();
                let s2 = JobReportSeq::const_new::<2>();
                let s5 = JobReportSeq::const_new::<5>();
                let mut store = InMemoryEventLogStore::new();

                assert_eq!(store.persist_job_report_cursor(j1, s5), Ok(()));
                assert_eq!(store.persist_job_report_cursor(j1, s2), Ok(()));
                assert_eq!(store.job_report_cursors(), BTreeMap::from([(j1, s5)]));
            }
        }

        mod job_report_cursors {
            use super::*;

            #[test]
            fn defaults_empty_and_merges_accepted_rejected_and_standalone_cursors() {
                let checked = (|| -> Option<()> {
                    let j1 = JobId::const_new::<1>();
                    let j2 = JobId::const_new::<2>();
                    let s2 = JobReportSeq::const_new::<2>();
                    let s3 = JobReportSeq::const_new::<3>();
                    let s4 = JobReportSeq::const_new::<4>();
                    let ev = sample_accepted(1)?;
                    let rej = EventId::try_new(2, 1).ok()?;
                    let mut store = InMemoryEventLogStore::new();
                    assert!(store.job_report_cursors().is_empty());

                    let meta = AcceptedReportMetadata {
                        job_report_cursor: Some((j1, s2)),
                        ..AcceptedReportMetadata::default()
                    };
                    assert_eq!(store.persist_accepted_with_metadata(&ev, &meta), Ok(()));
                    assert_eq!(
                        store.persist_rejected_with_cursor(rej, "refused", Some((j1, s3))),
                        Ok(())
                    );
                    assert_eq!(store.persist_job_report_cursor(j2, s4), Ok(()));
                    assert_eq!(store.job_report_cursors(), BTreeMap::from([(j1, s3), (j2, s4)]));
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
        let mut count_capped = InMemoryEventLogStore::with_rejected_limits(2, 1024);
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
                    Err(StoreError::Backend("rejected event count exceeds maximum 2".to_owned()))
                );
                assert_eq!(count_capped.rejected_reasons().len(), 2);

                let mut byte_capped = InMemoryEventLogStore::with_rejected_limits(10, 6);
                assert_eq!(byte_capped.persist_rejected(e1, "abcd"), Ok(()));
                assert_eq!(byte_capped.persist_rejected(e1, "ignored-big"), Ok(()));
                assert_eq!(
                    byte_capped.persist_rejected(e2, "efg"),
                    Err(StoreError::Backend(
                        "rejected reason byte total exceeds maximum 6".to_owned()
                    ))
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

            // Exhaust rejection capacity (0 slots), then attempt to persist `created`
            // without first persisting its causal parent `start`.
            let mut store = InMemoryEventLogStore::with_rejected_limits(0, 0);
            assert!(matches!(store.persist_accepted(&created), Err(StoreError::Backend(_))));
            assert_eq!(store.accepted(), []);

            // With open rejection slots, missing cause still fails closed without persisting.
            let mut open_store = InMemoryEventLogStore::new();
            assert!(matches!(open_store.persist_accepted(&created), Err(StoreError::Backend(_))));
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
                Err(StoreError::Backend(ref msg)) if msg.contains("causal depth mismatch")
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
}
