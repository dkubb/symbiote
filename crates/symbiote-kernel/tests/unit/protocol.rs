use symbiote_context::{ContextError, ContextId};
use symbiote_event_log::{CausalRecord, EventId};
use symbiote_petri::{
    FireError, GuardTag, InputPort, PetriNet, PlaceId, PortKind, SpliceError, Transition,
    TransitionId, WorkflowNet,
};

#[cfg(feature = "serde")]
use symbiote_kernel::Command;
#[cfg(feature = "serde")]
use symbiote_kernel::SessionRunSalt;
use symbiote_kernel::{
    CapabilityId, CompositeEntryRejectionReason, FailureKind, INITIAL_REVISION_ID, JobId, JobPhase,
    KernelToken, ROOT_SCOPE_ID, RetrySafetyEvidence, RetryWitnessId, RevisionId, SessionId,
    SpliceRejectionReason,
};
use symbiote_kernel::{Fact, KernelError};

fn sample_facts_for_causes(
    wf: WorkflowNet<CapabilityId, GuardTag>,
    e1: EventId,
    e2: EventId,
) -> Vec<Fact> {
    let t1 = TransitionId::const_new::<1>();
    let ctx = ContextId::const_new::<1>();
    let tag = GuardTag::const_new::<1>();
    let tok = KernelToken::new(e1, ctx, tag);
    let job = JobId::const_new::<1>();
    let job2 = JobId::const_new::<2>();
    let child_scope = symbiote_kernel::ScopeInstanceId::const_new::<2>();
    vec![
        Fact::SessionStarted {
            session: SessionId::const_new::<1>(),
            workflow: wf.clone(),
            initial_context_id: ctx,
            entry_outcome: tag,
            run_salt: None,
            causes: vec![],
        },
        Fact::JobCreated {
            scope: ROOT_SCOPE_ID,
            revision: INITIAL_REVISION_ID,
            job,
            transition: t1,
            input_tokens: vec![(PortKind::Dependency, tok)],
            causes: vec![e1],
        },
        Fact::CompositeEntered {
            parent_scope: ROOT_SCOPE_ID,
            child_scope,
            parent_revision: INITIAL_REVISION_ID,
            transition: t1,
            consumed_tokens: vec![tok],
            entry_context_id: ctx,
            entry_outcome: tag,
            causes: vec![e1],
        },
        Fact::CompositeEntryRejected {
            parent_scope: ROOT_SCOPE_ID,
            parent_revision: INITIAL_REVISION_ID,
            transition: t1,
            consumed_tokens: vec![tok],
            reason: CompositeEntryRejectionReason::ContextLimitExceeded,
            causes: vec![e1],
        },
        Fact::CompositeExited {
            parent_scope: ROOT_SCOPE_ID,
            child_scope,
            exit_token: tok,
            causes: vec![e1, e2],
        },
        Fact::JobSubmitted {
            job,
            deadline_epoch_ms: None,
            producer_descriptor_id: None,
            consumed_guidance_count: None,
            causes: vec![e1],
        },
        Fact::JobRunning { job, causes: vec![e1] },
        Fact::JobInDoubt { job, causes: vec![e1] },
        Fact::RetryEvidenceRecorded {
            job,
            evidence: RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<7>()),
            causes: vec![e1],
        },
        Fact::JobRetried {
            superseded: job,
            replacement: job2,
            evidence_event: e2,
            causes: vec![e1, e2],
        },
        Fact::CancelRequested { job, causes: vec![e1] },
        Fact::CancelAcknowledged { job, causes: vec![e1, e2] },
        Fact::JobSucceeded {
            job,
            outcome: tag,
            output_context_id: ctx,
            proposed_expansion: Some(wf),
            causes: vec![e1],
        },
        Fact::JobFailed { job, reason: FailureKind::TimedOut, causes: vec![e1] },
        Fact::JobCancelled { job, causes: vec![e1] },
        Fact::LateNotificationRecorded { job, detail: "late result".to_owned(), causes: vec![e1] },
        Fact::SpliceAdmitted {
            scope: ROOT_SCOPE_ID,
            source_result_event: e2,
            new_revision: RevisionId::const_new::<2>(),
            causes: vec![e1, e2],
        },
        Fact::SpliceRejected {
            scope: ROOT_SCOPE_ID,
            source_result_event: e2,
            reason: SpliceRejectionReason::PlaceLimitExceeded,
            causes: vec![e1, e2],
        },
        Fact::AdmissionsPaused { session: None, causes: vec![e1] },
        Fact::AdmissionsResumed { session: None, causes: vec![e2] },
    ]
}

fn sample_multi_session_facts(ctx: ContextId, e1: EventId, e2: EventId) -> Vec<Fact> {
    vec![
        Fact::SessionCompleted {
            session: SessionId::const_new::<1>(),
            head_context_id: ctx,
            causes: vec![e1, e2],
        },
        Fact::SessionCancelled { session: SessionId::const_new::<1>(), causes: vec![e1] },
        Fact::ContextUpdated {
            session: SessionId::const_new::<1>(),
            previous_head: ctx,
            context_id: ContextId::const_new::<2>(),
            causes: vec![e1],
        },
    ]
}

#[test]
fn fact_causal_record_exposes_declared_causes_for_all_variants() {
    let p1 = PlaceId::const_new::<1>();
    let p2 = PlaceId::const_new::<2>();
    let t1 = TransitionId::const_new::<1>();
    let cap = CapabilityId::const_new::<1>();
    let wf = Transition::try_atomic(t1, vec![InputPort::dependency(p1, None)], vec![p2], cap)
        .ok()
        .and_then(|tr| PetriNet::try_new(vec![p1, p2], vec![tr]).ok())
        .and_then(|net| WorkflowNet::try_new(net, p1, p2, Vec::new()).ok());
    let events = EventId::try_new(1, 1).ok().zip(EventId::try_new(1, 2).ok());
    let guidance = symbiote_kernel::SteeringGuidance::try_new("focus".to_owned()).ok();
    let checked = wf.zip(events).zip(guidance).map(|((wf, (e1, e2)), guidance)| {
        let mut facts = sample_facts_for_causes(wf, e1, e2);
        facts.extend(sample_multi_session_facts(ContextId::const_new::<1>(), e1, e2));
        facts.push(Fact::SteeringGuidanceQueued { session: None, guidance, causes: vec![e1] });
        assert_eq!(facts[0].causes(), &[]);
        for fact in &facts[1..] {
            assert_ne!(fact.causes(), []);
        }
    });
    assert_eq!(checked, Some(()));
}

#[test]
fn kernel_error_display_covers_all_variants() {
    let checked = EventId::try_new(1, 1).ok().map(|e1| {
        let scope = ROOT_SCOPE_ID;
        let job = JobId::const_new::<1>();
        let t1 = TransitionId::const_new::<1>();
        let errors = vec![
            KernelError::SessionAlreadyStarted,
            KernelError::SessionNotStarted,
            KernelError::UnknownScope(scope),
            KernelError::ScopeAlreadyExists(scope),
            KernelError::CannotExitRootScope,
            KernelError::MissingExitToken { scope, index: 0, available: 0 },
            KernelError::UnknownJob(job),
            KernelError::DuplicateJob(job),
            KernelError::ExpectedAtomicTransition(t1),
            KernelError::ExpectedCompositeTransition(t1),
            KernelError::CompositeEntryContextMismatch {
                expected: Some(ContextId::const_new::<1>()),
                supplied: ContextId::const_new::<2>(),
            },
            KernelError::CompositeEntryContextMismatch {
                expected: None,
                supplied: ContextId::const_new::<2>(),
            },
            KernelError::CompositeEntryStillAdmissible { scope, transition: t1 },
            KernelError::Petri(FireError::UnknownTransition(t1)),
            KernelError::InvalidPhaseTransition { job, phase: JobPhase::Created },
            KernelError::CancelAlreadyRequested(job),
            KernelError::CancelNotRequested(job),
            KernelError::CancelRequestMismatch { job, expected: e1, supplied: e1 },
            KernelError::ObservedCancellationForbidsSuccess(job),
            KernelError::InvalidObservedCancelFailure { job, reason: FailureKind::CapabilityError },
            KernelError::RetryEvidenceNotFound { job, evidence_event: e1 },
            KernelError::RetryEvidenceLimitExceeded {
                job,
                max: symbiote_kernel::MAX_RETRY_EVIDENCE_PER_JOB,
            },
            KernelError::CancelRequestedForbidsRetry(job),
            KernelError::LateNotificationRequiresTerminalPredecessor {
                job,
                phase: JobPhase::Running,
            },
            KernelError::LateNotificationLimitExceeded {
                job,
                max: symbiote_kernel::MAX_LATE_NOTIFICATIONS_PER_JOB,
            },
            KernelError::SessionLateNotificationLimitExceeded {
                max: symbiote_kernel::MAX_LATE_NOTIFICATIONS_PER_SESSION,
            },
            KernelError::PendingExpansionNotFound { scope, source_result_event: e1 },
            KernelError::RevisionNotStrictlyIncreasing {
                current: INITIAL_REVISION_ID,
                proposed: INITIAL_REVISION_ID,
            },
            KernelError::SpliceRejected(SpliceError::UnknownTargetTransition(t1)),
            KernelError::SpliceStillAdmissible { scope, source_result_event: e1 },
            KernelError::MissingContext(ContextId::const_new::<1>()),
            KernelError::JobOutputNotMonotonic {
                job,
                output_context_id: ContextId::const_new::<2>(),
            },
            KernelError::Context(ContextError::LimitExceeded),
            KernelError::ReplayLogMismatch(e1),
            KernelError::EventIdConflict(e1),
            KernelError::EventLogCapacityExceeded,
            KernelError::AdmissionsPaused,
            KernelError::InvalidSteeringTransition {
                current: symbiote_kernel::CoordinatorSteeringState::Paused,
                target: symbiote_kernel::CoordinatorSteeringState::Paused,
            },
            KernelError::SteeringGuidanceQueueFull {
                max: symbiote_kernel::MAX_PENDING_STEERING_GUIDANCE,
            },
        ];

        for err in errors {
            assert_ne!(err.to_string(), "");
        }
    });
    assert_eq!(checked, Some(()));
}

#[cfg(feature = "serde")]
#[test]
fn command_and_fact_serde_round_trip() -> Result<(), Box<dyn std::error::Error>> {
    let cmd = Command::RecordLateNotification {
        job: JobId::const_new::<5>(),
        detail: "superseded ack".to_owned(),
    };
    let encoded = serde_json::to_string(&cmd)?;
    let decoded: Command = serde_json::from_str(&encoded)?;
    assert_eq!(decoded, cmd);

    let e1 = EventId::try_new(1, 1)?;
    let e2 = EventId::try_new(2, 1)?;
    let reject_cmd = Command::RejectSplice { scope: ROOT_SCOPE_ID, source_result_event: e2 };
    let reject_cmd_json = serde_json::to_string(&reject_cmd)?;
    assert_eq!(serde_json::from_str::<Command>(&reject_cmd_json)?, reject_cmd);

    let reject_fact = Fact::SpliceRejected {
        scope: ROOT_SCOPE_ID,
        source_result_event: e2,
        reason: SpliceRejectionReason::PlaceLimitExceeded,
        causes: vec![e2, e1],
    };
    let reject_fact_json = serde_json::to_string(&reject_fact)?;
    assert_eq!(serde_json::from_str::<Fact>(&reject_fact_json)?, reject_fact);

    for reason in [
        CompositeEntryRejectionReason::ContextLimitExceeded,
        CompositeEntryRejectionReason::RecordTooLarge,
        CompositeEntryRejectionReason::InvalidRecord,
    ] {
        let reject_comp_cmd = Command::RejectCompositeEntry {
            parent_scope: ROOT_SCOPE_ID,
            transition: TransitionId::const_new::<1>(),
            selected_indices: vec![0, 0],
            reason,
        };
        let reject_comp_cmd_json = serde_json::to_string(&reject_comp_cmd)?;
        assert_eq!(serde_json::from_str::<Command>(&reject_comp_cmd_json)?, reject_comp_cmd);
    }

    // Legacy or tampered JSON carrying removed or unknown fields fails closed.
    let legacy_enter = r#"{"EnterComposite":{"parent_scope":1,"child_scope":2,"transition":1,"selected_indices":[0],"entry_context_id":1,"entry_outcome":2}}"#;
    assert!(serde_json::from_str::<Command>(legacy_enter).is_err());
    let tampered_reject = r#"{"RejectCompositeEntry":{"parent_scope":1,"transition":1,"selected_indices":[0,0],"reason":"context_limit_exceeded","extra":1}}"#;
    assert!(serde_json::from_str::<Command>(tampered_reject).is_err());

    let tok = KernelToken::new(e1, ContextId::const_new::<1>(), GuardTag::const_new::<1>());
    let reject_comp_fact = Fact::CompositeEntryRejected {
        parent_scope: ROOT_SCOPE_ID,
        parent_revision: INITIAL_REVISION_ID,
        transition: TransitionId::const_new::<1>(),
        consumed_tokens: vec![tok],
        reason: CompositeEntryRejectionReason::ContextLimitExceeded,
        causes: vec![e1],
    };
    let reject_comp_fact_json = serde_json::to_string(&reject_comp_fact)?;
    assert_eq!(serde_json::from_str::<Fact>(&reject_comp_fact_json)?, reject_comp_fact);

    // Unknown or misspelled fields must fail closed on both Command and Fact.
    assert!(
            serde_json::from_str::<Command>(
                r#"{"ReportSuccess":{"job":1,"outcome":1,"output_context_id":1,"proposed_expansoin":null}}"#
            )
            .is_err()
        );
    assert!(
            serde_json::from_str::<Fact>(
                r#"{"JobSucceeded":{"job":1,"outcome":1,"output_context_id":1,"proposed_expansoin":null,"causes":[{"producer":1,"seq":1}]}}"#
            )
            .is_err()
        );

    // Durable job deadline metadata round-trips when present and omits / defaults to None
    // for backwards compatibility with legacy logs.
    let deadline_job = JobId::const_new::<1>();
    let deadline = symbiote_kernel::EpochMillis::from_millis(1_700_000_005_000);
    let submitted_with_deadline = Fact::JobSubmitted {
        job: deadline_job,
        deadline_epoch_ms: Some(deadline),
        producer_descriptor_id: None,
        consumed_guidance_count: None,
        causes: vec![e1],
    };
    let submitted_json = serde_json::to_string(&submitted_with_deadline)?;
    assert!(submitted_json.contains("deadline_epoch_ms"));
    assert!(!submitted_json.contains("producer_descriptor_id"));
    assert!(!submitted_json.contains("consumed_guidance_count"));
    assert_eq!(serde_json::from_str::<Fact>(&submitted_json)?, submitted_with_deadline);

    let descriptor_id = symbiote_kernel::ArtifactDigest::from_bytes(b"producer-descriptor-v1")?;
    let submitted_with_provenance = Fact::JobSubmitted {
        job: deadline_job,
        deadline_epoch_ms: Some(deadline),
        producer_descriptor_id: Some(descriptor_id),
        consumed_guidance_count: Some(symbiote_kernel::ConsumedGuidanceCount::const_new::<2>()),
        causes: vec![e1],
    };
    let provenance_json = serde_json::to_string(&submitted_with_provenance)?;
    assert!(provenance_json.contains("producer_descriptor_id"));
    assert!(provenance_json.contains("consumed_guidance_count"));
    assert_eq!(serde_json::from_str::<Fact>(&provenance_json)?, submitted_with_provenance);

    let submitted_legacy = Fact::JobSubmitted {
        job: deadline_job,
        deadline_epoch_ms: None,
        producer_descriptor_id: None,
        consumed_guidance_count: None,
        causes: vec![e1],
    };
    let legacy_json = serde_json::to_string(&submitted_legacy)?;
    assert!(!legacy_json.contains("deadline_epoch_ms"));
    assert!(!legacy_json.contains("producer_descriptor_id"));
    assert!(!legacy_json.contains("consumed_guidance_count"));
    assert_eq!(serde_json::from_str::<Fact>(&legacy_json)?, submitted_legacy);
    Ok(())
}

#[cfg(feature = "serde")]
#[test]
fn session_started_salt_serde_round_trip() -> Result<(), Box<dyn std::error::Error>> {
    let (p1, p2) = (PlaceId::const_new::<1>(), PlaceId::const_new::<2>());
    let tr = Transition::try_atomic(
        TransitionId::const_new::<1>(),
        vec![InputPort::dependency(p1, None)],
        vec![p2],
        CapabilityId::const_new::<1>(),
    )?;
    let wf = WorkflowNet::try_new(PetriNet::try_new(vec![p1, p2], vec![tr])?, p1, p2, vec![])?;
    let unsalted_fact = Fact::SessionStarted {
        session: SessionId::const_new::<1>(),
        workflow: wf.clone(),
        initial_context_id: ContextId::const_new::<1>(),
        entry_outcome: GuardTag::const_new::<1>(),
        run_salt: None,
        causes: Vec::new(),
    };
    let unsalted_json = serde_json::to_string(&unsalted_fact)?;
    assert!(!unsalted_json.contains("run_salt"));
    assert_eq!(serde_json::from_str::<Fact>(&unsalted_json)?, unsalted_fact);

    let salted_fact = Fact::SessionStarted {
        session: SessionId::const_new::<1>(),
        workflow: wf,
        initial_context_id: ContextId::const_new::<1>(),
        entry_outcome: GuardTag::const_new::<1>(),
        run_salt: Some(SessionRunSalt::const_new::<42>()),
        causes: Vec::new(),
    };
    let salted_json = serde_json::to_string(&salted_fact)?;
    assert!(salted_json.contains(r#""run_salt":42"#));
    assert_eq!(serde_json::from_str::<Fact>(&salted_json)?, salted_fact);
    Ok(())
}

mod job_record {
    use symbiote_event_log::{CausalDepth, EventId};
    use symbiote_petri::TransitionId;

    use symbiote_kernel::JobRecord;
    use symbiote_kernel::{
        CapabilityId, EpochMillis, JobId, JobLifecycle, JobPhase, RevisionId, ScopeInstanceId,
        SessionId,
    };

    #[test]
    fn accessors_project_lifecycle_state() {
        let checked = (|| -> Option<()> {
            let e1 = EventId::try_new(1, 2).ok()?;
            let e2 = EventId::try_new(1, 3).ok()?;
            let e3 = EventId::try_new(2, 4).ok()?;
            let dl = EpochMillis::from_millis(4_000);
            let mut rec = JobRecord {
                job_id: JobId::const_new::<1>(),
                session_id: SessionId::const_new::<1>(),
                scope: ScopeInstanceId::const_new::<1>(),
                revision: RevisionId::const_new::<1>(),
                transition: TransitionId::const_new::<1>(),
                capability: CapabilityId::const_new::<1>(),
                lifecycle: JobLifecycle::InDoubt { in_doubt_event: e1, cancel_request: Some(e2) },
                input_tokens: Vec::new(),
                causal_depth: CausalDepth::ZERO,
                deadline_epoch_ms: Some(dl),
                producer_descriptor_id: None,
            };
            assert_eq!(rec.phase(), JobPhase::InDoubt);
            assert!(rec.is_cancel_requested());
            assert_eq!(rec.cancel_requested_event(), Some(e2));
            assert_eq!(rec.in_doubt_event(), Some(e1));
            assert_eq!(rec.cancel_observed_deadline(), None);

            rec.lifecycle = JobLifecycle::CancelObserved {
                cancel_event: e2,
                ack_event: e3,
                bounding_deadline: Some(dl),
            };
            assert_eq!(rec.phase(), JobPhase::CancelObserved);
            assert_eq!(rec.cancel_observed_deadline(), Some(dl));
            assert_eq!(rec.in_doubt_event(), None);
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }
}

mod multi_session_protocol {
    use symbiote_context::ContextId;
    use symbiote_event_log::{CausalRecord as _, EventId};

    use symbiote_kernel::{
        CoordinatorSteeringState, SessionId, SessionLateNotificationCount, SessionStatus,
        SteeringGuidance,
    };
    use symbiote_kernel::{Fact, KernelError, SessionRecord};

    #[test]
    fn multi_session_facts_and_errors_format_and_preserve_causes() {
        let checked = (|| -> Option<()> {
            let e1 = EventId::try_new(1, 1).ok()?;
            let e2 = EventId::try_new(1, 2).ok()?;
            let s1 = SessionId::const_new::<1>();
            let s2 = SessionId::const_new::<2>();
            let c1 = ContextId::const_new::<1>();
            let c2 = ContextId::const_new::<2>();
            let g = SteeringGuidance::try_new("focus-s1".to_owned()).ok()?;

            let facts = vec![
                Fact::SessionCompleted { session: s1, head_context_id: c2, causes: vec![e1] },
                Fact::SessionCancelled { session: s2, causes: vec![e2] },
                Fact::ContextUpdated {
                    session: s1,
                    previous_head: c1,
                    context_id: c2,
                    causes: vec![e1],
                },
                Fact::AdmissionsPaused { session: Some(s1), causes: vec![e1] },
                Fact::AdmissionsResumed { session: Some(s1), causes: vec![e2] },
                Fact::SteeringGuidanceQueued { session: Some(s1), guidance: g, causes: vec![e1] },
            ];
            for fact in &facts {
                assert_eq!(fact.causes().len(), 1);
                #[cfg(feature = "serde")]
                {
                    let encoded = serde_json::to_string(fact).ok()?;
                    let decoded: Fact = serde_json::from_str(&encoded).ok()?;
                    assert_eq!(&decoded, fact);
                }
            }

            let record = SessionRecord {
                session_id: s1,
                status: SessionStatus::Active,
                initial_context_id: c1,
                head: c2,
                run_salt: None,
                start_event: e1,
                steering_state: CoordinatorSteeringState::Running,
                late_notification_count: SessionLateNotificationCount::ZERO,
            };
            assert_eq!(record.session_id, s1);
            assert_eq!(record.head, c2);

            let errors = [
                KernelError::UnknownSession(s2),
                KernelError::SessionWorkflowMismatch { session: s2 },
                KernelError::SessionNotActive { session: s2, status: SessionStatus::Cancelled },
                KernelError::InvalidSessionTransition {
                    session: s1,
                    current: SessionStatus::Completed,
                    target: SessionStatus::Cancelled,
                },
                KernelError::SessionNotReadyToComplete(s1),
                KernelError::ContextOwnedByAnotherSession {
                    context_id: c1,
                    owner: s1,
                    requester: s2,
                },
                KernelError::CrossSessionTokenMix { expected: s1, actual: s2 },
                KernelError::SessionContextNotMonotonic { session: s1, head: c1, supplied: c2 },
            ];
            for err in &errors {
                assert_ne!(err.to_string(), "");
            }
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }
}
