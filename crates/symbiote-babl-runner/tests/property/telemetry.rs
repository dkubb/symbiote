use core::num::{NonZeroU16, NonZeroU32};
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
    CostBudgetMicros, DEFAULT_MAX_DEFERRED_SIGNALS, DeferredSignalLimit, JobTelemetrySample,
    LatencyBudgetMs, OperationalSignalKind, RunPlanTelemetryEmitter, SignalLogOpenFailureKind,
    SignalSinkMode, TelemetryBudget, TokenBudgetLimit, build_operational_signal_event,
    classify_open_failure, is_provider_parse_rejection, operational_signal_stratum,
    operational_signal_subgraph, operational_signal_subgraph_spec, operational_signal_target_layer,
    persist_soft_limit_crossings_with_store, sanitize_signal_summary, write_soft_limit_warnings,
    write_unsaved_signals_warning,
};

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

        prop_assert!(sanitize_signal_summary("ok\nline", "fb").is_some());
        prop_assert!(sanitize_signal_summary("   ", "fb").is_some());
        prop_assert!(sanitize_signal_summary(&"x".repeat(600), "fb").is_some());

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
                job: j1,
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
                job: j1,
                output_context_id: ContextId::const_new::<1>(),
                outcome: GuardTag::const_new::<1>(),
                proposed_expansion: None,
                causes: vec![],
            },
            None,
            Some(WorkerProgressTelemetry { job_id: j1, elapsed_ms: 1, idle_ms: 0, bytes_observed: 4 }),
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
