use core::num::{NonZeroU16, NonZeroU32, NonZeroU64};
use core::str::FromStr as _;
use core::time::Duration;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use proptest::prelude::*;
use symbiote_adapter_cli::{CliFailureClass, CliFailureDiagnostic, WorkerProgressTelemetry};
use symbiote_babl::{CausalParents, ClaimStatus, FormatVersion as BablFormatVersion, SignalSource};
use symbiote_context::ContextId;
use symbiote_event_log::{EventCapacity, EventId};
use symbiote_kernel::{Fact, FailureKind, JobId, RetrySafetyEvidence, RetryWitnessId};
use symbiote_petri::GuardTag;
use symbiote_runtime::{
    BablSignalLogError, BoundedResourceKind, InMemorySignalLogStore, ManualClock, MonotonicInstant,
    SoftLimitCrossing, resolve_commit_oid,
};

use symbiote_babl_runner::{
    ActiveBreachDecision, CompletionBreachDecision, CostBudgetMicros, DEFAULT_MAX_DEFERRED_SIGNALS,
    DEFAULT_MAX_TRACKED_BREACH_JOBS, DeferredSignalLimit, JobTelemetrySample, LatencyBudgetMs,
    OperationalSignalKind, RunPlanTelemetryEmitter, SignalLogOpenFailureKind, SignalSinkMode,
    TelemetryBudget, TokenBudgetLimit, TrackedBreachCapacity, build_operational_signal_event,
    classify_open_failure, is_provider_parse_rejection, operational_signal_stratum,
    operational_signal_subgraph, operational_signal_subgraph_spec, operational_signal_target_layer,
    persist_soft_limit_crossings_with_store, sanitize_signal_summary, write_soft_limit_warnings,
    write_unsaved_signals_warning,
};

fn job_id_from_u64(raw: u64) -> JobId {
    NonZeroU64::new(raw).and_then(|n| JobId::try_new(n).ok()).unwrap_or_else(JobId::const_new::<1>)
}

fn observation_summaries(em: &RunPlanTelemetryEmitter) -> Vec<String> {
    em.signal_log()
        .accepted()
        .iter()
        .filter_map(|accepted| match accepted.payload().body() {
            symbiote_babl::SignalBody::Observation(obs) => Some(obs.summary.as_str().to_owned()),
            _ => None,
        })
        .collect()
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(16))]

    #[test]
    fn telemetry_domains_and_emitter_enforce_invariants(
        kind_idx in 0usize..4,
        class_idx in 0usize..13,
        lat_raw in 1u32..=10_000,
        tok_raw in 1u32..=10_000,
        cost_raw in 1u32..=10_000,
        hex in "[0-9a-f]{40}",
    ) {
        let kind = OperationalSignalKind::members()[kind_idx];
        prop_assert_eq!(OperationalSignalKind::from_str(kind.as_str()), Ok(kind));
        let (rc, rt) = operational_signal_subgraph_spec(kind);
        let (c, t) = operational_signal_subgraph(kind);
        prop_assert_eq!(c.len(), rc.len());
        prop_assert_eq!(t.len(), rt.len());
        let _ = (operational_signal_stratum(kind), operational_signal_target_layer(kind));

        let class = CliFailureClass::members()[class_idx];
        let _ = is_provider_parse_rejection(class);

        let default_budget = TelemetryBudget::default();
        prop_assert!(default_budget.max_latency_ms.as_u32() >= 1);
        let budget = TelemetryBudget {
            max_latency_ms: NonZeroU32::new(lat_raw)
                .and_then(|n| LatencyBudgetMs::try_new(n).ok())
                .unwrap_or(default_budget.max_latency_ms),
            max_total_tokens: NonZeroU32::new(tok_raw)
                .and_then(|n| TokenBudgetLimit::try_new(n).ok())
                .unwrap_or(default_budget.max_total_tokens),
            max_cost_micros: NonZeroU32::new(cost_raw)
                .and_then(|n| CostBudgetMicros::try_new(n).ok())
                .unwrap_or(default_budget.max_cost_micros),
        };
        prop_assert_eq!(budget.max_latency_ms.as_u64(), u64::from(budget.max_latency_ms.as_u32()));
        prop_assert_eq!(budget.max_total_tokens.as_u64(), u64::from(budget.max_total_tokens.as_u32()));
        prop_assert_eq!(budget.max_cost_micros.as_u64(), u64::from(budget.max_cost_micros.as_u32()));
        prop_assert!(LatencyBudgetMs::from_str(&lat_raw.to_string()).is_ok());
        prop_assert!(LatencyBudgetMs::from_str("0").is_err());
        prop_assert!(TokenBudgetLimit::from_str(&tok_raw.to_string()).is_ok());
        prop_assert!(TokenBudgetLimit::from_str("0").is_err());
        prop_assert!(CostBudgetMicros::from_str(&cost_raw.to_string()).is_ok());
        prop_assert!(CostBudgetMicros::from_str("0").is_err());
        prop_assert_eq!(DeferredSignalLimit::default().as_u16(), DEFAULT_MAX_DEFERRED_SIGNALS);
        prop_assert_eq!(
            DeferredSignalLimit::default().as_usize(),
            usize::from(DEFAULT_MAX_DEFERRED_SIGNALS)
        );
        prop_assert!(DeferredSignalLimit::from_str("1").is_ok());
        prop_assert!(DeferredSignalLimit::from_str("0").is_err());
        prop_assert!(NonZeroU16::new(4_097).is_some_and(|n| DeferredSignalLimit::try_new(n).is_err()));
        for &fk in SignalLogOpenFailureKind::members() {
            prop_assert_eq!(SignalLogOpenFailureKind::from_str(fk.as_str()), Ok(fk));
        }
        for &sm in SignalSinkMode::members() {
            prop_assert_eq!(SignalSinkMode::from_str(sm.as_str()), Ok(sm));
        }
        prop_assert!(TrackedBreachCapacity::from_str("1").is_ok());
        prop_assert!(TrackedBreachCapacity::from_str("0").is_err());
        prop_assert!(NonZeroU32::new(65_537).is_some_and(|n| TrackedBreachCapacity::try_new(n).is_err()));
        for &decision in ActiveBreachDecision::members() {
            prop_assert_eq!(ActiveBreachDecision::from_str(decision.as_str()), Ok(decision));
        }
        for &decision in CompletionBreachDecision::members() {
            prop_assert_eq!(CompletionBreachDecision::from_str(decision.as_str()), Ok(decision));
        }

        let s1 = sanitize_signal_summary("ok\nline", "fb");
        prop_assert_eq!(s1.as_str(), "ok line");
        let s2 = sanitize_signal_summary("   ", "fb");
        prop_assert_eq!(s2.as_str(), "fb");
        let s3 = sanitize_signal_summary("   ", "  \t ");
        prop_assert_eq!(s3.as_str(), "empty summary");
        let s4 = sanitize_signal_summary(&"x".repeat(600), "fb");
        prop_assert_eq!(s4.as_str().len(), 512);
        let escaped = sanitize_signal_summary("╭─ café 😀 ─╯", "fb");
        prop_assert_eq!(
            escaped.as_str(),
            "\\u{256d}\\u{2500} caf\\u{e9} \\u{1f600} \\u{2500}\\u{256f}"
        );

        let Some(oid) = resolve_commit_oid(Some(&hex)) else {
            return Err(TestCaseError::fail("valid oid"));
        };
        if let Some(ev) = build_operational_signal_event(kind, "msg", oid.clone(), CausalParents::empty()) {
            prop_assert_eq!(ev.format_version(), BablFormatVersion::V1);
            prop_assert_eq!(ev.source(), SignalSource::RunPlanTelemetry);
            prop_assert_eq!(ev.status(), ClaimStatus::Observed);
        }

        let mut em = RunPlanTelemetryEmitter::in_memory(oid.clone(), budget);
        prop_assert_eq!(em.budget(), budget);
        prop_assert_eq!(em.last_persist_error(), None);
        let em_dbg = format!("{em:?}");
        prop_assert!(em_dbg.contains("Active"));
        let j1 = JobId::const_new::<1>();
        let j2 = JobId::const_new::<2>();
        let j3 = JobId::const_new::<3>();

        em.observe_job_telemetry(JobTelemetrySample {
            job_id: j1,
            elapsed_ms: 0,
            total_tokens: 0,
            cost_micros: 0,
        });
        em.observe_job_telemetry(JobTelemetrySample {
            job_id: j1,
            elapsed_ms: budget.max_latency_ms.as_u64() + 1,
            total_tokens: budget.max_total_tokens.as_u64() + 1,
            cost_micros: 0,
        });
        // Repeated active poll for j1 emits zero duplicate signals.
        em.observe_job_telemetry(JobTelemetrySample {
            job_id: j1,
            elapsed_ms: budget.max_latency_ms.as_u64() + 50,
            total_tokens: budget.max_total_tokens.as_u64() + 50,
            cost_micros: budget.max_cost_micros.as_u64() + 50,
        });
        em.observe_job_telemetry(JobTelemetrySample {
            job_id: j2,
            elapsed_ms: 0,
            total_tokens: 0,
            cost_micros: budget.max_cost_micros.as_u64() + 1,
        });

        let clock = ManualClock::new();
        em.observe_fact_with_clock(
            &clock,
            &Fact::JobSubmitted {
                job: j3,
                causes: vec![],
                deadline_epoch_ms: None,
                producer_descriptor_id: None,
                consumed_guidance_count: None,
            },
            None,
            None,
        );
        let _ = clock.advance(Duration::from_millis(budget.max_latency_ms.as_u64() + 2));
        em.observe_fact_with_clock(
            &clock,
            &Fact::JobSucceeded {
                job: j3,
                output_context_id: ContextId::const_new::<1>(),
                outcome: GuardTag::const_new::<1>(),
                proposed_expansion: None,
                causes: vec![],
            },
            None,
            Some(WorkerProgressTelemetry { job_id: j3, elapsed_ms: 1, idle_ms: 0, bytes_observed: 4 }),
        );
        // Completing j1 after its active latency breach emits zero duplicates and clears tracking.
        em.observe_fact_with_clock(
            &clock,
            &Fact::JobSucceeded {
                job: j1,
                output_context_id: ContextId::const_new::<1>(),
                outcome: GuardTag::const_new::<1>(),
                proposed_expansion: None,
                causes: vec![],
            },
            None,
            Some(WorkerProgressTelemetry {
                job_id: j1,
                elapsed_ms: budget.max_latency_ms.as_u64() + 100,
                idle_ms: 0,
                bytes_observed: 8,
            }),
        );
        em.observe_fact_at(
            MonotonicInstant::from_millis(0),
            &Fact::JobCancelled { job: j2, causes: vec![] },
            None,
            None,
        );
        if let (Ok(parse_diag), Ok(other_diag)) = (
            CliFailureDiagnostic::try_new(CliFailureClass::EmptyOutput, None, None),
            CliFailureDiagnostic::try_new(CliFailureClass::TimedOut, None, None),
        ) {
            em.observe_fact_at(
                MonotonicInstant::from_millis(0),
                &Fact::JobFailed { job: j2, reason: FailureKind::ValidationRejected, causes: vec![] },
                Some(&parse_diag),
                None,
            );
            em.observe_fact_at(
                MonotonicInstant::from_millis(0),
                &Fact::JobFailed { job: j2, reason: FailureKind::CapabilityError, causes: vec![] },
                Some(&other_diag),
                None,
            );
        }
        em.observe_fact_at(
            MonotonicInstant::from_millis(0),
            &Fact::JobFailed { job: j2, reason: FailureKind::ValidationRejected, causes: vec![] },
            None,
            None,
        );
        em.observe_fact_at(
            MonotonicInstant::from_millis(0),
            &Fact::JobFailed { job: j2, reason: FailureKind::CapabilityError, causes: vec![] },
            None,
            None,
        );
        em.observe_fact_at(
            MonotonicInstant::from_millis(0),
            &Fact::JobInDoubt { job: j2, causes: vec![] },
            None,
            None,
        );
        em.observe_fact_at(
            MonotonicInstant::from_millis(0),
            &Fact::RetryEvidenceRecorded {
                job: j2,
                evidence: RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<1>()),
                causes: vec![],
            },
            None,
            None,
        );
        if let Ok(ev_id) = EventId::try_new(1, 1) {
            em.observe_fact_at(
                MonotonicInstant::from_millis(0),
                &Fact::JobRetried {
                    superseded: j2,
                    replacement: JobId::const_new::<3>(),
                    evidence_event: ev_id,
                    causes: vec![],
                },
                None,
                None,
            );
        }
        em.observe_fact_at(
            MonotonicInstant::from_millis(0),
            &Fact::AdmissionsPaused { session: None, causes: vec![] },
            None,
            None,
        );
        prop_assert_eq!(em.signal_log().len(), 9);

        let mut lazy_ok = RunPlanTelemetryEmitter::lazy_with_opener(
            Box::new(|| Ok(Box::new(InMemorySignalLogStore::new()))),
            oid.clone(),
            budget,
        );
        let lazy_dbg = format!("{lazy_ok:?}");
        prop_assert!(lazy_dbg.contains("LazyPending"));
        prop_assert_eq!(lazy_ok.sink_mode(), SignalSinkMode::LazyPending);
        prop_assert_eq!(lazy_ok.deferred_signal_count(), 0);
        prop_assert_eq!(lazy_ok.unsaved_signal_count(), 0);
        prop_assert!(lazy_ok.signal_log().is_empty());
        lazy_ok.flush_deferred();
        prop_assert_eq!(lazy_ok.sink_mode(), SignalSinkMode::LazyPending);
        lazy_ok.observe_fact_at(
            MonotonicInstant::from_millis(0),
            &Fact::JobInDoubt { job: j1, causes: vec![] },
            None,
            None,
        );
        prop_assert_eq!(lazy_ok.sink_mode(), SignalSinkMode::Active);
        prop_assert_eq!(lazy_ok.signal_log().len(), 1);
        let mut ok_warn = Vec::new();
        lazy_ok.finish_and_warn(&mut ok_warn);
        prop_assert!(ok_warn.is_empty());

        let mut lazy_err = RunPlanTelemetryEmitter::lazy_with_opener(
            Box::new(|| Err(BablSignalLogError::LockHeld)),
            oid.clone(),
            budget,
        );
        lazy_err.observe_fact_at(
            MonotonicInstant::from_millis(0),
            &Fact::JobInDoubt { job: j1, causes: vec![] },
            None,
            None,
        );
        lazy_err.observe_fact_at(
            MonotonicInstant::from_millis(0),
            &Fact::JobInDoubt { job: j2, causes: vec![] },
            None,
            None,
        );
        prop_assert_eq!(lazy_err.last_persist_error(), Some(&BablSignalLogError::LockHeld));
        prop_assert_eq!(lazy_err.deferred_signal_count(), 2);
        prop_assert_eq!(lazy_err.unsaved_signal_count(), 2);
        prop_assert_eq!(lazy_err.signal_log().len(), 2);
        let mut lock_warn = Vec::new();
        lazy_err.finish_and_warn(&mut lock_warn);
        prop_assert!(!lock_warn.is_empty());

        // Recovery after transient lock + bounded deferred overflow.
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_ref = Arc::clone(&calls);
        let mut bounded = RunPlanTelemetryEmitter::lazy_with_opener_and_limit(
            Box::new(move || {
                if calls_ref.fetch_add(1, Ordering::Relaxed) < 2 {
                    Err(BablSignalLogError::LockHeld)
                } else {
                    Ok(Box::new(InMemorySignalLogStore::new()))
                }
            }),
            oid.clone(),
            budget,
            DeferredSignalLimit::const_new::<1>(),
        );
        bounded.observe_fact_at(
            MonotonicInstant::from_millis(0),
            &Fact::JobInDoubt { job: j1, causes: vec![] },
            None,
            None,
        );
        bounded.observe_fact_at(
            MonotonicInstant::from_millis(0),
            &Fact::JobInDoubt { job: j2, causes: vec![] },
            None,
            None,
        );
        let mut bwarn = Vec::new();
        bounded.finish_and_warn(&mut bwarn);
        prop_assert_eq!(bounded.sink_mode(), SignalSinkMode::Active);
        prop_assert_eq!(bounded.unsaved_signal_count(), 1);
        prop_assert!(!bwarn.is_empty());

        // Clean recovery with zero dropped signals clears last_persist_error and emits no warning.
        let clean_calls = Arc::new(AtomicUsize::new(0));
        let clean_calls_ref = Arc::clone(&clean_calls);
        let mut clean_rec = RunPlanTelemetryEmitter::lazy_with_opener(
            Box::new(move || {
                if clean_calls_ref.fetch_add(1, Ordering::Relaxed) == 0 {
                    Err(BablSignalLogError::LockHeld)
                } else {
                    Ok(Box::new(InMemorySignalLogStore::new()))
                }
            }),
            oid.clone(),
            budget,
        );
        clean_rec.observe_fact_at(
            MonotonicInstant::from_millis(0),
            &Fact::JobInDoubt { job: j1, causes: vec![] },
            None,
            None,
        );
        let mut clean_warn = Vec::new();
        clean_rec.finish_and_warn(&mut clean_warn);
        prop_assert_eq!(clean_rec.sink_mode(), SignalSinkMode::Active);
        prop_assert_eq!(clean_rec.unsaved_signal_count(), 0);
        prop_assert_eq!(clean_rec.last_persist_error(), None);
        prop_assert!(clean_warn.is_empty());

        // Permanent open failure stops retrying immediately.
        let perm_calls = Arc::new(AtomicUsize::new(0));
        let perm_calls_ref = Arc::clone(&perm_calls);
        let mut perm_em = RunPlanTelemetryEmitter::lazy_with_opener(
            Box::new(move || {
                perm_calls_ref.fetch_add(1, Ordering::Relaxed);
                Err(BablSignalLogError::InvalidLine { line: 1, detail: "bad".to_owned() })
            }),
            oid.clone(),
            budget,
        );
        perm_em.observe_fact_at(
            MonotonicInstant::from_millis(0),
            &Fact::JobInDoubt { job: j1, causes: vec![] },
            None,
            None,
        );
        let perm_dbg = format!("{perm_em:?}");
        prop_assert!(perm_dbg.contains("PermanentlyFailed"));
        perm_em.observe_fact_at(
            MonotonicInstant::from_millis(0),
            &Fact::JobInDoubt { job: j2, causes: vec![] },
            None,
            None,
        );
        let mut perm_warn = Vec::new();
        perm_em.finish_and_warn(&mut perm_warn);
        prop_assert_eq!(perm_calls.load(Ordering::Relaxed), 1);
        prop_assert_eq!(perm_em.sink_mode(), SignalSinkMode::PermanentlyFailed);
        prop_assert_eq!(perm_em.unsaved_signal_count(), 2);
        prop_assert_eq!(perm_em.signal_log().len(), 2);
        prop_assert!(!perm_warn.is_empty());

        let cap = InMemorySignalLogStore::with_capacity(
            EventCapacity::const_new::<1>(),
            EventCapacity::const_new::<1>(),
        );
        let mut cap_em = RunPlanTelemetryEmitter::from_store(Box::new(cap), oid.clone(), budget);
        cap_em.observe_fact_at(
            MonotonicInstant::from_millis(0),
            &Fact::JobInDoubt { job: j1, causes: vec![] },
            None,
            None,
        );
        cap_em.observe_fact_at(
            MonotonicInstant::from_millis(0),
            &Fact::JobInDoubt { job: j2, causes: vec![] },
            None,
            None,
        );
        let cap_err = matches!(
            cap_em.last_persist_error(),
            Some(BablSignalLogError::CausalAdmission { .. })
        );
        prop_assert!(cap_err);

        if let (Some(c1), Some(c2)) = (
            SoftLimitCrossing::check(BoundedResourceKind::StoredRefusalsOfJob, 17),
            SoftLimitCrossing::check(BoundedResourceKind::TransitionOutputs, 33),
        ) {
            let mut buf = Vec::new();
            write_soft_limit_warnings(&[c1], &mut buf);
            prop_assert!(!buf.is_empty());
            prop_assert!(
                persist_soft_limit_crossings_with_store(
                    Box::new(InMemorySignalLogStore::new()),
                    oid.clone(),
                    &[c1],
                )
                .is_ok()
            );
            let cap1 = InMemorySignalLogStore::with_capacity(
                EventCapacity::const_new::<1>(),
                EventCapacity::const_new::<1>(),
            );
            prop_assert!(
                persist_soft_limit_crossings_with_store(Box::new(cap1), oid, &[c1, c2]).is_err()
            );
        }
    }
}

mod persist_soft_limit_crossings_with_store {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(16))]

        #[test]
        fn succeeds_within_capacity_and_fails_closed_when_exceeded(hex in "[0-9a-f]{40}") {
            if let (Some(oid), Some(c1), Some(c2)) = (
                resolve_commit_oid(Some(&hex)),
                SoftLimitCrossing::check(BoundedResourceKind::StoredRefusalsOfJob, 17),
                SoftLimitCrossing::check(BoundedResourceKind::TransitionOutputs, 33),
            ) {
                prop_assert_eq!(
                    symbiote_babl_runner::persist_soft_limit_crossings_with_store(
                        Box::new(InMemorySignalLogStore::new()),
                        oid.clone(),
                        &[c1, c2],
                    ),
                    Ok(())
                );
                let cap1 = InMemorySignalLogStore::with_capacity(
                    EventCapacity::const_new::<1>(),
                    EventCapacity::const_new::<1>(),
                );
                let overflow = matches!(
                    symbiote_babl_runner::persist_soft_limit_crossings_with_store(
                        Box::new(cap1),
                        oid,
                        &[c1, c2],
                    ),
                    Err(BablSignalLogError::CausalAdmission { .. })
                );
                prop_assert!(overflow);
            }
        }
    }
}

mod classify_open_failure {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(16))]

        #[test]
        fn partitions_all_signal_log_errors_into_retryable_or_permanent(
            variant in 0u8..7,
            line in 1usize..100,
        ) {
            let err = match variant {
                0 => BablSignalLogError::LockHeld,
                1 => BablSignalLogError::LineTooLong { line, max: 64 },
                2 => BablSignalLogError::InvalidLine { line, detail: "bad".to_owned() },
                3 => BablSignalLogError::CausalAdmission { line, detail: "refused".to_owned() },
                4 => BablSignalLogError::DepthMismatch { line, recorded: 2, computed: 1 },
                5 => BablSignalLogError::Poisoned,
                _ => BablSignalLogError::Io { op: "open", detail: "err".to_owned() },
            };
            let expected = if variant == 0 {
                SignalLogOpenFailureKind::Retryable
            } else {
                SignalLogOpenFailureKind::Permanent
            };
            prop_assert_eq!(classify_open_failure(&err), expected);
        }
    }
}

#[derive(Debug, Clone)]
enum LifecycleStep {
    Submit { job_idx: usize, advance_ms: u64 },
    Snapshot { job_idx: usize, elapsed_ms: u64, total_tokens: u64, cost_micros: u64 },
    Complete { job_idx: usize, end_kind: u8, advance_ms: u64, worker_elapsed_ms: Option<u64> },
    Retry { job_idx: usize },
}

fn lifecycle_step_strategy(max_jobs: usize) -> impl Strategy<Value = LifecycleStep> {
    prop_oneof![
        (0usize..max_jobs, 0u64..150)
            .prop_map(|(job_idx, advance_ms)| LifecycleStep::Submit { job_idx, advance_ms }),
        (0usize..max_jobs, 0u64..300, 0u64..300, 0u64..300).prop_map(
            |(job_idx, elapsed_ms, total_tokens, cost_micros)| LifecycleStep::Snapshot {
                job_idx,
                elapsed_ms,
                total_tokens,
                cost_micros,
            }
        ),
        (0usize..max_jobs, 0u8..3, 0u64..250, proptest::option::of(0u64..250)).prop_map(
            |(job_idx, end_kind, advance_ms, worker_elapsed_ms)| LifecycleStep::Complete {
                job_idx,
                end_kind,
                advance_ms,
                worker_elapsed_ms,
            }
        ),
        (0usize..max_jobs).prop_map(|job_idx| LifecycleStep::Retry { job_idx }),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(32))]

    #[test]
    fn breach_signals_never_exceed_jobs_across_snapshots_and_completions(
        cap_raw in 1u32..=8,
        lat_raw in 10u32..=120,
        tok_raw in 10u32..=120,
        cost_raw in 10u32..=120,
        steps in proptest::collection::vec(lifecycle_step_strategy(10), 1..=60),
    ) {
        let Some(oid) = resolve_commit_oid(Some("0123456789abcdef0123456789abcdef01234567")) else {
            return Err(TestCaseError::fail("valid oid"));
        };
        let Some(cap) = NonZeroU32::new(cap_raw).and_then(|n| TrackedBreachCapacity::try_new(n).ok()) else {
            return Err(TestCaseError::fail("valid cap"));
        };
        let budget = TelemetryBudget {
            max_latency_ms: NonZeroU32::new(lat_raw)
                .and_then(|n| LatencyBudgetMs::try_new(n).ok())
                .unwrap_or_else(LatencyBudgetMs::const_new::<50>),
            max_total_tokens: NonZeroU32::new(tok_raw)
                .and_then(|n| TokenBudgetLimit::try_new(n).ok())
                .unwrap_or_else(TokenBudgetLimit::const_new::<50>),
            max_cost_micros: NonZeroU32::new(cost_raw)
                .and_then(|n| CostBudgetMicros::try_new(n).ok())
                .unwrap_or_else(CostBudgetMicros::const_new::<50>),
        };

        let mut em = RunPlanTelemetryEmitter::in_memory(oid, budget)
            .with_tracked_breach_capacity(cap);
        let mut now_ms: u64 = 0;
        let mut terminated = [false; 10];
        let mut touched = [false; 10];
        let mut hung_breached_latency = [false; 10];
        let mut next_replacement: u64 = 100;

        for step in steps {
            match step {
                LifecycleStep::Submit { job_idx, advance_ms } => {
                    if terminated[job_idx] {
                        continue;
                    }
                    touched[job_idx] = true;
                    now_ms = now_ms.saturating_add(advance_ms);
                    let job = job_id_from_u64((job_idx as u64) + 1);
                    em.observe_fact_at(
                        MonotonicInstant::from_millis(now_ms),
                        &Fact::JobSubmitted {
                            job,
                            causes: vec![],
                            deadline_epoch_ms: None,
                            producer_descriptor_id: None,
                            consumed_guidance_count: None,
                        },
                        None,
                        None,
                    );
                }
                LifecycleStep::Snapshot { job_idx, elapsed_ms, total_tokens, cost_micros } => {
                    if terminated[job_idx] {
                        continue;
                    }
                    touched[job_idx] = true;
                    let job = job_id_from_u64((job_idx as u64) + 1);
                    let before_len = em.signal_log().len();
                    let was_tracked_lat = em.tracked_latency_breach_count();
                    em.observe_job_telemetry(JobTelemetrySample {
                        job_id: job,
                        elapsed_ms,
                        total_tokens,
                        cost_micros,
                    });
                    if elapsed_ms > budget.max_latency_ms.as_u64()
                        && was_tracked_lat < cap.as_usize()
                        && em.signal_log().len() > before_len
                    {
                        hung_breached_latency[job_idx] = true;
                    }
                }
                LifecycleStep::Complete { job_idx, end_kind, advance_ms, worker_elapsed_ms } => {
                    if terminated[job_idx] {
                        continue;
                    }
                    touched[job_idx] = true;
                    terminated[job_idx] = true;
                    now_ms = now_ms.saturating_add(advance_ms);
                    let job = job_id_from_u64((job_idx as u64) + 1);
                    let telemetry = worker_elapsed_ms.map(|elapsed_ms| WorkerProgressTelemetry {
                        job_id: job,
                        elapsed_ms,
                        idle_ms: 0,
                        bytes_observed: 1,
                    });
                    let fact = match end_kind {
                        0 => Fact::JobSucceeded {
                            job,
                            output_context_id: ContextId::const_new::<1>(),
                            outcome: GuardTag::const_new::<1>(),
                            proposed_expansion: None,
                            causes: vec![],
                        },
                        1 => Fact::JobFailed {
                            job,
                            reason: FailureKind::CapabilityError,
                            causes: vec![],
                        },
                        _ => Fact::JobCancelled { job, causes: vec![] },
                    };
                    em.observe_fact_at(
                        MonotonicInstant::from_millis(now_ms),
                        &fact,
                        None,
                        telemetry,
                    );
                }
                LifecycleStep::Retry { job_idx } => {
                    if terminated[job_idx] {
                        continue;
                    }
                    touched[job_idx] = true;
                    terminated[job_idx] = true;
                    let job = job_id_from_u64((job_idx as u64) + 1);
                    let replacement = job_id_from_u64(next_replacement);
                    next_replacement = next_replacement.saturating_add(1);
                    if let Ok(ev_id) = EventId::try_new(1, 1) {
                        em.observe_fact_at(
                            MonotonicInstant::from_millis(now_ms),
                            &Fact::JobRetried {
                                superseded: job,
                                replacement,
                                evidence_event: ev_id,
                                causes: vec![],
                            },
                            None,
                            None,
                        );
                    }
                }
            }
            prop_assert!(em.tracked_latency_breach_count() <= cap.as_usize());
            prop_assert!(em.tracked_token_cost_breach_count() <= cap.as_usize());
        }

        let distinct_jobs = touched.iter().filter(|&&seen| seen).count();
        let summaries = observation_summaries(&em);
        let latency_signals: Vec<&String> = summaries
            .iter()
            .filter(|s| s.starts_with("run-plan latency excursion on job "))
            .collect();
        let token_cost_signals: Vec<&String> = summaries
            .iter()
            .filter(|s| s.starts_with("run-plan token/cost excursion on job "))
            .collect();

        prop_assert!(latency_signals.len() <= distinct_jobs);
        prop_assert!(token_cost_signals.len() <= distinct_jobs);

        for job_idx in 0..10 {
            let marker = format!("on job {}:", job_idx + 1);
            let lat_for_job = latency_signals.iter().filter(|s| s.contains(&marker)).count();
            let tc_for_job = token_cost_signals.iter().filter(|s| s.contains(&marker)).count();
            prop_assert!(lat_for_job <= 1);
            prop_assert!(tc_for_job <= 1);
            if !terminated[job_idx] && hung_breached_latency[job_idx] {
                prop_assert_eq!(lat_for_job, 1);
            }
        }

        // Finishing all remaining active jobs clears both tracking sets completely.
        for (job_idx, is_done) in terminated.iter().enumerate() {
            if !*is_done {
                let job = job_id_from_u64((job_idx as u64) + 1);
                em.observe_fact_at(
                    MonotonicInstant::from_millis(now_ms),
                    &Fact::JobCancelled { job, causes: vec![] },
                    None,
                    None,
                );
            }
        }
        prop_assert_eq!(em.tracked_latency_breach_count(), 0);
        prop_assert_eq!(em.tracked_token_cost_breach_count(), 0);
    }
}

mod tracked_breach_capacity {
    use super::*;

    mod as_u32 {
        use super::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(32))]

            #[test]
            fn returns_underlying_u32_in_bounds(raw in 1u32..=65_536) {
                if let Some(cap) = NonZeroU32::new(raw).and_then(|n| TrackedBreachCapacity::try_new(n).ok()) {
                    prop_assert_eq!(cap.as_u32(), raw);
                }
            }
        }
    }

    mod as_usize {
        use super::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(32))]

            #[test]
            fn returns_underlying_usize_in_bounds(raw in 1u32..=65_536) {
                if let Some(cap) = NonZeroU32::new(raw).and_then(|n| TrackedBreachCapacity::try_new(n).ok()) {
                    prop_assert_eq!(cap.as_usize(), raw as usize);
                }
            }
        }
    }
}

mod active_breach_decision {
    use super::*;

    mod should_emit {
        use super::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(16))]

            #[test]
            fn true_iff_emit_and_track(idx in 0usize..4) {
                let decision = ActiveBreachDecision::members()[idx];
                prop_assert_eq!(
                    decision.should_emit(),
                    decision == ActiveBreachDecision::EmitAndTrack
                );
            }
        }
    }
}

mod completion_breach_decision {
    use super::*;

    mod should_emit {
        use super::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(16))]

            #[test]
            fn true_iff_emit_on_completion(idx in 0usize..3) {
                let decision = CompletionBreachDecision::members()[idx];
                prop_assert_eq!(
                    decision.should_emit(),
                    decision == CompletionBreachDecision::EmitOnCompletion
                );
            }
        }
    }
}

mod decide_active_breach {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(64))]

        #[test]
        fn matches_exact_partition_and_capacity_boundary(
            exceeds in any::<bool>(),
            already in any::<bool>(),
            cap_raw in 1u32..=16,
            offset in 0usize..20,
        ) {
            if let Some(cap) = NonZeroU32::new(cap_raw).and_then(|n| TrackedBreachCapacity::try_new(n).ok()) {
                let tracked_len = offset.min(cap.as_usize() + 2);
                let out = symbiote_babl_runner::decide_active_breach(exceeds, already, tracked_len, cap);
                let expected = if !exceeds {
                    ActiveBreachDecision::WithinBudget
                } else if already {
                    ActiveBreachDecision::AlreadyReported
                } else if tracked_len < cap.as_usize() {
                    ActiveBreachDecision::EmitAndTrack
                } else {
                    ActiveBreachDecision::SuppressedAtCapacity
                };
                prop_assert_eq!(out, expected);
                // Check exact boundary `tracked_len == cap` vs `cap - 1`.
                prop_assert_eq!(
                    symbiote_babl_runner::decide_active_breach(true, false, cap.as_usize() - 1, cap),
                    ActiveBreachDecision::EmitAndTrack
                );
                prop_assert_eq!(
                    symbiote_babl_runner::decide_active_breach(true, false, cap.as_usize(), cap),
                    ActiveBreachDecision::SuppressedAtCapacity
                );
            }
        }
    }
}

mod write_unsaved_signals_warning {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(16))]

        #[test]
        fn formats_zero_singular_and_plural_unsaved_warnings(extra in 2u64..100) {
            let mut zero_buf = Vec::new();
            write_unsaved_signals_warning(0, &BablSignalLogError::LockHeld, &mut zero_buf);
            prop_assert!(zero_buf.is_empty());

            let mut one_buf = Vec::new();
            write_unsaved_signals_warning(1, &BablSignalLogError::LockHeld, &mut one_buf);
            let one_text = String::from_utf8_lossy(&one_buf);
            prop_assert!(one_text.contains("1 signal not saved to signal log:"));

            let mut many_buf = Vec::new();
            write_unsaved_signals_warning(extra, &BablSignalLogError::LockHeld, &mut many_buf);
            let many_text = String::from_utf8_lossy(&many_buf);
            let expected_phrase = format!("{extra} signals not saved to signal log:");
            prop_assert!(many_text.contains(&expected_phrase));
        }
    }
}

mod decide_completion_breach {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(16))]

        #[test]
        fn matches_exact_completion_partition(exceeds in any::<bool>(), already in any::<bool>()) {
            let out = symbiote_babl_runner::decide_completion_breach(exceeds, already);
            let expected = if already {
                CompletionBreachDecision::AlreadyReportedClear
            } else if exceeds {
                CompletionBreachDecision::EmitOnCompletion
            } else {
                CompletionBreachDecision::WithinBudget
            };
            prop_assert_eq!(out, expected);
        }
    }
}

mod run_plan_telemetry_emitter {
    use super::*;

    mod from_store {
        use super::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(8))]

            #[test]
            fn sets_default_capacity_and_empty_tracking(hex in "[0-9a-f]{40}") {
                if let Some(oid) = resolve_commit_oid(Some(&hex)) {
                    let budget = TelemetryBudget::default();
                    let em = RunPlanTelemetryEmitter::from_store(
                        Box::new(InMemorySignalLogStore::new()),
                        oid,
                        budget,
                    );
                    prop_assert_eq!(em.budget(), budget);
                    prop_assert_eq!(
                        em.tracked_breach_capacity(),
                        TrackedBreachCapacity::const_new::<DEFAULT_MAX_TRACKED_BREACH_JOBS>()
                    );
                    prop_assert_eq!(em.tracked_latency_breach_count(), 0);
                    prop_assert_eq!(em.tracked_token_cost_breach_count(), 0);
                    prop_assert_eq!(em.last_persist_error(), None);
                    prop_assert!(em.signal_log().is_empty());
                }
            }
        }
    }

    mod lazy_with_opener {
        use super::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(8))]

            #[test]
            fn sets_default_capacity_and_empty_tracking(hex in "[0-9a-f]{40}") {
                if let Some(oid) = resolve_commit_oid(Some(&hex)) {
                    let budget = TelemetryBudget::default();
                    let em = RunPlanTelemetryEmitter::lazy_with_opener(
                        Box::new(|| Ok(Box::new(InMemorySignalLogStore::new()))),
                        oid,
                        budget,
                    );
                    prop_assert_eq!(em.budget(), budget);
                    prop_assert_eq!(
                        em.tracked_breach_capacity(),
                        TrackedBreachCapacity::const_new::<DEFAULT_MAX_TRACKED_BREACH_JOBS>()
                    );
                    prop_assert_eq!(em.tracked_latency_breach_count(), 0);
                    prop_assert_eq!(em.tracked_token_cost_breach_count(), 0);
                    prop_assert_eq!(em.last_persist_error(), None);
                    prop_assert!(em.signal_log().is_empty());
                }
            }
        }
    }

    mod with_tracked_breach_capacity {
        use super::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(16))]

            #[test]
            fn sets_and_enforces_configured_capacity(cap_raw in 1u32..=6) {
                if let (Some(oid), Some(cap)) = (
                    resolve_commit_oid(Some("0123456789abcdef0123456789abcdef01234567")),
                    NonZeroU32::new(cap_raw).and_then(|n| TrackedBreachCapacity::try_new(n).ok()),
                ) {
                    let budget = TelemetryBudget {
                        max_latency_ms: LatencyBudgetMs::const_new::<10>(),
                        max_total_tokens: TokenBudgetLimit::const_new::<10>(),
                        max_cost_micros: CostBudgetMicros::const_new::<10>(),
                    };
                    let mut em = RunPlanTelemetryEmitter::in_memory(oid, budget)
                        .with_tracked_breach_capacity(cap);
                    prop_assert_eq!(em.tracked_breach_capacity(), cap);
                    for id in 1..=(u64::from(cap_raw) + 2) {
                        em.observe_job_telemetry(JobTelemetrySample {
                            job_id: job_id_from_u64(id),
                            elapsed_ms: 50,
                            total_tokens: 0,
                            cost_micros: 0,
                        });
                    }
                    prop_assert_eq!(em.tracked_latency_breach_count(), cap.as_usize());
                    prop_assert_eq!(em.signal_log().len(), cap.as_usize());
                }
            }
        }
    }

    mod tracked_breach_capacity {
        use super::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(16))]

            #[test]
            fn returns_configured_capacity(cap_raw in 1u32..=65_536) {
                if let (Some(oid), Some(cap)) = (
                    resolve_commit_oid(Some("0123456789abcdef0123456789abcdef01234567")),
                    NonZeroU32::new(cap_raw).and_then(|n| TrackedBreachCapacity::try_new(n).ok()),
                ) {
                    let em = RunPlanTelemetryEmitter::in_memory(oid, TelemetryBudget::default())
                        .with_tracked_breach_capacity(cap);
                    prop_assert_eq!(em.tracked_breach_capacity(), cap);
                }
            }
        }
    }

    mod tracked_latency_breach_count {
        use super::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(16))]

            #[test]
            fn equals_active_breached_latency_jobs(count in 1usize..=5) {
                if let Some(oid) = resolve_commit_oid(Some("0123456789abcdef0123456789abcdef01234567")) {
                    let budget = TelemetryBudget {
                        max_latency_ms: LatencyBudgetMs::const_new::<10>(),
                        max_total_tokens: TokenBudgetLimit::const_new::<10>(),
                        max_cost_micros: CostBudgetMicros::const_new::<10>(),
                    };
                    let mut em = RunPlanTelemetryEmitter::in_memory(oid, budget);
                    prop_assert_eq!(em.tracked_latency_breach_count(), 0);
                    for id in 1..=(count as u64) {
                        em.observe_job_telemetry(JobTelemetrySample {
                            job_id: job_id_from_u64(id),
                            elapsed_ms: 20,
                            total_tokens: 0,
                            cost_micros: 0,
                        });
                    }
                    prop_assert_eq!(em.tracked_latency_breach_count(), count);
                    em.observe_fact_at(
                        MonotonicInstant::from_millis(20),
                        &Fact::JobCancelled { job: JobId::const_new::<1>(), causes: vec![] },
                        None,
                        None,
                    );
                    prop_assert_eq!(em.tracked_latency_breach_count(), count - 1);
                }
            }
        }
    }

    mod tracked_token_cost_breach_count {
        use super::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(16))]

            #[test]
            fn equals_active_breached_token_cost_jobs(count in 1usize..=5) {
                if let Some(oid) = resolve_commit_oid(Some("0123456789abcdef0123456789abcdef01234567")) {
                    let budget = TelemetryBudget {
                        max_latency_ms: LatencyBudgetMs::const_new::<10>(),
                        max_total_tokens: TokenBudgetLimit::const_new::<10>(),
                        max_cost_micros: CostBudgetMicros::const_new::<10>(),
                    };
                    let mut em = RunPlanTelemetryEmitter::in_memory(oid, budget);
                    prop_assert_eq!(em.tracked_token_cost_breach_count(), 0);
                    for id in 1..=(count as u64) {
                        em.observe_job_telemetry(JobTelemetrySample {
                            job_id: job_id_from_u64(id),
                            elapsed_ms: 0,
                            total_tokens: 20,
                            cost_micros: 0,
                        });
                    }
                    prop_assert_eq!(em.tracked_token_cost_breach_count(), count);
                    em.observe_fact_at(
                        MonotonicInstant::from_millis(20),
                        &Fact::JobCancelled { job: JobId::const_new::<1>(), causes: vec![] },
                        None,
                        None,
                    );
                    prop_assert_eq!(em.tracked_token_cost_breach_count(), count - 1);
                }
            }
        }
    }

    mod observe_job_telemetry {
        use super::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(16))]

            #[test]
            fn deduplicates_per_job_and_kind_and_respects_strict_thresholds(
                lat_raw in 10u32..=200,
                tok_raw in 10u32..=200,
                cost_raw in 10u32..=200,
                repeats in 2usize..=6,
            ) {
                let Some(oid) = resolve_commit_oid(Some("0123456789abcdef0123456789abcdef01234567")) else {
                    return Err(TestCaseError::fail("valid oid"));
                };
                let budget = TelemetryBudget {
                    max_latency_ms: NonZeroU32::new(lat_raw)
                        .and_then(|n| LatencyBudgetMs::try_new(n).ok())
                        .unwrap_or_else(LatencyBudgetMs::const_new::<50>),
                    max_total_tokens: NonZeroU32::new(tok_raw)
                        .and_then(|n| TokenBudgetLimit::try_new(n).ok())
                        .unwrap_or_else(TokenBudgetLimit::const_new::<50>),
                    max_cost_micros: NonZeroU32::new(cost_raw)
                        .and_then(|n| CostBudgetMicros::try_new(n).ok())
                        .unwrap_or_else(CostBudgetMicros::const_new::<50>),
                };
                let mut em = RunPlanTelemetryEmitter::in_memory(oid, budget)
                    .with_tracked_breach_capacity(TrackedBreachCapacity::const_new::<2>());
                let j1 = JobId::const_new::<1>();
                let j2 = JobId::const_new::<2>();
                let j3 = JobId::const_new::<3>();

                // Below budget and at exact budget boundary -> zero signals.
                em.observe_job_telemetry(JobTelemetrySample {
                    job_id: j1,
                    elapsed_ms: 0,
                    total_tokens: 0,
                    cost_micros: 0,
                });
                em.observe_job_telemetry(JobTelemetrySample {
                    job_id: j1,
                    elapsed_ms: u64::from(lat_raw),
                    total_tokens: u64::from(tok_raw),
                    cost_micros: u64::from(cost_raw),
                });
                prop_assert_eq!(em.signal_log().len(), 0);

                // First breach (latency + tokens only, cost=0) emits both signals immediately.
                em.observe_job_telemetry(JobTelemetrySample {
                    job_id: j1,
                    elapsed_ms: u64::from(lat_raw) + 1,
                    total_tokens: u64::from(tok_raw) + 1,
                    cost_micros: 0,
                });
                prop_assert_eq!(em.signal_log().len(), 2);
                prop_assert_eq!(em.tracked_latency_breach_count(), 1);
                prop_assert_eq!(em.tracked_token_cost_breach_count(), 1);

                // Repeated breaches on j1 (including later cost overrun) emit zero duplicates.
                for step in 2..=(repeats as u64) {
                    em.observe_job_telemetry(JobTelemetrySample {
                        job_id: j1,
                        elapsed_ms: u64::from(lat_raw) + step,
                        total_tokens: u64::from(tok_raw) + step,
                        cost_micros: u64::from(cost_raw) + step,
                    });
                }
                prop_assert_eq!(em.signal_log().len(), 2);

                // Cost-only breach on j2 + latency breach fills capacity 2.
                em.observe_job_telemetry(JobTelemetrySample {
                    job_id: j2,
                    elapsed_ms: u64::from(lat_raw) + 1,
                    total_tokens: 0,
                    cost_micros: u64::from(cost_raw) + 1,
                });
                prop_assert_eq!(em.signal_log().len(), 4);

                // Third job suppressed fail-closed at capacity 2.
                em.observe_job_telemetry(JobTelemetrySample {
                    job_id: j3,
                    elapsed_ms: u64::from(lat_raw) + 10,
                    total_tokens: u64::from(tok_raw) + 10,
                    cost_micros: u64::from(cost_raw) + 10,
                });
                prop_assert_eq!(em.signal_log().len(), 4);
                prop_assert_eq!(em.tracked_latency_breach_count(), 2);
                prop_assert_eq!(em.tracked_token_cost_breach_count(), 2);

                // Re-polling j1 proves j1 was not evicted at capacity.
                em.observe_job_telemetry(JobTelemetrySample {
                    job_id: j1,
                    elapsed_ms: u64::from(lat_raw) + 100,
                    total_tokens: u64::from(tok_raw) + 100,
                    cost_micros: u64::from(cost_raw) + 100,
                });
                prop_assert_eq!(em.signal_log().len(), 4);

                let summaries = observation_summaries(&em);
                prop_assert!(summaries[0].contains("run-plan latency excursion on job 1:"));
                prop_assert!(summaries[1].contains("run-plan token/cost excursion on job 1:"));
                prop_assert!(summaries[2].contains("run-plan latency excursion on job 2:"));
                prop_assert!(summaries[3].contains("run-plan token/cost excursion on job 2:"));
            }
        }
    }

    mod observe_fact_at {
        use super::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(16))]

            #[test]
            fn clears_tracking_on_completion_or_retry_and_bounds_starts(lat_raw in 10u32..=200) {
                let Some(oid) = resolve_commit_oid(Some("0123456789abcdef0123456789abcdef01234567")) else {
                    return Err(TestCaseError::fail("valid oid"));
                };
                let budget = TelemetryBudget {
                    max_latency_ms: NonZeroU32::new(lat_raw)
                        .and_then(|n| LatencyBudgetMs::try_new(n).ok())
                        .unwrap_or_else(LatencyBudgetMs::const_new::<50>),
                    max_total_tokens: TokenBudgetLimit::const_new::<100>(),
                    max_cost_micros: CostBudgetMicros::const_new::<100>(),
                };
                let mut em = RunPlanTelemetryEmitter::in_memory(oid, budget)
                    .with_tracked_breach_capacity(TrackedBreachCapacity::const_new::<2>());
                let j1 = JobId::const_new::<1>();
                let j2 = JobId::const_new::<2>();
                let j3 = JobId::const_new::<3>();
                let j4 = JobId::const_new::<4>();
                let j5 = JobId::const_new::<5>();
                let j6 = JobId::const_new::<6>();
                let j7 = JobId::const_new::<7>();

                // Submit j1 twice (updates timestamp), j2 (fills cap 2), j3 (suppressed at cap).
                em.observe_fact_at(
                    MonotonicInstant::from_millis(0),
                    &Fact::JobSubmitted {
                        job: j1,
                        causes: vec![],
                        deadline_epoch_ms: None,
                        producer_descriptor_id: None,
                        consumed_guidance_count: None,
                    },
                    None,
                    None,
                );
                em.observe_fact_at(
                    MonotonicInstant::from_millis(500),
                    &Fact::JobSubmitted {
                        job: j1,
                        causes: vec![],
                        deadline_epoch_ms: None,
                        producer_descriptor_id: None,
                        consumed_guidance_count: None,
                    },
                    None,
                    None,
                );
                em.observe_fact_at(
                    MonotonicInstant::from_millis(0),
                    &Fact::JobSubmitted {
                        job: j2,
                        causes: vec![],
                        deadline_epoch_ms: None,
                        producer_descriptor_id: None,
                        consumed_guidance_count: None,
                    },
                    None,
                    None,
                );
                em.observe_fact_at(
                    MonotonicInstant::from_millis(0),
                    &Fact::JobSubmitted {
                        job: j3,
                        causes: vec![],
                        deadline_epoch_ms: None,
                        producer_descriptor_id: None,
                        consumed_guidance_count: None,
                    },
                    None,
                    None,
                );

                // Completing j3 sees clock_elapsed == 0 (start was capped out).
                em.observe_fact_at(
                    MonotonicInstant::from_millis(500 + u64::from(lat_raw) + 50),
                    &Fact::JobCancelled { job: j3, causes: vec![] },
                    None,
                    None,
                );
                prop_assert_eq!(em.signal_log().len(), 0);

                // Completing j1 at exact budget (500 + lat_raw) emits 0 signals.
                em.observe_fact_at(
                    MonotonicInstant::from_millis(500 + u64::from(lat_raw)),
                    &Fact::JobSucceeded {
                        job: j1,
                        output_context_id: ContextId::const_new::<1>(),
                        outcome: GuardTag::const_new::<1>(),
                        proposed_expansion: None,
                        causes: vec![],
                    },
                    None,
                    Some(WorkerProgressTelemetry {
                        job_id: j1,
                        elapsed_ms: 1,
                        idle_ms: 0,
                        bytes_observed: 1,
                    }),
                );
                prop_assert_eq!(em.signal_log().len(), 0);

                // Active latency + token/cost breach on j2 -> completion emits 0 duplicates and clears both sets.
                em.observe_job_telemetry(JobTelemetrySample {
                    job_id: j2,
                    elapsed_ms: u64::from(lat_raw) + 1,
                    total_tokens: 101,
                    cost_micros: 0,
                });
                prop_assert_eq!(em.signal_log().len(), 2);
                em.observe_fact_at(
                    MonotonicInstant::from_millis(500 + u64::from(lat_raw) + 10),
                    &Fact::JobSucceeded {
                        job: j2,
                        output_context_id: ContextId::const_new::<1>(),
                        outcome: GuardTag::const_new::<1>(),
                        proposed_expansion: None,
                        causes: vec![],
                    },
                    None,
                    None,
                );
                prop_assert_eq!(em.signal_log().len(), 2);
                prop_assert_eq!(em.tracked_latency_breach_count(), 0);
                prop_assert_eq!(em.tracked_token_cost_breach_count(), 0);

                // Completion-only slow job j4 emits once without remaining tracked.
                em.observe_fact_at(
                    MonotonicInstant::from_millis(100),
                    &Fact::JobSubmitted {
                        job: j4,
                        causes: vec![],
                        deadline_epoch_ms: None,
                        producer_descriptor_id: None,
                        consumed_guidance_count: None,
                    },
                    None,
                    None,
                );
                em.observe_fact_at(
                    MonotonicInstant::from_millis(100 + u64::from(lat_raw) + 1),
                    &Fact::JobSucceeded {
                        job: j4,
                        output_context_id: ContextId::const_new::<1>(),
                        outcome: GuardTag::const_new::<1>(),
                        proposed_expansion: None,
                        causes: vec![],
                    },
                    None,
                    None,
                );
                prop_assert_eq!(em.signal_log().len(), 3);
                prop_assert_eq!(em.tracked_latency_breach_count(), 0);

                // JobRetried clears superseded job from job_started_at, reported_latency, and reported_token_cost.
                em.observe_fact_at(
                    MonotonicInstant::from_millis(0),
                    &Fact::JobSubmitted {
                        job: j5,
                        causes: vec![],
                        deadline_epoch_ms: None,
                        producer_descriptor_id: None,
                        consumed_guidance_count: None,
                    },
                    None,
                    None,
                );
                em.observe_fact_at(
                    MonotonicInstant::from_millis(0),
                    &Fact::JobSubmitted {
                        job: j6,
                        causes: vec![],
                        deadline_epoch_ms: None,
                        producer_descriptor_id: None,
                        consumed_guidance_count: None,
                    },
                    None,
                    None,
                );
                em.observe_job_telemetry(JobTelemetrySample {
                    job_id: j5,
                    elapsed_ms: u64::from(lat_raw) + 1,
                    total_tokens: 101,
                    cost_micros: 0,
                });
                if let Ok(ev_id) = EventId::try_new(1, 1) {
                    em.observe_fact_at(
                        MonotonicInstant::from_millis(10),
                        &Fact::JobRetried {
                            superseded: j5,
                            replacement: j7,
                            evidence_event: ev_id,
                            causes: vec![],
                        },
                        None,
                        None,
                    );
                }
                prop_assert_eq!(em.tracked_latency_breach_count(), 0);
                prop_assert_eq!(em.tracked_token_cost_breach_count(), 0);

                // j7 now fits in job_started_at (proving j5 was removed from job_started_at).
                em.observe_fact_at(
                    MonotonicInstant::from_millis(10),
                    &Fact::JobSubmitted {
                        job: j7,
                        causes: vec![],
                        deadline_epoch_ms: None,
                        producer_descriptor_id: None,
                        consumed_guidance_count: None,
                    },
                    None,
                    None,
                );
                em.observe_fact_at(
                    MonotonicInstant::from_millis(10 + u64::from(lat_raw) + 5),
                    &Fact::JobCancelled { job: j7, causes: vec![] },
                    None,
                    None,
                );
                prop_assert!(
                    observation_summaries(&em)
                        .iter()
                        .any(|s| s.starts_with("run-plan latency excursion on job 7:"))
                );

                // Cover JobFailed, JobInDoubt, RetryEvidenceRecorded, and wildcard arms.
                let t = MonotonicInstant::from_millis(10);
                let before_fail = em.signal_log().len();
                if let (Ok(parse_diag), Ok(non_parse_diag)) = (
                    CliFailureDiagnostic::try_new(CliFailureClass::EmptyOutput, None, None),
                    CliFailureDiagnostic::try_new(CliFailureClass::TimedOut, None, None),
                ) {
                    em.observe_fact_at(
                        t,
                        &Fact::JobFailed { job: j6, reason: FailureKind::ValidationRejected, causes: vec![] },
                        Some(&parse_diag),
                        None,
                    );
                    prop_assert_eq!(em.signal_log().len(), before_fail + 1);
                    em.observe_fact_at(
                        t,
                        &Fact::JobFailed { job: j6, reason: FailureKind::CapabilityError, causes: vec![] },
                        Some(&non_parse_diag),
                        None,
                    );
                    prop_assert_eq!(em.signal_log().len(), before_fail + 1);
                }
                let before_none = em.signal_log().len();
                em.observe_fact_at(
                    t,
                    &Fact::JobFailed { job: j6, reason: FailureKind::ValidationRejected, causes: vec![] },
                    None,
                    None,
                );
                prop_assert_eq!(em.signal_log().len(), before_none + 1);
                em.observe_fact_at(
                    t,
                    &Fact::JobFailed { job: j6, reason: FailureKind::CapabilityError, causes: vec![] },
                    None,
                    None,
                );
                prop_assert_eq!(em.signal_log().len(), before_none + 1);
                em.observe_fact_at(t, &Fact::JobInDoubt { job: j6, causes: vec![] }, None, None);
                em.observe_fact_at(
                    t,
                    &Fact::RetryEvidenceRecorded {
                        job: j6,
                        evidence: RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<1>()),
                        causes: vec![],
                    },
                    None,
                    None,
                );
                em.observe_fact_at(
                    t,
                    &Fact::AdmissionsPaused { session: None, causes: vec![] },
                    None,
                    None,
                );
                let summaries = observation_summaries(&em);
                prop_assert!(summaries.iter().any(|s| s.contains("provider parse rejection on job 6 (empty_output)")));
                prop_assert!(summaries.iter().any(|s| s.contains("provider parse rejection on job 6 (validation_rejected)")));
                prop_assert!(summaries.iter().any(|s| s.contains("job entered in_doubt")));
                prop_assert!(summaries.iter().any(|s| s.contains("retry safety evidence recorded")));
            }
        }
    }
}

mod sanitize_signal_summary {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(48))]

        #[test]
        fn produces_valid_printable_ascii_for_every_unicode_input_and_fallback(
            raw in prop_oneof![any::<String>(), Just(String::from(" \t\n\u{85} "))],
            fallback in prop_oneof![any::<String>(), Just(String::from(" \x07 "))],
        ) {
            let summary = sanitize_signal_summary(&raw, &fallback);
            let text = summary.as_str();
            prop_assert!(!text.is_empty() && text.len() <= 512);
            prop_assert!(text.bytes().all(|b| (0x20..=0x7E).contains(&b)));
            prop_assert!(!text.starts_with(' ') && !text.ends_with(' '));
            prop_assert_eq!(symbiote_babl::SignalSummary::try_new(text.to_owned()), Ok(summary));
            let boundary = format!("{}éZ", "a".repeat(509));
            prop_assert_eq!(sanitize_signal_summary(&boundary, "fb").as_str().len(), 509);
        }
    }
}

mod build_operational_signal_event {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(32))]

        #[test]
        fn always_builds_observed_signal_for_arbitrary_unicode_summary(
            kind in prop::sample::select(OperationalSignalKind::members()),
            raw in prop_oneof![any::<String>(), Just(String::from(" \t\n\u{85} "))],
        ) {
            if let Some(oid) = resolve_commit_oid(None) {
                let ev = build_operational_signal_event(kind, &raw, oid, CausalParents::empty());
                prop_assert!(ev.is_some());
                if let Some(signal) = ev {
                    prop_assert_eq!(signal.source(), SignalSource::RunPlanTelemetry);
                    prop_assert_eq!(signal.status(), ClaimStatus::Observed);
                    prop_assert_eq!(signal.stratum(), operational_signal_stratum(kind));
                }
            }
        }
    }
}
