use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::*;
use crate::{AcceptedReportMetadata, ExpansionProposalIdentity, WorkerReportDigest};

struct DropSpyWorker {
    inner: DurableMockWorker,
    drops: Arc<AtomicUsize>,
}

impl Drop for DropSpyWorker {
    fn drop(&mut self) {
        let _ = self.drops.fetch_add(1, Ordering::SeqCst);
    }
}

impl WorkerPort<String> for DropSpyWorker {
    fn dispatch(&mut self, job: DispatchedJob<String>) -> Result<(), WorkerError> {
        self.inner.dispatch(job)
    }

    fn send_cancel(&mut self, job: JobId, signal: crate::CancelSignal) {
        self.inner.send_cancel(job, signal);
    }

    fn producer_provenance(&self, job: &DispatchedJob<String>) -> crate::ProducerProvenance {
        self.inner.producer_provenance(job)
    }

    fn poll_report(&mut self) -> Option<WorkerReport<String>> {
        self.inner.poll_report()
    }

    fn poll_durable_report(&mut self) -> Option<WorkerReport<String>> {
        self.inner.poll_durable_report()
    }

    fn poll_sequenced_report(&mut self) -> Option<crate::SequencedWorkerReport<String>> {
        self.inner.poll_sequenced_report()
    }

    fn acknowledge_report(&mut self, job: JobId) {
        self.inner.acknowledge_report(job);
    }

    fn unacknowledged_report(&self) -> Option<WorkerReport<String>> {
        self.inner.unacknowledged_report()
    }

    fn unacknowledged_report_seq(&self) -> Option<crate::JobReportSeq> {
        self.inner.unacknowledged_report_seq()
    }

    fn job_ownership(&self, job: JobId) -> WorkerJobOwnership {
        self.inner.job_ownership(job)
    }

    fn next_job_deadline(
        &self,
        target: crate::JobDeadlineTarget,
    ) -> Option<symbiote_kernel::EpochMillis> {
        self.inner.next_job_deadline(target)
    }

    fn current_epoch_millis(&self) -> Option<symbiote_kernel::EpochMillis> {
        self.inner.current_epoch_millis()
    }

    fn session_binding(&self) -> Option<SessionBinding> {
        self.inner.session_binding()
    }

    fn retention_state(&self) -> crate::domain::WorkerRetentionState {
        self.inner.retention_state()
    }

    fn verify_session_binding(&self, expected: SessionBinding) -> Result<(), WorkerSessionError> {
        self.inner.verify_session_binding(expected)
    }

    fn bind_session(&mut self, binding: SessionBinding) -> Result<(), WorkerSessionError> {
        self.inner.bind_session(binding)
    }

    fn session_initial_context(&self) -> Option<&Context<String>> {
        self.inner.session_initial_context()
    }

    fn verify_session_binding_with_context(
        &self,
        expected: SessionBinding,
        initial_context: &Context<String>,
    ) -> Result<(), WorkerSessionError> {
        self.inner.verify_session_binding_with_context(expected, initial_context)
    }

    fn bind_session_with_context(
        &mut self,
        binding: SessionBinding,
        initial_context: &Context<String>,
    ) -> Result<(), WorkerSessionError> {
        self.inner.bind_session_with_context(binding, initial_context)
    }

    fn restore_job_report_cursor(&mut self, job: JobId, cursor: crate::JobReportCursor) {
        self.inner.restore_job_report_cursor(job, cursor);
    }

    fn deliver_steering_guidance(&mut self, job: JobId, guidance: &[crate::SteeringGuidance]) {
        self.inner.deliver_steering_guidance(job, guidance);
    }
}

#[test]
fn preserves_foreign_worker_without_dropping_on_binding_mismatch() {
    let checked = (|| -> Option<()> {
        let a = make_running_durable_session(SessionId::const_new::<82>(), "goal-A")?;
        let b = make_running_durable_session(SessionId::const_new::<83>(), "goal-B")?;
        let binding_a = a.session_binding()?;
        let binding_b = b.session_binding()?;

        let drops = Arc::new(AtomicUsize::new(0));
        let spy = DropSpyWorker { inner: a.worker().clone(), drops: Arc::clone(&drops) };

        let res = Coordinator::try_recover(
            b.store().clone(),
            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
            spy,
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            b.contexts().clone(),
        );
        let Err((returned_worker, err)) = res else {
            return None;
        };
        assert_eq!(drops.load(Ordering::SeqCst), 0);
        assert_eq!(
            err,
            RuntimeError::WorkerSessionMismatch { expected: Some(binding_b), actual: binding_a }
        );
        // Returned worker can still recover its own Session A cleanly.
        let rec_a = Coordinator::try_recover(
            a.store().clone(),
            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
            returned_worker,
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            a.contexts().clone(),
        );
        assert!(rec_a.is_ok());
        assert_eq!(drops.load(Ordering::SeqCst), 0);
        drop(rec_a);
        assert_eq!(drops.load(Ordering::SeqCst), 1);
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

fn ref_fnv1a_128(bytes: &[u8]) -> u128 {
    let mut state: u128 = 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d;
    for &b in bytes {
        state ^= u128::from(b);
        state = state.wrapping_mul(0x0000_0000_0100_0000_0000_0000_0000_013b);
    }
    state
}

#[test]
fn canonical_digest_encoder_and_feed_match_reference_fnv1a128_bytes() {
    use symbiote_kernel::{FailureKind, RetrySafetyEvidence, RetryWitnessId};

    use crate::CanonicalDigestEncoder;

    let mut enc = CanonicalDigestEncoder::default();
    enc.write_bytes(b"hdr");
    enc.write_u8(0x2a);
    enc.write_u16(0x1234);
    enc.write_u64(0x0102_0304_0506_0708);
    enc.write_len(3);
    enc.write_len_prefixed_bytes(b"ab");
    enc.write_str("xy");

    let mut expected_bytes = Vec::new();
    expected_bytes.extend_from_slice(b"hdr");
    expected_bytes.push(0x2a);
    expected_bytes.extend_from_slice(&0x1234u16.to_le_bytes());
    expected_bytes.extend_from_slice(&0x0102_0304_0506_0708u64.to_le_bytes());
    expected_bytes.extend_from_slice(&3u64.to_le_bytes());
    expected_bytes.extend_from_slice(&2u64.to_le_bytes());
    expected_bytes.extend_from_slice(b"ab");
    expected_bytes.extend_from_slice(&2u64.to_le_bytes());
    expected_bytes.extend_from_slice(b"xy");
    assert_eq!(enc.finish_u128(), ref_fnv1a_128(&expected_bytes));

    let mut feed_enc = CanonicalDigestEncoder::new();
    feed_enc.write_context_item("alpha");
    feed_enc.write_context_item(&"beta".to_owned());
    feed_enc.write_context_item(b"raw".as_slice());
    feed_enc.write_context_item(&b"vec".to_vec());
    feed_enc.write_context_item(&"ref-str");
    feed_enc.write_context_item(&7u8);
    feed_enc.write_context_item(&513u16);
    feed_enc.write_context_item(&99_001u64);
    feed_enc.write_retry_safety_evidence(RetrySafetyEvidence::typed_semantics(
        RetryWitnessId::const_new::<11>(),
    ));
    feed_enc.write_retry_safety_evidence(RetrySafetyEvidence::explicit_policy(
        RetryWitnessId::const_new::<22>(),
    ));
    for kind in [
        FailureKind::CapabilityError,
        FailureKind::ValidationRejected,
        FailureKind::TimedOut,
        FailureKind::Cancelled,
    ] {
        feed_enc.write_failure_kind(kind);
    }

    let mut feed_bytes = Vec::new();
    feed_bytes.extend_from_slice(&5u64.to_le_bytes());
    feed_bytes.extend_from_slice(b"alpha");
    feed_bytes.extend_from_slice(&4u64.to_le_bytes());
    feed_bytes.extend_from_slice(b"beta");
    feed_bytes.extend_from_slice(&3u64.to_le_bytes());
    feed_bytes.extend_from_slice(b"raw");
    feed_bytes.extend_from_slice(&3u64.to_le_bytes());
    feed_bytes.extend_from_slice(b"vec");
    feed_bytes.extend_from_slice(&7u64.to_le_bytes());
    feed_bytes.extend_from_slice(b"ref-str");
    feed_bytes.push(7u8);
    feed_bytes.extend_from_slice(&513u16.to_le_bytes());
    feed_bytes.extend_from_slice(&99_001u64.to_le_bytes());
    feed_bytes.push(0u8);
    feed_bytes.extend_from_slice(&11u64.to_le_bytes());
    feed_bytes.push(1u8);
    feed_bytes.extend_from_slice(&22u64.to_le_bytes());
    feed_bytes.extend_from_slice(&[0u8, 1u8, 2u8, 3u8]);
    assert_eq!(feed_enc.finish_u128(), ref_fnv1a_128(&feed_bytes));
}

fn expected_succeeded_report_prefix() -> Vec<u8> {
    let mut bytes = Vec::new();
    bytes.extend_from_slice(b"symbiote:worker-report:v2");
    bytes.push(6u8);
    bytes.extend_from_slice(&7u64.to_le_bytes());
    bytes.extend_from_slice(&2u16.to_le_bytes());
    bytes.extend_from_slice(&2u64.to_le_bytes());
    bytes.extend_from_slice(&0u64.to_le_bytes());
    bytes.extend_from_slice(&6u64.to_le_bytes());
    bytes.extend_from_slice(b"step-a");
    bytes.push(0xff);
    bytes.extend_from_slice(&1u64.to_le_bytes());
    bytes.extend_from_slice(&6u64.to_le_bytes());
    bytes.extend_from_slice(b"step-b");
    bytes.push(0xff);
    bytes
}

#[test]
fn worker_report_digest_matches_checked_in_golden_vectors() {
    use symbiote_atlas::{PatternId, PatternVersion, sequence};
    use symbiote_kernel::{FailureKind, RetrySafetyEvidence, RetryWitnessId};

    let checked = (|| -> Option<()> {
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let pat = PatternId::try_new("remediation".to_owned()).ok()?;

        let succeeded_inline = WorkerReport::Succeeded {
            job: JobId::const_new::<7>(),
            outcome: GuardTag::const_new::<2>(),
            context_delta: vec!["step-a".to_owned(), "step-b".to_owned()],
            expansion: Some(ExpansionProposal::Inline(wf)),
        };
        let succeeded_pat_ref = WorkerReport::Succeeded {
            job: JobId::const_new::<7>(),
            outcome: GuardTag::const_new::<2>(),
            context_delta: vec!["step-a".to_owned(), "step-b".to_owned()],
            expansion: Some(ExpansionProposal::PatternRef {
                id: pat,
                version: Some(PatternVersion::const_new::<3>()),
            }),
        };
        let failed = WorkerReport::<String>::Failed {
            job: JobId::const_new::<7>(),
            reason: FailureKind::ValidationRejected,
        };
        let retry_ev = WorkerReport::<String>::RetryEvidence {
            job: JobId::const_new::<7>(),
            evidence: RetrySafetyEvidence::explicit_policy(RetryWitnessId::const_new::<42>()),
        };

        let mut failed_bytes = b"symbiote:worker-report:v2".to_vec();
        failed_bytes.push(7u8);
        failed_bytes.extend_from_slice(&7u64.to_le_bytes());
        failed_bytes.push(1u8);

        let mut retry_bytes = b"symbiote:worker-report:v2".to_vec();
        retry_bytes.push(3u8);
        retry_bytes.extend_from_slice(&7u64.to_le_bytes());
        retry_bytes.push(1u8);
        retry_bytes.extend_from_slice(&42u64.to_le_bytes());

        let mut pat_bytes = expected_succeeded_report_prefix();
        pat_bytes.push(2u8);
        pat_bytes.extend_from_slice(&11u64.to_le_bytes());
        pat_bytes.extend_from_slice(b"remediation");
        pat_bytes.push(1u8);
        pat_bytes.extend_from_slice(&3u16.to_le_bytes());

        let mut inline_bytes = expected_succeeded_report_prefix();
        inline_bytes.push(1u8);
        inline_bytes.extend_from_slice(&1u16.to_le_bytes());
        inline_bytes.extend_from_slice(&2u16.to_le_bytes());
        inline_bytes.extend_from_slice(&0u64.to_le_bytes());
        inline_bytes.extend_from_slice(&2u64.to_le_bytes());
        inline_bytes.extend_from_slice(&1u16.to_le_bytes());
        inline_bytes.extend_from_slice(&2u16.to_le_bytes());
        inline_bytes.extend_from_slice(&1u64.to_le_bytes());
        inline_bytes.extend_from_slice(&1u16.to_le_bytes());
        inline_bytes.extend_from_slice(&1u64.to_le_bytes());
        inline_bytes.extend_from_slice(&1u16.to_le_bytes());
        inline_bytes.extend_from_slice(&[0u8, 0u8]);
        inline_bytes.extend_from_slice(&1u64.to_le_bytes());
        inline_bytes.extend_from_slice(&2u16.to_le_bytes());
        inline_bytes.push(0u8);
        inline_bytes.extend_from_slice(&1u16.to_le_bytes());

        let d_inline =
            super::super::super::compute_worker_report_digest(&succeeded_inline).as_u128();
        let d_pat = super::super::super::compute_worker_report_digest(&succeeded_pat_ref).as_u128();
        let d_failed = super::super::super::compute_worker_report_digest(&failed).as_u128();
        let d_retry = super::super::super::compute_worker_report_digest(&retry_ev).as_u128();

        assert_eq!(d_inline, ref_fnv1a_128(&inline_bytes));
        assert_eq!(d_pat, ref_fnv1a_128(&pat_bytes));
        assert_eq!(d_failed, ref_fnv1a_128(&failed_bytes));
        assert_eq!(d_retry, ref_fnv1a_128(&retry_bytes));

        // Checked-in golden digest locks for canonical stability.
        assert_eq!(format!("{d_inline:032x}"), "c20ccd3266d54f956a0f247c9cf17986");
        assert_eq!(format!("{d_pat:032x}"), "00037710d2c3da095e3ed08701990079");
        assert_eq!(format!("{d_failed:032x}"), "61f168cec1b7f8e9e3b990030e5f210b");
        assert_eq!(format!("{d_retry:032x}"), "8d320d2ffb6c5f40bb02c81a95068735");
        assert_ne!(d_inline, d_pat);
        assert_ne!(d_failed, d_retry);
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn fails_on_overflowed_rejected_snapshot_and_initial_load_error() {
    struct OverflowSnapshotStore(EventLogSnapshot);

    impl EventLogStore for OverflowSnapshotStore {
        fn load_snapshot(&self) -> Result<EventLogSnapshot, StoreError> {
            Ok(self.0.clone())
        }

        fn persist_accepted(
            &mut self,
            _event: &symbiote_event_log::Accepted<Fact>,
        ) -> Result<(), StoreError> {
            Ok(())
        }

        fn persist_rejected(&mut self, _id: EventId, _reason: &str) -> Result<(), StoreError> {
            Ok(())
        }
    }

    let checked = (|| -> Option<()> {
        let mut rejected = Vec::with_capacity(symbiote_event_log::DEFAULT_MAX_REJECTED + 1);
        for seq in 1..=(symbiote_event_log::DEFAULT_MAX_REJECTED as u64 + 1) {
            rejected.push(EventId::try_new(1, seq).ok()?);
        }
        let store = OverflowSnapshotStore(EventLogSnapshot { accepted: Vec::new(), rejected });
        let overflow_err = Coordinator::try_recover(
            store,
            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
            MockWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::<String>::new(),
        )
        .err()
        .map(|(_, err)| err);
        assert_eq!(overflow_err, Some(RuntimeError::EventLogCapacityExceeded));

        let mut failing_coord = Coordinator::new(
            FailingStore::new(true, false, false),
            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
            MockWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::<String>::new(),
        );
        assert!(matches!(
            failing_coord.request_cancel(JobId::const_new::<1>()),
            Err(RuntimeError::Store(_))
        ));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn phase_and_fact_helpers_cover_all_job_and_non_job_fact_arms() {
    let checked = (|| -> Option<()> {
        let tag = GuardTag::const_new::<1>();
        let j1 = JobId::const_new::<1>();
        let j2 = JobId::const_new::<2>();
        let ctx_id = symbiote_context::ContextId::const_new::<1>();
        let ev_id = EventId::try_new(1, 1).ok()?;
        let cases = [
            (
                Fact::JobCreated {
                    job: j1,
                    scope: ROOT_SCOPE_ID,
                    revision: symbiote_kernel::RevisionId::const_new::<1>(),
                    transition: TransitionId::const_new::<1>(),
                    input_tokens: Vec::new(),
                    causes: Vec::new(),
                },
                JobPhase::Created,
            ),
            (
                Fact::JobSubmitted {
                    job: j1,
                    deadline_epoch_ms: None,
                    producer_descriptor_id: None,
                    consumed_guidance_count: None,
                    causes: Vec::new(),
                },
                JobPhase::Submitted,
            ),
            (
                Fact::JobRetried {
                    superseded: j1,
                    replacement: j2,
                    evidence_event: ev_id,
                    causes: Vec::new(),
                },
                JobPhase::Retried,
            ),
            (Fact::JobRunning { job: j1, causes: Vec::new() }, JobPhase::Running),
            (Fact::JobInDoubt { job: j1, causes: Vec::new() }, JobPhase::InDoubt),
            (Fact::CancelAcknowledged { job: j1, causes: Vec::new() }, JobPhase::CancelObserved),
            (
                Fact::JobSucceeded {
                    job: j1,
                    outcome: tag,
                    output_context_id: ctx_id,
                    proposed_expansion: None,
                    causes: Vec::new(),
                },
                JobPhase::Succeeded,
            ),
            (
                Fact::JobFailed {
                    job: j1,
                    reason: FailureKind::CapabilityError,
                    causes: Vec::new(),
                },
                JobPhase::Failed,
            ),
            (Fact::JobCancelled { job: j1, causes: Vec::new() }, JobPhase::Cancelled),
            (
                Fact::JobRetried {
                    superseded: j2,
                    replacement: j1,
                    evidence_event: ev_id,
                    causes: Vec::new(),
                },
                JobPhase::Created,
            ),
        ];

        let non_matching = JobId::const_new::<99>();
        for (fact, expected) in &cases {
            assert_eq!(crate::coordinator::next_phase_for_job_fact(fact, j1), Some(*expected));
            assert_eq!(crate::coordinator::next_phase_for_job_fact(fact, non_matching), None);
        }

        let non_phase_fact = Fact::SpliceRejected {
            scope: ROOT_SCOPE_ID,
            source_result_event: ev_id,
            reason: symbiote_kernel::SpliceRejectionReason::RevisionSpaceExhausted,
            causes: Vec::new(),
        };
        assert_eq!(crate::coordinator::next_phase_for_job_fact(&non_phase_fact, j1), None);
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn fact_worker_report_job_classifies_report_and_non_report_facts() {
    let checked = (|| -> Option<()> {
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let tag = GuardTag::const_new::<1>();
        let j1 = JobId::const_new::<1>();
        let ctx_id = symbiote_context::ContextId::const_new::<1>();
        let ev_id = EventId::try_new(1, 1).ok()?;
        let non_phase_fact = Fact::SpliceRejected {
            scope: ROOT_SCOPE_ID,
            source_result_event: ev_id,
            reason: symbiote_kernel::SpliceRejectionReason::RevisionSpaceExhausted,
            causes: Vec::new(),
        };
        assert_eq!(crate::coordinator::fact_worker_report_job(&non_phase_fact), None);
        assert_eq!(
            crate::coordinator::fact_worker_report_job(&Fact::JobRunning {
                job: j1,
                causes: Vec::new(),
            }),
            Some(j1)
        );
        let started_fact = Fact::SessionStarted {
            session: SessionId::const_new::<1>(),
            workflow: wf,
            initial_context_id: ctx_id,
            entry_outcome: tag,
            run_salt: None,
            causes: Vec::new(),
        };
        assert_eq!(crate::coordinator::fact_worker_report_job(&started_fact), None);
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn held_retry_evidence_matches_job_evidence_across_earlier_and_current_doubts() {
    let checked = (|| -> Option<()> {
        let tag = GuardTag::const_new::<1>();
        let j1 = JobId::const_new::<1>();
        let j2 = JobId::const_new::<2>();
        let j3 = JobId::const_new::<3>();
        let witness_a = RetryWitnessId::const_new::<1>();
        let witness_b = RetryWitnessId::const_new::<2>();
        let p1 = PlaceId::const_new::<1>();
        let p2 = PlaceId::const_new::<2>();
        let p3 = PlaceId::const_new::<3>();
        let p4 = PlaceId::const_new::<4>();
        let t1 = Transition::try_atomic(
            TransitionId::const_new::<1>(),
            vec![InputPort::dependency(p1, None)],
            vec![p2, p3],
            CapabilityId::const_new::<1>(),
        )
        .ok()?;
        let t2 = Transition::try_atomic(
            TransitionId::const_new::<2>(),
            vec![InputPort::dependency(p2, None)],
            vec![p4],
            CapabilityId::const_new::<2>(),
        )
        .ok()?;
        let t3 = Transition::try_atomic(
            TransitionId::const_new::<3>(),
            vec![InputPort::dependency(p3, None)],
            vec![p4],
            CapabilityId::const_new::<3>(),
        )
        .ok()?;
        let net = PetriNet::try_new(vec![p1, p2, p3, p4], vec![t1, t2, t3]).ok()?;
        let wf = WorkflowNet::try_new(net, p1, p4, Vec::new()).ok()?;

        let mut coord = make_coordinator(4);
        drop(coord.start_session(SessionId::const_new::<90>(), wf, Context::empty(), tag).ok()?);
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
        coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: j1,
            outcome: tag,
            context_delta: Vec::new(),
            expansion: None,
        });
        for _ in 0..6 {
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        }
        let ev_a = RetrySafetyEvidence::typed_semantics(witness_a);
        let ev_b = RetrySafetyEvidence::explicit_policy(witness_b);
        let check = |c: &Coordinator<
            String,
            InMemoryEventLogStore,
            InMemoryPatternCatalog<CapabilityId, GuardTag>,
            MockWorker,
            DeterministicEnv,
        >,
                     job: JobId,
                     evidence: RetrySafetyEvidence| {
            crate::coordinator::is_unacknowledged_report_already_persisted(
                &c.persisted,
                &c.catalog,
                &c.contexts,
                &c.persisted_report_metadata,
                &c.persisted_reports,
                &WorkerReport::RetryEvidence { job, evidence },
            )
        };
        assert!(!check(&coord, j2, ev_a));
        assert!(coord.mark_in_doubt(j2).is_ok());
        assert!(coord.mark_in_doubt(j3).is_ok());
        assert!(coord.record_retry_evidence(j3, ev_a).is_ok());
        assert!(!check(&coord, j2, ev_a));
        assert!(coord.record_retry_evidence(j2, ev_b).is_ok());
        assert!(!check(&coord, j2, ev_a));
        assert!(check(&coord, j2, ev_b));

        // Reconcile j2 and enter a second doubt: held unsequenced ev_b still counts as
        // already recorded so recovery/swap never re-admits stale evidence into doubt 2.
        coord.worker_mut().reports.push_back(WorkerReport::Reconciled { job: j2 });
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert!(coord.mark_in_doubt(j2).is_ok());
        assert!(check(&coord, j2, ev_b));
        assert!(!check(&coord, j2, ev_a));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn held_repeat_of_earlier_doubt_evidence_is_acknowledged_while_queued_new_evidence_persists() {
    let checked = (|| -> Option<()> {
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let tag = GuardTag::const_new::<1>();
        let j1 = JobId::const_new::<1>();
        let ev = RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<7>());

        let mut coord = Coordinator::new(
            CountdownFailStore { inner: InMemoryEventLogStore::new(), fail_on_accept: 0 },
            InMemoryPatternCatalog::new(),
            DurableMockWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
            ContextStore::new(),
        );
        drop(coord.start_session(SessionId::const_new::<91>(), wf, Context::empty(), tag).ok()?);
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        let _ = coord.worker_mut().in_flight.remove(&j1);
        assert!(coord.mark_in_doubt(j1).is_ok());
        assert!(coord.record_retry_evidence(j1, ev).is_ok());
        coord.worker_mut().reports.push_back(WorkerReport::Reconciled { job: j1 });
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert!(coord.mark_in_doubt(j1).is_ok());

        // Recover with a retained worker holding the stale unsequenced evidence from doubt 1.
        let mut stale_worker = DurableMockWorker::default();
        let binding = coord.session_binding()?;
        assert!(stale_worker.bind_session(binding).is_ok());
        stale_worker.unacked = Some(WorkerReport::RetryEvidence { job: j1, evidence: ev });

        let before_len = coord.view().event_log().accepted().len();
        let recovered = Coordinator::recover(
            CountdownFailStore { inner: coord.store().inner.clone(), fail_on_accept: 0 },
            InMemoryPatternCatalog::new(),
            stale_worker,
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
            coord.contexts().clone(),
        )
        .ok()?;
        // Recovery acknowledged the stale held evidence without adding any event.
        assert_eq!(recovered.worker().unacknowledged_report(), None);
        assert_eq!(recovered.view().event_log().accepted().len(), before_len);
        assert_eq!(recovered.view().job(j1).map(JobRecord::phase), Some(JobPhase::InDoubt));

        // A newly polled equal evidence report whose write fails transiently stays held
        // on the worker across `worker_mut()` until the store succeeds.
        let mut live = recovered;
        live.worker_mut().reports.push_back(WorkerReport::RetryEvidence { job: j1, evidence: ev });
        live.store_mut().fail_on_accept = 1;
        assert!(matches!(live.tick(), Err(RuntimeError::Store(_))));
        assert_eq!(
            live.worker().unacknowledged_report(),
            Some(WorkerReport::RetryEvidence { job: j1, evidence: ev })
        );
        let _ = live.worker_mut();
        assert_eq!(live.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(live.worker().unacknowledged_report(), None);
        assert_eq!(live.view().event_log().accepted().len(), before_len + 1);
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn repeated_unsequenced_worker_in_doubt_report_is_acknowledged_as_already_recorded() {
    let checked = (|| -> Option<()> {
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let tag = GuardTag::const_new::<1>();
        let j1 = JobId::const_new::<1>();
        let ev = RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<11>());

        // Case 1: worker puts job in doubt, coordinator crashes before ack (and even after
        // recording retry evidence in that doubt), then recovers with worker holding InDoubt.
        let mut coord = Coordinator::new(
            InMemoryEventLogStore::new(),
            InMemoryPatternCatalog::new(),
            DurableMockWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
            ContextStore::new(),
        );
        drop(
            coord
                .start_session(SessionId::const_new::<92>(), wf.clone(), Context::empty(), tag)
                .ok()?,
        );
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        coord.worker_mut().reports.push_back(WorkerReport::InDoubt { job: j1 });
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        let _ = coord.worker_mut().in_flight.remove(&j1);
        assert!(coord.record_retry_evidence(j1, ev).is_ok());

        let binding = coord.session_binding()?;
        let mut held_worker = DurableMockWorker::default();
        assert!(held_worker.bind_session(binding).is_ok());
        held_worker.unacked = Some(WorkerReport::InDoubt { job: j1 });

        let accepted_before = coord.view().event_log().accepted().len();
        let rejected_before = coord.view().event_log().rejected().len();
        let mut recovered = Coordinator::recover(
            coord.store().clone(),
            InMemoryPatternCatalog::new(),
            held_worker,
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
            coord.contexts().clone(),
        )
        .ok()?;
        assert_eq!(recovered.worker().unacknowledged_report(), None);
        assert_eq!(recovered.view().event_log().accepted().len(), accepted_before);
        assert_eq!(recovered.view().event_log().rejected().len(), rejected_before);

        // Reconcile back to Running, then hold InDoubt via worker swap: this is a new doubt.
        recovered.worker_mut().reports.push_back(WorkerReport::Reconciled { job: j1 });
        assert_eq!(recovered.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        recovered.worker_mut().unacked = Some(WorkerReport::InDoubt { job: j1 });
        assert_eq!(recovered.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(recovered.view().job(j1).map(JobRecord::phase), Some(JobPhase::InDoubt));

        // Case 2: coordinator itself marks job in doubt -> held worker InDoubt is refused once.
        let mut coord2 = Coordinator::new(
            InMemoryEventLogStore::new(),
            InMemoryPatternCatalog::new(),
            DurableMockWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
            ContextStore::new(),
        );
        drop(coord2.start_session(SessionId::const_new::<93>(), wf, Context::empty(), tag).ok()?);
        assert_eq!(coord2.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord2.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        let _ = coord2.worker_mut().in_flight.remove(&j1);
        assert!(coord2.mark_in_doubt(j1).is_ok());

        let mut held_worker2 = DurableMockWorker::default();
        assert!(held_worker2.bind_session(coord2.session_binding()?).is_ok());
        held_worker2.unacked = Some(WorkerReport::InDoubt { job: j1 });
        let mut recovered2 = Coordinator::recover(
            coord2.store().clone(),
            InMemoryPatternCatalog::new(),
            held_worker2,
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
            coord2.contexts().clone(),
        )
        .ok()?;
        assert_eq!(
            recovered2.worker().unacknowledged_report(),
            Some(WorkerReport::InDoubt { job: j1 })
        );
        assert_eq!(recovered2.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
        assert_eq!(recovered2.worker().unacknowledged_report(), None);
        assert_eq!(recovered2.view().event_log().rejected().len(), 1);
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn numbered_worker_takeover_after_unnumbered_reports_preserves_report_seq_1() {
    use crate::{JobReportCursor, JobReportSeq, OrderedWorkerPort, SequencedWorkerReport};
    let checked = (|| -> Option<()> {
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let tag = GuardTag::const_new::<1>();
        let j1 = JobId::const_new::<1>();

        // Start with an unnumbered worker emitting Started, InDoubt, and Reconciled.
        let mut coord = Coordinator::new(
            InMemoryEventLogStore::new(),
            InMemoryPatternCatalog::new(),
            DurableMockWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
            ContextStore::new(),
        );
        drop(coord.start_session(SessionId::const_new::<94>(), wf, Context::empty(), tag).ok()?);
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        for report in [
            WorkerReport::Started { job: j1 },
            WorkerReport::InDoubt { job: j1 },
            WorkerReport::Reconciled { job: j1 },
        ] {
            coord.worker_mut().reports.push_back(report);
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        }
        assert!(coord.store().job_report_cursors().is_empty());

        // A newly attached OrderedWorkerPort starts at seq 1; seq 1 must NOT be dropped
        // despite the three prior unnumbered reports.
        let mut numbered = OrderedWorkerPort::new(DurableMockWorker::default());
        assert!(
            numbered.bind_session_with_context(coord.session_binding()?, &Context::empty()).is_ok()
        );
        numbered.restore_job_seq(j1, JobReportSeq::INITIAL);
        assert!(
            numbered
                .enqueue_sequenced_report(SequencedWorkerReport {
                    seq: JobReportSeq::INITIAL,
                    report: WorkerReport::InDoubt { job: j1 },
                })
                .is_ok()
        );
        let mut recovered = Coordinator::recover(
            coord.store().clone(),
            InMemoryPatternCatalog::new(),
            numbered,
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
            coord.contexts().clone(),
        )
        .ok()?;
        assert_eq!(recovered.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(
            recovered.store().job_report_cursors().get(&j1),
            Some(&JobReportCursor::Next(JobReportSeq::const_new::<2>()))
        );

        // Emit seq 2 (Reconciled), then recover again: next expected cursor must be 3
        // (not 6), so seq 3 (Succeeded) completes the session cleanly.
        assert!(
            recovered
                .worker_mut()
                .enqueue_sequenced_report(SequencedWorkerReport {
                    seq: JobReportSeq::const_new::<2>(),
                    report: WorkerReport::Reconciled { job: j1 },
                })
                .is_ok()
        );
        assert_eq!(recovered.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(
            recovered.store().job_report_cursors().get(&j1),
            Some(&JobReportCursor::Next(JobReportSeq::const_new::<3>()))
        );

        let mut recovered2 = Coordinator::recover(
            recovered.store().clone(),
            InMemoryPatternCatalog::new(),
            recovered.worker().clone(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
            recovered.contexts().clone(),
        )
        .ok()?;
        assert!(
            recovered2
                .worker_mut()
                .enqueue_sequenced_report(SequencedWorkerReport {
                    seq: JobReportSeq::const_new::<3>(),
                    report: WorkerReport::Succeeded {
                        job: j1,
                        outcome: tag,
                        context_delta: Vec::new(),
                        expansion: None,
                    },
                })
                .is_ok()
        );
        assert_eq!(recovered2.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(recovered2.tick().map(|o| o.kind()), Ok(TickKind::Completed));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn duplicate_sequenced_report_across_worker_swap_is_dropped_and_watches_unowned_job() {
    use crate::{
        JobReportCursor, JobReportSeq, OrderedWorkerPort, ReportDropCause, SequencedWorkerReport,
    };
    let checked = (|| -> Option<()> {
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let tag = GuardTag::const_new::<1>();
        let j1 = JobId::const_new::<1>();
        let s1 = JobReportSeq::INITIAL;

        // Start session and submit j1, then recover with worker A holding Started(1).
        let mut initial = Coordinator::new(
            InMemoryEventLogStore::new(),
            InMemoryPatternCatalog::new(),
            OrderedWorkerPort::new(DurableMockWorker::default()),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
            ContextStore::new(),
        );
        drop(initial.start_session(SessionId::const_new::<95>(), wf, Context::empty(), tag).ok()?);
        assert_eq!(initial.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(initial.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        let binding = initial.session_binding()?;

        let mut worker_a = OrderedWorkerPort::new(DurableMockWorker::default());
        assert!(worker_a.bind_session_with_context(binding, &Context::empty()).is_ok());
        worker_a.restore_job_seq(j1, s1);
        assert!(
            worker_a
                .enqueue_sequenced_report(SequencedWorkerReport {
                    seq: s1,
                    report: WorkerReport::Started { job: j1 },
                })
                .is_ok()
        );
        // Pull Started(1) into worker_a's unacknowledged slot before recovery.
        assert_eq!(worker_a.poll_durable_report(), Some(WorkerReport::Started { job: j1 }));

        let mut coord = Coordinator::recover(
            initial.store().clone(),
            InMemoryPatternCatalog::new(),
            worker_a,
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
            initial.contexts().clone(),
        )
        .ok()?;

        // Swap in worker B holding a DIFFERENT report with the same seq 1 (InDoubt(1))
        // and owning nothing else.
        let mut worker_b = OrderedWorkerPort::new(DurableMockWorker::default());
        assert!(worker_b.bind_session_with_context(binding, &Context::empty()).is_ok());
        worker_b.restore_job_seq(j1, s1);
        assert!(
            worker_b
                .enqueue_sequenced_report(SequencedWorkerReport {
                    seq: s1,
                    report: WorkerReport::InDoubt { job: j1 },
                })
                .is_ok()
        );
        assert_eq!(worker_b.poll_durable_report(), Some(WorkerReport::InDoubt { job: j1 }));
        *coord.worker_mut() = worker_b;

        // Tick 1 accepts Started(1) (which was already queued first).
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::Running));
        assert_eq!(
            coord.store().job_report_cursor(j1),
            Some(JobReportCursor::Next(JobReportSeq::const_new::<2>()))
        );

        // Tick 2 drops worker B's conflicting InDoubt(1) with ReportDropped(NumberUsed)
        // instead of admitting it.
        let dropped = coord.tick().ok()?;
        assert_eq!(
            dropped,
            TickOutcome::ReportDropped {
                job: j1,
                cause: ReportDropCause::NumberUsed { seq: s1, other_recorded: true },
            }
        );
        assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::Running));
        assert_eq!(coord.worker().unacknowledged_report(), None);

        // Tick 3: worker B owns nothing after forgetting InDoubt(1), so watch_forgotten
        // marks the orphaned Running job InDoubt rather than wedging in Blocked.
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::InDoubt));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn recovery_reports_conflicting_held_seq_and_silently_drops_exact_repeat() {
    use crate::{JobReportSeq, OrderedWorkerPort, ReportDropCause, SequencedWorkerReport};
    let checked = (|| -> Option<()> {
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let tag = GuardTag::const_new::<1>();
        let j1 = JobId::const_new::<1>();
        let s1 = JobReportSeq::INITIAL;

        let mut coord = Coordinator::new(
            InMemoryEventLogStore::new(),
            InMemoryPatternCatalog::new(),
            OrderedWorkerPort::new(DurableMockWorker::default()),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
            ContextStore::new(),
        );
        drop(coord.start_session(SessionId::const_new::<97>(), wf, Context::empty(), tag).ok()?);
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert!(
            coord
                .worker_mut()
                .enqueue_sequenced_report(SequencedWorkerReport {
                    seq: s1,
                    report: WorkerReport::Started { job: j1 },
                })
                .is_ok()
        );
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        let binding = coord.session_binding()?;

        let mut worker_c = OrderedWorkerPort::new(DurableMockWorker::default());
        assert!(worker_c.bind_session_with_context(binding, &Context::empty()).is_ok());
        worker_c.restore_job_seq(j1, s1);
        assert!(
            worker_c
                .enqueue_sequenced_report(SequencedWorkerReport {
                    seq: s1,
                    report: WorkerReport::Reconciled { job: j1 },
                })
                .is_ok()
        );
        assert_eq!(worker_c.poll_durable_report(), Some(WorkerReport::Reconciled { job: j1 }));
        let mut rec_conflict = Coordinator::recover(
            coord.store().clone(),
            InMemoryPatternCatalog::new(),
            worker_c,
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
            coord.contexts().clone(),
        )
        .ok()?;
        assert_eq!(rec_conflict.mark_in_doubt(j1), Err(RuntimeError::PendingWorkerReport(j1)));
        assert_eq!(
            rec_conflict.tick().ok()?,
            TickOutcome::ReportDropped {
                job: j1,
                cause: ReportDropCause::NumberUsed { seq: s1, other_recorded: true },
            }
        );

        let mut worker_repeat = OrderedWorkerPort::new(DurableMockWorker::default());
        assert!(worker_repeat.bind_session_with_context(binding, &Context::empty()).is_ok());
        worker_repeat.restore_job_seq(j1, s1);
        assert!(
            worker_repeat
                .enqueue_sequenced_report(SequencedWorkerReport {
                    seq: s1,
                    report: WorkerReport::Started { job: j1 },
                })
                .is_ok()
        );
        assert_eq!(worker_repeat.poll_durable_report(), Some(WorkerReport::Started { job: j1 }));
        let rec_repeat = Coordinator::recover(
            coord.store().clone(),
            InMemoryPatternCatalog::new(),
            worker_repeat,
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
            coord.contexts().clone(),
        )
        .ok()?;
        assert_eq!(rec_repeat.worker().unacknowledged_report(), None);
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn dropped_sequenced_report_does_not_hide_overdue_cancel_and_handles_unknown_digest() {
    use crate::{JobReportSeq, OrderedWorkerPort, ReportDropCause, SequencedWorkerReport};
    let checked = (|| -> Option<()> {
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let tag = GuardTag::const_new::<1>();
        let j1 = JobId::const_new::<1>();
        let s1 = JobReportSeq::INITIAL;

        // Use a minimal store whose persisted seq 1 was a refusal (so no accepted digest
        // exists for seq 1): a queued second report with seq 1 gets other_recorded: false.
        let mut coord = Coordinator::new(
            InMemoryEventLogStore::new(),
            InMemoryPatternCatalog::new(),
            OrderedWorkerPort::new(DurableMockWorker::default()),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
            ContextStore::new(),
        );
        drop(coord.start_session(SessionId::const_new::<96>(), wf, Context::empty(), tag).ok()?);
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        let binding = coord.session_binding()?;

        // Worker A holds a refused Reconciled(1), then worker B holds Started(1) before tick.
        let mut worker_a = OrderedWorkerPort::new(DurableMockWorker::default());
        assert!(worker_a.bind_session_with_context(binding, &Context::empty()).is_ok());
        worker_a.restore_job_seq(j1, s1);
        assert!(
            worker_a
                .enqueue_sequenced_report(SequencedWorkerReport {
                    seq: s1,
                    report: WorkerReport::Reconciled { job: j1 },
                })
                .is_ok()
        );
        assert_eq!(worker_a.poll_durable_report(), Some(WorkerReport::Reconciled { job: j1 }));
        let mut rec = Coordinator::recover(
            coord.store().clone(),
            InMemoryPatternCatalog::new(),
            worker_a,
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
            coord.contexts().clone(),
        )
        .ok()?;

        let mut worker_b = OrderedWorkerPort::new(DurableMockWorker::default());
        assert!(worker_b.bind_session_with_context(binding, &Context::empty()).is_ok());
        worker_b.restore_job_seq(j1, s1);
        assert!(
            worker_b
                .enqueue_sequenced_report(SequencedWorkerReport {
                    seq: s1,
                    report: WorkerReport::Started { job: j1 },
                })
                .is_ok()
        );
        assert_eq!(worker_b.poll_durable_report(), Some(WorkerReport::Started { job: j1 }));
        *rec.worker_mut() = worker_b;

        // Tick 1 refuses Reconciled(1) and stores cursor Next(2).
        assert_eq!(rec.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
        // Tick 2 drops Started(1) with other_recorded: false (first seq 1 was refused).
        assert_eq!(
            rec.tick().ok()?,
            TickOutcome::ReportDropped {
                job: j1,
                cause: ReportDropCause::NumberUsed { seq: s1, other_recorded: false },
            }
        );
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn refused_held_report_on_swapped_worker_marks_unowned_running_job_in_doubt() {
    use crate::{JobReportSeq, OrderedWorkerPort, SequencedWorkerReport};
    let checked = (|| -> Option<()> {
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let tag = GuardTag::const_new::<1>();
        let j1 = JobId::const_new::<1>();
        let s1 = JobReportSeq::INITIAL;
        let s2 = JobReportSeq::const_new::<2>();

        // Worker A starts j1 in a normal poll (and does not remain in owned_jobs once
        // swapped to a same-session bound worker that runs nothing).
        let mut coord = Coordinator::new(
            InMemoryEventLogStore::new(),
            InMemoryPatternCatalog::new(),
            OrderedWorkerPort::new(MockWorker::default()),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
            ContextStore::new(),
        );
        drop(coord.start_session(SessionId::const_new::<98>(), wf, Context::empty(), tag).ok()?);
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert!(
            coord
                .worker_mut()
                .enqueue_sequenced_report(SequencedWorkerReport {
                    seq: s1,
                    report: WorkerReport::Started { job: j1 },
                })
                .is_ok()
        );
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::Running));
        let binding = coord.session_binding()?;

        // Swap in worker B (already bound to same session, runs nothing) holding a
        // Reconciled(2) report that the kernel will refuse while j1 is Running.
        let mut worker_b = OrderedWorkerPort::new(MockWorker::default());
        assert!(worker_b.bind_session_with_context(binding, &Context::empty()).is_ok());
        worker_b.restore_job_seq(j1, s2);
        assert!(
            worker_b
                .enqueue_sequenced_report(SequencedWorkerReport {
                    seq: s2,
                    report: WorkerReport::Reconciled { job: j1 },
                })
                .is_ok()
        );
        assert_eq!(worker_b.poll_durable_report(), Some(WorkerReport::Reconciled { job: j1 }));
        *coord.worker_mut() = worker_b;

        // Tick 1 refuses Reconciled(2) and retires it from worker B.
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
        assert_eq!(coord.worker().unacknowledged_report(), None);
        assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::Running));

        // Tick 2 detects that nobody owns j1 and marks it InDoubt instead of wedging.
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::InDoubt));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn fences_succeeded_canceled_job_and_ignores_non_report_worker_facts_on_restore() {
    let checked = (|| -> Option<()> {
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let tag = GuardTag::const_new::<1>();
        let j1 = JobId::const_new::<1>();
        let mut coord = make_coordinator(1);
        drop(
            coord
                .start_session(SessionId::const_new::<91>(), wf.clone(), Context::empty(), tag)
                .ok()?,
        );
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        let cancel_ev = coord.request_cancel(j1).ok()?.id();
        coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: j1,
            outcome: tag,
            context_delta: vec!["raced-success".to_owned()],
            expansion: None,
        });
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::Succeeded));
        assert_eq!(
            crate::coordinator::collect_outstanding_cancel_jobs(coord.view()).get(&j1),
            Some(&cancel_ev)
        );
        assert!(crate::coordinator::collect_retired_jobs(coord.view()).contains(&j1));

        let mut contexts = ContextStore::<String>::new();
        let init_ctx_id = contexts.intern(Context::empty()).ok()?;
        let mut state = symbiote_kernel::ExecutionState::new();
        let start_ev = EventId::try_new(WORKER_PRODUCER.as_u16(), 1).ok()?;
        let proposal = symbiote_event_log::Proposal::new(
            start_ev,
            symbiote_kernel::Command::StartSession {
                session: SessionId::const_new::<92>(),
                workflow: wf,
                initial_context_id: init_ctx_id,
                entry_outcome: tag,
                run_salt: None,
            },
        );
        let mut store = InMemoryEventLogStore::new();
        let decision = state
            .apply_with_contexts_and_persist(proposal, &contexts, |d| match d {
                Ok(acc) => store.persist_accepted(acc),
                Err((id, r)) => store.persist_rejected(id, &r.to_string()),
            })
            .ok()?;
        assert!(decision.is_ok());
        let recovered = Coordinator::try_recover(
            store,
            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
            DurableMockWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            contexts,
        );
        assert!(recovered.is_ok());
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

struct NoMetadataStore(InMemoryEventLogStore);

impl EventLogStore for NoMetadataStore {
    fn load_snapshot(&self) -> Result<EventLogSnapshot, StoreError> {
        self.0.load_snapshot()
    }

    fn persist_accepted(
        &mut self,
        event: &symbiote_event_log::Accepted<Fact>,
    ) -> Result<(), StoreError> {
        self.0.persist_accepted(event)
    }

    fn persist_accepted_with_metadata(
        &mut self,
        event: &symbiote_event_log::Accepted<Fact>,
        _metadata: &crate::AcceptedReportMetadata,
    ) -> Result<(), StoreError> {
        self.0.persist_accepted(event)
    }

    fn persist_rejected(&mut self, id: EventId, reason: &str) -> Result<(), StoreError> {
        self.0.persist_rejected(id, reason)
    }

    fn persist_rejected_with_cursor(
        &mut self,
        id: EventId,
        reason: &str,
        cursor: Option<(JobId, crate::JobReportCursor)>,
    ) -> Result<(), StoreError> {
        self.0.persist_rejected_with_cursor(id, reason, cursor)
    }

    fn persist_job_report_cursor(
        &mut self,
        job: JobId,
        cursor: crate::JobReportCursor,
    ) -> Result<(), StoreError> {
        self.0.persist_job_report_cursor(job, cursor)
    }

    fn job_report_cursors(&self) -> std::collections::BTreeMap<JobId, crate::JobReportCursor> {
        self.0.job_report_cursors()
    }
}

#[test]
fn deduplicates_succeeded_reports_across_metadata_and_fallback_branches() {
    let checked = (|| -> Option<()> {
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let tag = GuardTag::const_new::<1>();
        let other_tag = GuardTag::const_new::<2>();
        let j1 = JobId::const_new::<1>();
        let j2 = JobId::const_new::<2>();
        let catalog = InMemoryPatternCatalog::<CapabilityId, GuardTag>::new();
        let empty_meta = BTreeMap::new();
        let missing_proposal = ExpansionProposal::PatternRef {
            id: PatternId::try_new("missing-pattern".to_owned()).ok()?,
            version: None,
        };

        let mut succ_coord = Coordinator::new(
            NoMetadataStore(InMemoryEventLogStore::new()),
            catalog.clone(),
            MockWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::<String>::new(),
        );
        drop(
            succ_coord
                .start_session(SessionId::const_new::<93>(), wf, Context::empty(), tag)
                .ok()?,
        );
        assert_eq!(succ_coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(succ_coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        succ_coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
        assert_eq!(succ_coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        let succ_report = WorkerReport::Succeeded {
            job: j1,
            outcome: tag,
            context_delta: vec!["ok".to_owned()],
            expansion: None,
        };
        succ_coord.worker_mut().reports.push_back(succ_report.clone());
        assert_eq!(succ_coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

        let empty_reports = BTreeMap::new();
        let check_dup =
            |ctxs: &ContextStore<String>, meta: &BTreeMap<_, _>, report: &WorkerReport<String>| {
                crate::coordinator::is_unacknowledged_report_already_persisted(
                    &succ_coord.persisted,
                    &catalog,
                    ctxs,
                    meta,
                    &empty_reports,
                    report,
                )
            };
        let ok_delta = vec!["ok".to_owned()];
        let succ = |job, outcome, delta, expansion| WorkerReport::Succeeded {
            job,
            outcome,
            context_delta: delta,
            expansion,
        };
        assert!(!check_dup(
            succ_coord.contexts(),
            &empty_meta,
            &succ(j2, tag, ok_delta.clone(), None),
        ));
        assert!(!check_dup(
            succ_coord.contexts(),
            &empty_meta,
            &succ(j1, other_tag, ok_delta.clone(), None),
        ));
        assert!(check_dup(
            succ_coord.contexts(),
            &succ_coord.persisted_report_metadata,
            &succ_report,
        ));
        assert!(!check_dup(
            succ_coord.contexts(),
            &succ_coord.persisted_report_metadata,
            &succ(j1, tag, vec!["different".to_owned()], None),
        ));
        assert!(!check_dup(
            succ_coord.contexts(),
            &empty_meta,
            &succ(j1, tag, ok_delta, Some(missing_proposal)),
        ));
        assert!(!check_dup(&ContextStore::<String>::new(), &empty_meta, &succ_report));
        assert!(!check_dup(
            succ_coord.contexts(),
            &empty_meta,
            &succ(j1, tag, vec!["x".to_owned(); MAX_CONTEXT_ITEMS + 1], None),
        ));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn deduplicates_validation_rejected_and_failed_reports_across_metadata_branches() {
    let checked = (|| -> Option<()> {
        let (wf, tag, other_tag, j1, j2) = (
            sequence(vec![CapabilityId::const_new::<1>()]).ok()?,
            GuardTag::const_new::<1>(),
            GuardTag::const_new::<2>(),
            JobId::const_new::<1>(),
            JobId::const_new::<2>(),
        );
        let catalog = InMemoryPatternCatalog::<CapabilityId, GuardTag>::new();
        let (empty_meta, empty_reports) = (BTreeMap::new(), BTreeMap::new());
        let missing_proposal = ExpansionProposal::PatternRef {
            id: PatternId::try_new("missing-pattern".to_owned()).ok()?,
            version: None,
        };
        let mut val_coord = Coordinator::new(
            NoMetadataStore(InMemoryEventLogStore::new()),
            catalog.clone(),
            MockWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::<String>::new(),
        );
        drop(
            val_coord
                .start_session(SessionId::const_new::<94>(), wf, Context::empty(), tag)
                .ok()?,
        );
        for _ in 0..2 {
            assert_eq!(val_coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        }
        val_coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
        assert_eq!(val_coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        let succ = |job, outcome, context_delta, expansion| WorkerReport::Succeeded {
            job,
            outcome,
            context_delta,
            expansion,
        };
        let missing_exp_report = succ(j1, tag, Vec::new(), Some(missing_proposal.clone()));
        val_coord.worker_mut().reports.push_back(missing_exp_report.clone());
        assert_eq!(val_coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

        let check_dup = |ctxs: &ContextStore<String>,
                         meta: &BTreeMap<_, _>,
                         reports: &BTreeMap<_, _>,
                         report: &WorkerReport<String>| {
            crate::coordinator::is_unacknowledged_report_already_persisted(
                &val_coord.persisted,
                &catalog,
                ctxs,
                meta,
                reports,
                report,
            )
        };
        let (ctxs, mem, exact) = (
            val_coord.contexts(),
            &val_coord.persisted_report_metadata,
            &val_coord.persisted_reports,
        );
        let check_empty =
            |r: &WorkerReport<String>| check_dup(ctxs, &empty_meta, &empty_reports, r);
        let failed = |job, reason| WorkerReport::Failed { job, reason };
        for neg in [
            succ(j2, tag, Vec::new(), None),
            missing_exp_report.clone(),
            succ(j1, tag, vec!["x".to_owned(); MAX_CONTEXT_ITEMS + 1], None),
            succ(j1, tag, vec!["small".to_owned()], None),
            failed(j1, FailureKind::ValidationRejected),
            failed(j2, FailureKind::ValidationRejected),
            failed(j1, FailureKind::CapabilityError),
            WorkerReport::RetryEvidence {
                job: j1,
                evidence: RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<3>()),
            },
        ] {
            assert!(!check_empty(&neg));
        }
        for neg_mem in [
            succ(j1, other_tag, Vec::new(), None),
            succ(j1, other_tag, Vec::new(), Some(missing_proposal.clone())),
            succ(j1, tag, vec!["other".to_owned()], Some(missing_proposal)),
            missing_exp_report.clone(),
        ] {
            assert!(!check_dup(ctxs, mem, &empty_reports, &neg_mem));
        }
        assert!(check_dup(ctxs, mem, exact, &missing_exp_report));
        assert!(!check_dup(ctxs, mem, exact, &failed(j1, FailureKind::ValidationRejected)));
        assert!(!check_dup(
            &ContextStore::<String>::new(),
            &empty_meta,
            &empty_reports,
            &succ(j1, tag, Vec::new(), None),
        ));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn deduplicates_cancelled_and_cancel_acknowledged_and_non_running_validation_failures() {
    let checked = (|| -> Option<()> {
        let (wf, tag, j1, j2) = (
            sequence(vec![CapabilityId::const_new::<1>()]).ok()?,
            GuardTag::const_new::<1>(),
            JobId::const_new::<1>(),
            JobId::const_new::<2>(),
        );
        let catalog = InMemoryPatternCatalog::<CapabilityId, GuardTag>::new();
        let (empty_meta, empty_reports) = (BTreeMap::new(), BTreeMap::new());
        let mut cancel_coord = make_coordinator(1);
        drop(
            cancel_coord
                .start_session(SessionId::const_new::<95>(), wf.clone(), Context::empty(), tag)
                .ok()?,
        );
        for _ in 0..2 {
            assert_eq!(cancel_coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        }
        cancel_coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
        assert_eq!(cancel_coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        let cancel_acc = cancel_coord.request_cancel(j1).ok()?;
        let wrong_event = EventId::try_new(9, 99).ok()?;
        cancel_coord.worker_mut().reports.extend([
            WorkerReport::CancelAcknowledged { job: j1, cancel_event: cancel_acc.id() },
            WorkerReport::Failed { job: j1, reason: FailureKind::Cancelled },
        ]);
        for _ in 0..2 {
            assert_eq!(cancel_coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        }

        let check_cancel = |report: &WorkerReport<String>| {
            crate::coordinator::is_unacknowledged_report_already_persisted(
                &cancel_coord.persisted,
                &catalog,
                cancel_coord.contexts(),
                &empty_meta,
                &empty_reports,
                report,
            )
        };
        for (report, expected) in [
            (WorkerReport::CancelAcknowledged { job: j1, cancel_event: cancel_acc.id() }, true),
            (WorkerReport::CancelAcknowledged { job: j1, cancel_event: wrong_event }, false),
            (WorkerReport::CancelAcknowledged { job: j2, cancel_event: cancel_acc.id() }, false),
            (WorkerReport::Failed { job: j1, reason: FailureKind::Cancelled }, true),
            (WorkerReport::Failed { job: j2, reason: FailureKind::Cancelled }, false),
        ] {
            assert_eq!(check_cancel(&report), expected);
        }
        let cancel_ev_id = cancel_coord.store().accepted().last()?.id();
        let cancel_report = WorkerReport::Failed { job: j1, reason: FailureKind::Cancelled };
        let check_mem = |reports: &BTreeMap<_, _>| {
            crate::coordinator::is_unacknowledged_report_already_persisted(
                &cancel_coord.persisted,
                &catalog,
                cancel_coord.contexts(),
                &empty_meta,
                reports,
                &cancel_report,
            )
        };
        assert!(check_mem(&cancel_coord.persisted_reports));
        assert!(!check_mem(&BTreeMap::from([(cancel_ev_id, WorkerReport::Started { job: j1 },)])));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn deduplicates_succeeded_reports_against_in_memory_exact_reports() {
    let checked = (|| -> Option<()> {
        let (wf, tag, j1) = (
            sequence(vec![CapabilityId::const_new::<1>()]).ok()?,
            GuardTag::const_new::<1>(),
            JobId::const_new::<1>(),
        );
        let catalog = InMemoryPatternCatalog::<CapabilityId, GuardTag>::new();
        let empty_meta = BTreeMap::new();
        let mut plain = make_coordinator(1);
        drop(plain.start_session(SessionId::const_new::<101>(), wf, Context::empty(), tag).ok()?);
        for _ in 0..2 {
            assert_eq!(plain.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        }
        let ok_a = WorkerReport::Succeeded {
            job: j1,
            outcome: tag,
            context_delta: vec!["a".to_owned()],
            expansion: None,
        };
        let ok_b = WorkerReport::Succeeded {
            job: j1,
            outcome: tag,
            context_delta: vec!["b".to_owned()],
            expansion: None,
        };
        plain.worker_mut().reports.extend([WorkerReport::Started { job: j1 }, ok_a.clone()]);
        for _ in 0..2 {
            assert_eq!(plain.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        }
        let check = |r: &WorkerReport<String>| {
            crate::coordinator::is_unacknowledged_report_already_persisted(
                &plain.persisted,
                &catalog,
                plain.contexts(),
                &empty_meta,
                &plain.persisted_reports,
                r,
            )
        };
        assert!(check(&ok_a));
        assert!(!check(&ok_b));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn deduplicates_succeeded_inline_expansion_reports_across_metadata_branches() {
    let checked = (|| -> Option<()> {
        let (wf, wf_a, wf_b, tag, j1) = (
            sequence(vec![CapabilityId::const_new::<1>()]).ok()?,
            sequence(vec![CapabilityId::const_new::<2>()]).ok()?,
            sequence(vec![CapabilityId::const_new::<3>()]).ok()?,
            GuardTag::const_new::<1>(),
            JobId::const_new::<1>(),
        );
        let pid_a = PatternId::try_new("pat-a".to_owned()).ok()?;
        let v1 = PatternVersion::const_new::<1>();
        let catalog = InMemoryPatternCatalog::<CapabilityId, GuardTag>::new();
        let (empty_meta, empty_reports) = (BTreeMap::new(), BTreeMap::new());
        let mut inline_c = Coordinator::new(
            NoMetadataStore(InMemoryEventLogStore::new()),
            catalog.clone(),
            MockWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::<String>::new(),
        );
        drop(
            inline_c
                .start_session(SessionId::const_new::<102>(), wf, Context::empty(), tag)
                .ok()?,
        );
        for _ in 0..2 {
            assert_eq!(inline_c.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        }
        let inline_a = WorkerReport::Succeeded {
            job: j1,
            outcome: tag,
            context_delta: Vec::new(),
            expansion: Some(ExpansionProposal::Inline(wf_a)),
        };
        let inline_b = WorkerReport::Succeeded {
            job: j1,
            outcome: tag,
            context_delta: Vec::new(),
            expansion: Some(ExpansionProposal::Inline(wf_b)),
        };
        inline_c.worker_mut().reports.extend([WorkerReport::Started { job: j1 }, inline_a.clone()]);
        for _ in 0..2 {
            assert_eq!(inline_c.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        }
        let inline_ev_id = inline_c.store().0.accepted().last()?.id();
        let resolved_meta = BTreeMap::from([(
            inline_ev_id,
            AcceptedReportMetadata {
                resolved_pattern: Some((pid_a, v1)),
                ..AcceptedReportMetadata::default()
            },
        )]);
        let check = |meta: &BTreeMap<_, _>, r: &WorkerReport<String>| {
            crate::coordinator::is_unacknowledged_report_already_persisted(
                &inline_c.persisted,
                &catalog,
                inline_c.contexts(),
                meta,
                &empty_reports,
                r,
            )
        };
        assert!(check(&inline_c.persisted_report_metadata, &inline_a));
        assert!(!check(&empty_meta, &inline_b));
        assert!(!check(&resolved_meta, &inline_a));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn deduplicates_succeeded_pattern_ref_reports_across_legacy_and_pinned_branches() {
    let checked = (|| -> Option<()> {
        let (wf, wf_a, tag, j1) = (
            sequence(vec![CapabilityId::const_new::<1>()]).ok()?,
            sequence(vec![CapabilityId::const_new::<2>()]).ok()?,
            GuardTag::const_new::<1>(),
            JobId::const_new::<1>(),
        );
        let (pid_a, pid_b, pid_missing) = (
            PatternId::try_new("pat-a".to_owned()).ok()?,
            PatternId::try_new("pat-b".to_owned()).ok()?,
            PatternId::try_new("pat-missing".to_owned()).ok()?,
        );
        let (v1, v2) = (PatternVersion::const_new::<1>(), PatternVersion::const_new::<2>());
        let mut catalog = InMemoryPatternCatalog::<CapabilityId, GuardTag>::new();
        catalog.register(Pattern::new(pid_a.clone(), v1, wf_a.clone())).ok()?;
        catalog.register(Pattern::new(pid_b.clone(), v1, wf_a)).ok()?;
        let (empty_meta, empty_reports) = (BTreeMap::new(), BTreeMap::new());

        let mut pat_c = Coordinator::new(
            NoMetadataStore(InMemoryEventLogStore::new()),
            catalog.clone(),
            MockWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::<String>::new(),
        );
        drop(pat_c.start_session(SessionId::const_new::<103>(), wf, Context::empty(), tag).ok()?);
        for _ in 0..2 {
            assert_eq!(pat_c.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        }
        let pat_report = |id, version| WorkerReport::Succeeded {
            job: j1,
            outcome: tag,
            context_delta: Vec::new(),
            expansion: Some(ExpansionProposal::PatternRef { id, version }),
        };
        let pat_a_v1 = pat_report(pid_a.clone(), Some(v1));
        let pat_a_v2 = pat_report(pid_a.clone(), Some(v2));
        let pat_b_latest = pat_report(pid_b, None);
        let pat_missing = pat_report(pid_missing, None);
        pat_c.worker_mut().reports.extend([WorkerReport::Started { job: j1 }, pat_a_v1.clone()]);
        for _ in 0..2 {
            assert_eq!(pat_c.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        }
        let pat_ev_id = pat_c.store().0.accepted().last()?.id();
        let pinned_only_meta = BTreeMap::from([(
            pat_ev_id,
            AcceptedReportMetadata {
                resolved_pattern: Some((pid_a, v1)),
                ..AcceptedReportMetadata::default()
            },
        )]);
        let check = |meta: &BTreeMap<_, _>, r: &WorkerReport<String>| {
            crate::coordinator::is_unacknowledged_report_already_persisted(
                &pat_c.persisted,
                &catalog,
                pat_c.contexts(),
                meta,
                &empty_reports,
                r,
            )
        };
        // Legacy metadata-free path falls back to proposal.resolve(catalog).
        assert!(check(&empty_meta, &pat_a_v1));
        assert!(!check(&empty_meta, &pat_missing));
        // Pinned resolved_pattern path checks exact id and pinned version.
        assert!(check(&pinned_only_meta, &pat_a_v1));
        assert!(!check(&pinned_only_meta, &pat_a_v2));
        assert!(!check(&pinned_only_meta, &pat_b_latest));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn deduplicates_direct_validation_rejected_failures_across_metadata_branches() {
    let checked = (|| -> Option<()> {
        let (wf, tag, j1) = (
            sequence(vec![CapabilityId::const_new::<1>()]).ok()?,
            GuardTag::const_new::<1>(),
            JobId::const_new::<1>(),
        );
        let catalog = InMemoryPatternCatalog::<CapabilityId, GuardTag>::new();
        let (empty_meta, empty_reports) = (BTreeMap::new(), BTreeMap::new());
        let mut val_c = Coordinator::new(
            NoMetadataStore(InMemoryEventLogStore::new()),
            catalog.clone(),
            MockWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::<String>::new(),
        );
        drop(val_c.start_session(SessionId::const_new::<104>(), wf, Context::empty(), tag).ok()?);
        for _ in 0..2 {
            assert_eq!(val_c.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        }
        let val_report = WorkerReport::Failed { job: j1, reason: FailureKind::ValidationRejected };
        val_c.worker_mut().reports.extend([WorkerReport::Started { job: j1 }, val_report.clone()]);
        for _ in 0..2 {
            assert_eq!(val_c.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        }
        let val_ev_id = val_c.store().0.accepted().last()?.id();
        let val_digest = val_c.persisted_report_metadata.get(&val_ev_id)?.report_digest?;
        let wrong_digest = WorkerReportDigest::from_u128(0xdead_beef);
        let check = |meta: &BTreeMap<_, _>, reports: &BTreeMap<_, _>| {
            crate::coordinator::is_unacknowledged_report_already_persisted(
                &val_c.persisted,
                &catalog,
                val_c.contexts(),
                meta,
                reports,
                &val_report,
            )
        };
        assert!(check(&empty_meta, &val_c.persisted_reports));
        assert!(check(&val_c.persisted_report_metadata, &empty_reports));
        for bad_meta in [
            AcceptedReportMetadata {
                report_digest: Some(wrong_digest),
                ..AcceptedReportMetadata::default()
            },
            AcceptedReportMetadata {
                succeeded_outcome: Some(tag),
                report_digest: Some(val_digest),
                ..AcceptedReportMetadata::default()
            },
            AcceptedReportMetadata {
                expansion_identity: Some(ExpansionProposalIdentity::None),
                succeeded_outcome: Some(tag),
                report_digest: Some(val_digest),
                ..AcceptedReportMetadata::default()
            },
        ] {
            assert!(!check(&BTreeMap::from([(val_ev_id, bad_meta)]), &empty_reports));
        }
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn deduplicates_timed_out_failures_across_reason_in_memory_and_metadata_branches() {
    let checked = (|| -> Option<()> {
        let (wf, tag, j1) = (
            sequence(vec![CapabilityId::const_new::<1>()]).ok()?,
            GuardTag::const_new::<1>(),
            JobId::const_new::<1>(),
        );
        let catalog = InMemoryPatternCatalog::<CapabilityId, GuardTag>::new();
        let (empty_meta, empty_reports) = (BTreeMap::new(), BTreeMap::new());
        let wrong_digest = WorkerReportDigest::from_u128(0xdead_beef);
        let mut fail_c = Coordinator::new(
            NoMetadataStore(InMemoryEventLogStore::new()),
            catalog.clone(),
            MockWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::<String>::new(),
        );
        drop(fail_c.start_session(SessionId::const_new::<105>(), wf, Context::empty(), tag).ok()?);
        for _ in 0..2 {
            assert_eq!(fail_c.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        }
        let timeout_report = WorkerReport::Failed { job: j1, reason: FailureKind::TimedOut };
        let cap_err_report = WorkerReport::Failed { job: j1, reason: FailureKind::CapabilityError };
        fail_c
            .worker_mut()
            .reports
            .extend([WorkerReport::Started { job: j1 }, timeout_report.clone()]);
        for _ in 0..2 {
            assert_eq!(fail_c.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        }
        let fail_ev_id = fail_c.store().0.accepted().last()?.id();
        let forged_fail = BTreeMap::from([(fail_ev_id, WorkerReport::Started { job: j1 })]);
        let check = |meta: &BTreeMap<_, _>, reports: &BTreeMap<_, _>, r: &WorkerReport<String>| {
            crate::coordinator::is_unacknowledged_report_already_persisted(
                &fail_c.persisted,
                &catalog,
                fail_c.contexts(),
                meta,
                reports,
                r,
            )
        };
        assert!(!check(&empty_meta, &empty_reports, &cap_err_report));
        assert!(!check(
            &empty_meta,
            &empty_reports,
            &WorkerReport::Failed { job: JobId::const_new::<2>(), reason: FailureKind::TimedOut },
        ));
        assert!(check(&empty_meta, &fail_c.persisted_reports, &timeout_report));
        assert!(!check(&empty_meta, &forged_fail, &timeout_report));
        for bad_meta in [
            AcceptedReportMetadata {
                expansion_identity: Some(ExpansionProposalIdentity::None),
                ..AcceptedReportMetadata::default()
            },
            AcceptedReportMetadata {
                succeeded_outcome: Some(tag),
                ..AcceptedReportMetadata::default()
            },
            AcceptedReportMetadata {
                report_digest: Some(wrong_digest),
                ..AcceptedReportMetadata::default()
            },
        ] {
            assert!(!check(
                &BTreeMap::from([(fail_ev_id, bad_meta)]),
                &empty_reports,
                &timeout_report
            ));
        }
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn ignores_succeeded_against_non_running_validation_rejected_failure() {
    let checked = (|| -> Option<()> {
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let tag = GuardTag::const_new::<1>();
        let j1 = JobId::const_new::<1>();
        let catalog = InMemoryPatternCatalog::<CapabilityId, GuardTag>::new();
        let (empty_meta, empty_reports) = (BTreeMap::new(), BTreeMap::new());
        let mut sub_fail = make_coordinator(1);
        drop(sub_fail.start_session(SessionId::const_new::<96>(), wf, Context::empty(), tag).ok()?);
        for _ in 0..2 {
            assert_eq!(sub_fail.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        }
        sub_fail
            .worker_mut()
            .reports
            .push_back(WorkerReport::Failed { job: j1, reason: FailureKind::ValidationRejected });
        assert_eq!(sub_fail.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        let ok_report = WorkerReport::Succeeded {
            job: j1,
            outcome: tag,
            context_delta: Vec::new(),
            expansion: None,
        };
        assert!(!crate::coordinator::is_unacknowledged_report_already_persisted(
            &sub_fail.persisted,
            &catalog,
            sub_fail.contexts(),
            &empty_meta,
            &empty_reports,
            &ok_report,
        ));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn cancel_ack_with_token_ignores_cancel_acknowledged_from_sibling_job() {
    let checked = (|| -> Option<()> {
        let tag = GuardTag::const_new::<1>();
        let p1 = PlaceId::const_new::<1>();
        let p2 = PlaceId::const_new::<2>();
        let p3 = PlaceId::const_new::<3>();
        let p4 = PlaceId::const_new::<4>();
        let t1 = Transition::try_atomic(
            TransitionId::const_new::<1>(),
            vec![InputPort::dependency(p1, None)],
            vec![p2, p3],
            CapabilityId::const_new::<1>(),
        )
        .ok()?;
        let t2 = Transition::try_atomic(
            TransitionId::const_new::<2>(),
            vec![InputPort::dependency(p2, None)],
            vec![p4],
            CapabilityId::const_new::<2>(),
        )
        .ok()?;
        let t3 = Transition::try_atomic(
            TransitionId::const_new::<3>(),
            vec![InputPort::dependency(p3, None)],
            vec![p4],
            CapabilityId::const_new::<3>(),
        )
        .ok()?;
        let net = PetriNet::try_new(vec![p1, p2, p3, p4], vec![t1, t2, t3]).ok()?;
        let wf = WorkflowNet::try_new(net, p1, p4, Vec::new()).ok()?;
        let mut coord = make_coordinator(4);
        drop(coord.start_session(SessionId::const_new::<111>(), wf, Context::empty(), tag).ok()?);
        let j1 = JobId::const_new::<1>();
        let j2 = JobId::const_new::<2>();
        let j3 = JobId::const_new::<3>();
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
        coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: j1,
            outcome: tag,
            context_delta: Vec::new(),
            expansion: None,
        });
        for _ in 0..6 {
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        }
        coord.worker_mut().reports.push_back(WorkerReport::Started { job: j2 });
        coord.worker_mut().reports.push_back(WorkerReport::Started { job: j3 });
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        let cancel_j2 = coord.request_cancel(j2).ok()?;
        let cancel_j3 = coord.request_cancel(j3).ok()?;
        coord
            .worker_mut()
            .reports
            .push_back(WorkerReport::CancelAcknowledged { job: j2, cancel_event: cancel_j2.id() });
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        let catalog = InMemoryPatternCatalog::<CapabilityId, GuardTag>::new();
        let empty_meta = BTreeMap::new();
        let empty_reports = BTreeMap::new();
        assert!(!crate::coordinator::is_unacknowledged_report_already_persisted(
            &coord.persisted,
            &catalog,
            coord.contexts(),
            &empty_meta,
            &empty_reports,
            &WorkerReport::CancelAcknowledged { job: j3, cancel_event: cancel_j3.id() },
        ));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn sequenced_cursor_authority_deduplicates_validation_rejected_and_refuses_duplicate_seq2() {
    let checked = (|| -> Option<()> {
        let tag = GuardTag::const_new::<1>();
        let j1 = JobId::const_new::<1>();
        let s1 = crate::JobReportSeq::const_new::<1>();
        let s2 = crate::JobReportSeq::const_new::<2>();
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;

        // 1. Sequenced worker persists Started(seq=1), then crash-recovers with duplicate
        //    Started(seq=2): durable cursor is Next(2), so seq=2 MUST NOT auto-ack!
        let mut c1 = Coordinator::new(
            InMemoryEventLogStore::new(),
            InMemoryPatternCatalog::new(),
            crate::OrderedWorkerPort::new(DurableMockWorker::default()),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::<String>::new(),
        );
        drop(
            c1.start_session(SessionId::const_new::<112>(), wf.clone(), Context::empty(), tag)
                .ok()?,
        );
        assert_eq!(c1.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(c1.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(
            c1.worker_mut().enqueue_sequenced_report(crate::SequencedWorkerReport {
                seq: s1,
                report: WorkerReport::Started { job: j1 },
            }),
            Ok(())
        );
        assert_eq!(c1.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(c1.view().job(j1).map(JobRecord::phase), Some(JobPhase::Running));

        let mut w_dup_seq2 = crate::OrderedWorkerPort::new(DurableMockWorker::default());
        w_dup_seq2.bind_session_with_context(c1.session_binding()?, &Context::empty()).ok()?;
        w_dup_seq2.restore_job_cursor(j1, crate::JobReportCursor::Next(s2));
        assert_eq!(
            w_dup_seq2.enqueue_sequenced_report(crate::SequencedWorkerReport {
                seq: s2,
                report: WorkerReport::Started { job: j1 },
            }),
            Ok(())
        );
        assert_eq!(w_dup_seq2.poll_durable_report(), Some(WorkerReport::Started { job: j1 }));
        let mut rec_dup = Coordinator::try_recover(
            c1.store().clone(),
            InMemoryPatternCatalog::new(),
            w_dup_seq2,
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            c1.contexts().clone(),
        )
        .ok()?;
        assert_eq!(rec_dup.worker().unacknowledged_report_seq(), Some(s2));
        assert_eq!(rec_dup.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));

        // 2. Sequenced worker persists ValidationRejected Succeeded(seq=2) and crashes
        //    before ack: fresh recovery auto-acks via durable cursor authority (zero refusals).
        let missing_succ = WorkerReport::Succeeded {
            job: j1,
            outcome: tag,
            context_delta: vec!["bad".to_owned()],
            expansion: Some(ExpansionProposal::PatternRef {
                id: PatternId::try_new("missing/seq".to_owned()).ok()?,
                version: None,
            }),
        };
        assert_eq!(
            c1.worker_mut().enqueue_sequenced_report(crate::SequencedWorkerReport {
                seq: s2,
                report: missing_succ.clone(),
            }),
            Ok(())
        );
        let mut w_before_ack = c1.worker().clone();
        assert_eq!(w_before_ack.poll_durable_report(), Some(missing_succ));
        assert_eq!(c1.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(c1.view().job(j1).map(JobRecord::phase), Some(JobPhase::Failed));

        let mut rec_val = Coordinator::try_recover(
            c1.store().clone(),
            InMemoryPatternCatalog::new(),
            w_before_ack,
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            c1.contexts().clone(),
        )
        .ok()?;
        assert_eq!(rec_val.worker().unacknowledged_report(), None);
        assert_eq!(rec_val.tick().map(|o| o.kind()), Ok(TickKind::Idle));
        assert_eq!(rec_val.store().rejected_reasons(), &[]);
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn job_report_seq_max_persists_exhausted_cursor_across_fresh_recovery() {
    let checked = (|| -> Option<()> {
        let tag = GuardTag::const_new::<1>();
        let j1 = JobId::const_new::<1>();
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;

        let mut coord = Coordinator::new(
            InMemoryEventLogStore::new(),
            InMemoryPatternCatalog::new(),
            crate::OrderedWorkerPort::new(DurableMockWorker::default()),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::<String>::new(),
        );
        drop(coord.start_session(SessionId::const_new::<113>(), wf, Context::empty(), tag).ok()?);
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        coord
            .worker_mut()
            .restore_job_cursor(j1, crate::JobReportCursor::Next(crate::JobReportSeq::MAX));
        assert_eq!(
            coord.worker_mut().enqueue_sequenced_report(crate::SequencedWorkerReport {
                seq: crate::JobReportSeq::MAX,
                report: WorkerReport::Started { job: j1 },
            }),
            Ok(())
        );
        let mut w_before_ack = coord.worker().clone();
        assert_eq!(w_before_ack.poll_durable_report(), Some(WorkerReport::Started { job: j1 }));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(
            coord.store().job_report_cursors().get(&j1),
            Some(&crate::JobReportCursor::Exhausted)
        );

        // Fresh recovery restores Exhausted cursor, retires unacked MAX report, and rejects further enqueues.
        let mut rec = Coordinator::try_recover(
            coord.store().clone(),
            InMemoryPatternCatalog::new(),
            w_before_ack,
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            coord.contexts().clone(),
        )
        .ok()?;
        assert_eq!(rec.worker().unacknowledged_report(), None);
        assert_eq!(
            rec.worker_mut().enqueue_sequenced_report(crate::SequencedWorkerReport {
                seq: crate::JobReportSeq::MAX,
                report: WorkerReport::Failed { job: j1, reason: FailureKind::TimedOut },
            }),
            Err(crate::ReportOrderError::SequenceExhausted { job: j1 })
        );
        Some(())
    })();
    assert_eq!(checked, Some(()));
}
