use core::num::{NonZeroU16, NonZeroU32};
use core::str::FromStr as _;
use core::time::Duration;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use symbiote_adapter_cli::{CliFailureClass, CliFailureDiagnostic, WorkerProgressTelemetry};
use symbiote_babl::{
    CausalParents, ClaimStatus, FormatVersion as BablFormatVersion, PreventionLayer, SignalBody,
    SignalSource, WorkStratum,
};
use symbiote_event_log::{EventCapacity, EventId};
use symbiote_kernel::{Fact, FailureKind, JobId, RetrySafetyEvidence, RetryWitnessId};
use symbiote_runtime::{
    BablSignalLogError, BoundedResourceKind, InMemorySignalLogStore, ManualClock, MonotonicInstant,
    RUN_PLAN_TELEMETRY_PRODUCER_ID, SignalLogStore, SoftLimitCrossing, resolve_commit_oid,
};

use symbiote_babl_runner::{
    ActiveBreachDecision, CompletionBreachDecision, CostBudgetMicros, DEFAULT_MAX_COST_MICROS,
    DEFAULT_MAX_DEFERRED_SIGNALS, DEFAULT_MAX_LATENCY_MS, DEFAULT_MAX_TOTAL_TOKENS,
    DEFAULT_MAX_TRACKED_BREACH_JOBS, DeferredSignalLimit, JobTelemetrySample, LatencyBudgetMs,
    OperationalSignalKind, RunPlanTelemetryEmitter, SignalLogOpenFailureKind, SignalSinkMode,
    TelemetryBudget, TokenBudgetLimit, TrackedBreachCapacity, build_operational_signal_event,
    classify_open_failure, decide_active_breach, decide_completion_breach,
    is_provider_parse_rejection, operational_signal_stratum, operational_signal_subgraph,
    operational_signal_subgraph_spec, operational_signal_target_layer,
    persist_soft_limit_crossings_with_store, sanitize_signal_summary, write_soft_limit_warnings,
    write_unsaved_signals_warning,
};

fn test_oid() -> Option<symbiote_babl::GitOid> {
    resolve_commit_oid(Some("0123456789abcdef0123456789abcdef01234567"))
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

fn job_submitted_fact(job: JobId) -> Fact {
    Fact::JobSubmitted {
        job,
        causes: vec![],
        deadline_epoch_ms: None,
        producer_descriptor_id: None,
        consumed_guidance_count: None,
    }
}

fn job_succeeded_fact(job: JobId) -> Fact {
    Fact::JobSucceeded {
        job,
        output_context_id: symbiote_context::ContextId::const_new::<1>(),
        outcome: symbiote_petri::GuardTag::const_new::<1>(),
        proposed_expansion: None,
        causes: vec![],
    }
}

fn tight_budget() -> TelemetryBudget {
    TelemetryBudget {
        max_latency_ms: LatencyBudgetMs::const_new::<100>(),
        max_total_tokens: TokenBudgetLimit::const_new::<500>(),
        max_cost_micros: CostBudgetMicros::const_new::<250>(),
    }
}

#[test]
fn validates_budget_domains_subgraphs_and_sanitization() {
    let default_budget = TelemetryBudget::default();
    assert_eq!(default_budget.max_latency_ms.as_u32(), DEFAULT_MAX_LATENCY_MS);
    assert_eq!(default_budget.max_latency_ms.as_u64(), u64::from(DEFAULT_MAX_LATENCY_MS));
    assert_eq!(default_budget.max_total_tokens.as_u32(), DEFAULT_MAX_TOTAL_TOKENS);
    assert_eq!(default_budget.max_total_tokens.as_u64(), u64::from(DEFAULT_MAX_TOTAL_TOKENS));
    assert_eq!(default_budget.max_cost_micros.as_u32(), DEFAULT_MAX_COST_MICROS);
    assert_eq!(default_budget.max_cost_micros.as_u64(), u64::from(DEFAULT_MAX_COST_MICROS));
    assert_eq!(DeferredSignalLimit::default().as_u16(), DEFAULT_MAX_DEFERRED_SIGNALS);
    assert_eq!(
        DeferredSignalLimit::default().as_usize(),
        usize::from(DEFAULT_MAX_DEFERRED_SIGNALS)
    );
    assert!(NonZeroU16::new(4_097).is_some_and(|n| DeferredSignalLimit::try_new(n).is_err()));
    assert!(DeferredSignalLimit::from_str("256").is_ok());
    assert!(DeferredSignalLimit::from_str("0").is_err());
    for &kind in SignalLogOpenFailureKind::members() {
        assert_eq!(SignalLogOpenFailureKind::from_str(kind.as_str()), Ok(kind));
    }
    for &mode in SignalSinkMode::members() {
        assert_eq!(SignalSinkMode::from_str(mode.as_str()), Ok(mode));
    }
    assert!(NonZeroU32::new(86_400_001).is_some_and(|n| LatencyBudgetMs::try_new(n).is_err()));
    assert!(NonZeroU32::new(100_000_001).is_some_and(|n| TokenBudgetLimit::try_new(n).is_err()));
    assert!(NonZeroU32::new(1_000_000_001).is_some_and(|n| CostBudgetMicros::try_new(n).is_err()));
    assert!(LatencyBudgetMs::from_str("100").is_ok());
    assert!(LatencyBudgetMs::from_str("0").is_err());
    assert!(TokenBudgetLimit::from_str("500").is_ok());
    assert!(TokenBudgetLimit::from_str("0").is_err());
    assert!(CostBudgetMicros::from_str("250").is_ok());
    assert!(CostBudgetMicros::from_str("0").is_err());

    for &kind in OperationalSignalKind::members() {
        assert_eq!(OperationalSignalKind::from_str(kind.as_str()), Ok(kind));
        let (raw_c, raw_t) = operational_signal_subgraph_spec(kind);
        let (crates, tags) = operational_signal_subgraph(kind);
        assert_eq!(crates.len(), raw_c.len());
        assert_eq!(tags.len(), raw_t.len());
        let stratum = operational_signal_stratum(kind);
        let layer = operational_signal_target_layer(kind);
        if matches!(
            kind,
            OperationalSignalKind::LatencyExcursion | OperationalSignalKind::TokenCostExcursion
        ) {
            assert_eq!(stratum, WorkStratum::L1);
            assert_eq!(layer, PreventionLayer::Evaluation);
        } else {
            assert_eq!(stratum, WorkStratum::L2);
        }
        if let Some(oid) = resolve_commit_oid(None) {
            let ev = build_operational_signal_event(kind, "summary", oid, CausalParents::empty());
            assert!(ev.is_some());
            if let Some(signal) = ev {
                assert_eq!(signal.format_version(), BablFormatVersion::V1);
                assert_eq!(signal.source(), SignalSource::RunPlanTelemetry);
                assert_eq!(signal.status(), ClaimStatus::Observed);
            }
        }
    }

    assert!(is_provider_parse_rejection(CliFailureClass::EmptyOutput));
    assert!(is_provider_parse_rejection(CliFailureClass::MalformedOutput));
    assert!(is_provider_parse_rejection(CliFailureClass::MissingAssistantText));
    assert!(is_provider_parse_rejection(CliFailureClass::ValidationRejected));
    assert!(!is_provider_parse_rejection(CliFailureClass::TimedOut));

    assert_eq!(sanitize_signal_summary("line1\n\tline2", "fb").as_str(), "line1  line2");
    assert_eq!(sanitize_signal_summary("  \n\t ", "fallback").as_str(), "fallback");
    assert_eq!(sanitize_signal_summary("  \x07 ", "  \t ").as_str(), "empty summary");
    assert_eq!(
        sanitize_signal_summary("╭─ café │ 😀 ─╯", "fb").as_str(),
        "\\u{256d}\\u{2500} caf\\u{e9} \\u{2502} \\u{1f600} \\u{2500}\\u{256f}"
    );
    let long = "a".repeat(600);
    assert_eq!(sanitize_signal_summary(&long, "fb").as_str().len(), 512);
    let boundary = format!("{}éZ", "a".repeat(509));
    assert_eq!(sanitize_signal_summary(&boundary, "fb").as_str(), "a".repeat(509));
    if let Some(oid) = resolve_commit_oid(None) {
        let ev = build_operational_signal_event(
            OperationalSignalKind::ProviderParseRejection,
            "provider rejected café ╭─╯ 😀",
            oid,
            CausalParents::empty(),
        );
        assert!(ev.is_some());
        if let Some(signal) = ev {
            assert!(matches!(
                signal.body(),
                symbiote_babl::SignalBody::Observation(obs)
                    if obs.summary.as_str()
                        == "provider rejected caf\\u{e9} \\u{256d}\\u{2500}\\u{256f} \\u{1f600}"
            ));
        }
    }

    assert!(NonZeroU32::new(65_537).is_some_and(|n| TrackedBreachCapacity::try_new(n).is_err()));
    assert!(TrackedBreachCapacity::from_str("2048").is_ok());
    assert!(TrackedBreachCapacity::from_str("0").is_err());
    for &decision in ActiveBreachDecision::members() {
        assert_eq!(ActiveBreachDecision::from_str(decision.as_str()), Ok(decision));
    }
    for &decision in CompletionBreachDecision::members() {
        assert_eq!(CompletionBreachDecision::from_str(decision.as_str()), Ok(decision));
    }
}

#[test]
fn emitter_records_excursions_facts_lazy_open_and_store_errors() {
    let Some(oid) = resolve_commit_oid(Some("0123456789abcdef0123456789abcdef01234567")) else {
        assert!(resolve_commit_oid(None).is_some());
        return;
    };
    let mut em = RunPlanTelemetryEmitter::in_memory(oid.clone(), tight_budget());
    assert_eq!(em.budget(), tight_budget());
    assert_eq!(em.last_persist_error(), None);
    assert!(format!("{em:?}").contains("Active"));

    // Within budget emits nothing.
    em.observe_job_telemetry(JobTelemetrySample {
        job_id: JobId::const_new::<1>(),
        elapsed_ms: 50,
        total_tokens: 100,
        cost_micros: 100,
    });
    assert!(em.signal_log().is_empty());

    // Latency + token/cost excursions emit Observed signals.
    em.observe_job_telemetry(JobTelemetrySample {
        job_id: JobId::const_new::<1>(),
        elapsed_ms: 250,
        total_tokens: 600,
        cost_micros: 10,
    });
    em.observe_job_telemetry(JobTelemetrySample {
        job_id: JobId::const_new::<2>(),
        elapsed_ms: 10,
        total_tokens: 10,
        cost_micros: 500,
    });
    assert_eq!(em.signal_log().len(), 3);
}

#[test]
fn emitter_records_fact_observations_across_lifecycle_arms() {
    let Some(oid) = resolve_commit_oid(Some("0123456789abcdef0123456789abcdef01234567")) else {
        assert!(resolve_commit_oid(None).is_some());
        return;
    };
    let mut em = RunPlanTelemetryEmitter::in_memory(oid, tight_budget());

    // Clock-driven fact observations covering all Fact arms.
    let clock = ManualClock::new();
    let j1 = JobId::const_new::<10>();
    let j2 = JobId::const_new::<11>();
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
    let _ = clock.advance(Duration::from_millis(200));
    em.observe_fact_with_clock(
        &clock,
        &Fact::JobSucceeded {
            job: j1,
            output_context_id: symbiote_context::ContextId::const_new::<1>(),
            outcome: symbiote_petri::GuardTag::const_new::<1>(),
            proposed_expansion: None,
            causes: vec![],
        },
        None,
        Some(WorkerProgressTelemetry {
            job_id: j1,
            elapsed_ms: 50,
            idle_ms: 0,
            bytes_observed: 12,
        }),
    );
    em.observe_fact_at(
        MonotonicInstant::from_millis(300),
        &Fact::JobCancelled { job: j2, causes: vec![] },
        None,
        None,
    );
    let t = MonotonicInstant::from_millis(300);
    if let (Ok(parse_diag), Ok(non_parse_diag)) = (
        CliFailureDiagnostic::try_new(CliFailureClass::MalformedOutput, None, None),
        CliFailureDiagnostic::try_new(CliFailureClass::TimedOut, None, None),
    ) {
        let f_val =
            Fact::JobFailed { job: j2, reason: FailureKind::ValidationRejected, causes: vec![] };
        let f_cap =
            Fact::JobFailed { job: j2, reason: FailureKind::CapabilityError, causes: vec![] };
        em.observe_fact_at(t, &f_val, Some(&parse_diag), None);
        em.observe_fact_at(t, &f_cap, Some(&non_parse_diag), None);
        em.observe_fact_at(t, &f_val, None, None);
        em.observe_fact_at(t, &f_cap, None, None);
    }
    em.observe_fact_at(t, &Fact::JobInDoubt { job: j2, causes: vec![] }, None, None);
    em.observe_fact_at(
        t,
        &Fact::RetryEvidenceRecorded {
            job: j2,
            evidence: RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<1>()),
            causes: vec![],
        },
        None,
        None,
    );
    if let Ok(ev_id) = EventId::try_new(1, 1) {
        let retried = Fact::JobRetried {
            superseded: j2,
            replacement: JobId::const_new::<12>(),
            evidence_event: ev_id,
            causes: vec![],
        };
        em.observe_fact_at(t, &retried, None, None);
    }
    em.observe_fact_at(t, &Fact::AdmissionsPaused { session: None, causes: vec![] }, None, None);
    assert_eq!(em.signal_log().len(), 6);
}

#[test]
fn emitter_handles_lazy_opener_store_errors_and_soft_limits() {
    let Some(oid) = resolve_commit_oid(Some("0123456789abcdef0123456789abcdef01234567")) else {
        assert!(resolve_commit_oid(None).is_some());
        return;
    };
    let j1 = JobId::const_new::<10>();
    let j2 = JobId::const_new::<11>();

    // Lazy opener success path.
    let mut lazy_ok = RunPlanTelemetryEmitter::lazy_with_opener(
        Box::new(|| Ok(Box::new(InMemorySignalLogStore::new()))),
        oid.clone(),
        tight_budget(),
    );
    assert!(format!("{lazy_ok:?}").contains("LazyPending"));
    assert_eq!(lazy_ok.sink_mode(), SignalSinkMode::LazyPending);
    assert_eq!(lazy_ok.deferred_signal_count(), 0);
    assert_eq!(lazy_ok.unsaved_signal_count(), 0);
    assert!(lazy_ok.signal_log().is_empty());
    lazy_ok.observe_fact_at(
        MonotonicInstant::from_millis(0),
        &Fact::JobInDoubt { job: j1, causes: vec![] },
        None,
        None,
    );
    assert_eq!(lazy_ok.sink_mode(), SignalSinkMode::Active);
    assert_eq!(lazy_ok.deferred_signal_count(), 0);
    assert_eq!(lazy_ok.unsaved_signal_count(), 0);
    assert_eq!(lazy_ok.last_persist_error(), None);
    assert_eq!(lazy_ok.signal_log().len(), 1);
    let mut ok_warn = Vec::new();
    lazy_ok.finish_and_warn(&mut ok_warn);
    assert_eq!(ok_warn, Vec::<u8>::new());

    // Lazy opener failure path falls back to in-memory store, retains opener on LockHeld,
    // and warns once on finish_and_warn.
    let lock_attempts = Arc::new(AtomicUsize::new(0));
    let lock_attempts_ref = Arc::clone(&lock_attempts);
    let mut lazy_err = RunPlanTelemetryEmitter::lazy_with_opener(
        Box::new(move || {
            lock_attempts_ref.fetch_add(1, Ordering::Relaxed);
            Err(BablSignalLogError::LockHeld)
        }),
        oid.clone(),
        tight_budget(),
    );
    lazy_err.observe_fact_at(
        MonotonicInstant::from_millis(0),
        &Fact::JobInDoubt { job: j1, causes: vec![] },
        None,
        None,
    );
    assert_eq!(lazy_err.sink_mode(), SignalSinkMode::LazyPending);
    assert_eq!(lazy_err.deferred_signal_count(), 1);
    assert_eq!(lazy_err.unsaved_signal_count(), 1);
    assert_eq!(lazy_err.last_persist_error(), Some(&BablSignalLogError::LockHeld));
    assert_eq!(lazy_err.signal_log().len(), 1);
    lazy_err.observe_fact_at(
        MonotonicInstant::from_millis(0),
        &Fact::JobInDoubt { job: j2, causes: vec![] },
        None,
        None,
    );
    assert_eq!(lazy_err.deferred_signal_count(), 2);
    assert_eq!(lazy_err.unsaved_signal_count(), 2);
    assert_eq!(lazy_err.signal_log().len(), 2);
    let mut lock_warn = Vec::new();
    lazy_err.finish_and_warn(&mut lock_warn);
    assert_eq!(lock_attempts.load(Ordering::Relaxed), 3);
    let lock_warn_text = String::from_utf8_lossy(&lock_warn);
    assert_eq!(lock_warn_text.lines().count(), 1);
    assert!(lock_warn_text.contains("2 signals not saved to signal log:"));
    assert!(lock_warn_text.contains("lock is held by another writer"));
}

#[test]
fn emitter_handles_capacity_errors_and_soft_limit_helpers() {
    let Some(oid) = resolve_commit_oid(Some("0123456789abcdef0123456789abcdef01234567")) else {
        assert!(resolve_commit_oid(None).is_some());
        return;
    };
    let j1 = JobId::const_new::<10>();
    let j2 = JobId::const_new::<11>();

    // Capacity-1 injected store captures CausalAdmission in last_persist_error and unsaved_signal_count.
    let cap_store = InMemorySignalLogStore::with_capacity(
        EventCapacity::const_new::<1>(),
        EventCapacity::const_new::<1>(),
    );
    let mut cap_em =
        RunPlanTelemetryEmitter::from_store(Box::new(cap_store), oid.clone(), tight_budget());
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
    assert_eq!(cap_em.unsaved_signal_count(), 1);
    assert!(matches!(
        cap_em.last_persist_error(),
        Some(BablSignalLogError::CausalAdmission { .. })
    ));
    let mut cap_warn = Vec::new();
    cap_em.finish_and_warn(&mut cap_warn);
    let cap_warn_text = String::from_utf8_lossy(&cap_warn);
    assert!(cap_warn_text.contains("1 signal not saved to signal log:"));

    // Soft-limit warning formatting and store persistence helper.
    if let (Some(c1), Some(c2)) = (
        SoftLimitCrossing::check(BoundedResourceKind::StoredRefusalsOfJob, 17),
        SoftLimitCrossing::check(BoundedResourceKind::TransitionOutputs, 33),
    ) {
        let mut buf = Vec::new();
        write_soft_limit_warnings(&[c1], &mut buf);
        assert_ne!(buf, Vec::<u8>::new());

        assert!(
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
        assert!(matches!(
            persist_soft_limit_crossings_with_store(Box::new(cap1), oid, &[c1, c2]),
            Err(BablSignalLogError::CausalAdmission { .. })
        ));
    }
}

mod persist_soft_limit_crossings_with_store {
    use super::*;

    #[test]
    fn persists_all_crossings_and_propagates_store_admission_errors() {
        let Some(oid) = resolve_commit_oid(Some("0123456789abcdef0123456789abcdef01234567")) else {
            assert!(resolve_commit_oid(None).is_some());
            return;
        };
        if let (Some(c1), Some(c2)) = (
            SoftLimitCrossing::check(BoundedResourceKind::StoredRefusalsOfJob, 17),
            SoftLimitCrossing::check(BoundedResourceKind::TransitionOutputs, 33),
        ) {
            assert_eq!(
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
            assert!(matches!(
                symbiote_babl_runner::persist_soft_limit_crossings_with_store(
                    Box::new(cap1),
                    oid,
                    &[c1, c2],
                ),
                Err(BablSignalLogError::CausalAdmission { .. })
            ));
        }
    }
}

/// Bound to `spec/features/babl.feature` (`@BABL-29`).
#[test]
fn emitter_retries_lock_and_flushes_deferred_signals_fifo_without_warning() {
    let Some(oid) = resolve_commit_oid(Some("0123456789abcdef0123456789abcdef01234567")) else {
        assert!(resolve_commit_oid(None).is_some());
        return;
    };
    let j1 = JobId::const_new::<1>();
    let j2 = JobId::const_new::<2>();
    let j3 = JobId::const_new::<3>();

    // 1. Idle lazy emitter never invokes opener on finish_and_warn.
    let idle_calls = Arc::new(AtomicUsize::new(0));
    let idle_calls_ref = Arc::clone(&idle_calls);
    let mut idle = RunPlanTelemetryEmitter::lazy_with_opener(
        Box::new(move || {
            idle_calls_ref.fetch_add(1, Ordering::Relaxed);
            Ok(Box::new(InMemorySignalLogStore::new()))
        }),
        oid.clone(),
        tight_budget(),
    );
    let mut idle_warn = Vec::new();
    idle.finish_and_warn(&mut idle_warn);
    assert_eq!(idle_calls.load(Ordering::Relaxed), 0);
    assert_eq!(idle.sink_mode(), SignalSinkMode::LazyPending);
    assert_eq!(idle_warn, Vec::<u8>::new());

    // 2. Transient LockHeld followed by recovery into a pre-populated store flushes
    //    deferred signals in FIFO order chained onto existing producer head, with zero warnings.
    let retry_calls = Arc::new(AtomicUsize::new(0));
    let retry_calls_ref = Arc::clone(&retry_calls);
    let pre_oid = oid.clone();
    let mut recovering = RunPlanTelemetryEmitter::lazy_with_opener(
        Box::new(move || {
            let attempt = retry_calls_ref.fetch_add(1, Ordering::Relaxed);
            if attempt < 2 {
                Err(BablSignalLogError::LockHeld)
            } else {
                let mut pre = InMemorySignalLogStore::new();
                if let Some(ev) = build_operational_signal_event(
                    OperationalSignalKind::RetryOrInDoubt,
                    "prior-event",
                    pre_oid.clone(),
                    CausalParents::empty(),
                ) {
                    drop(pre.append_next(RUN_PLAN_TELEMETRY_PRODUCER_ID, ev));
                }
                Ok(Box::new(pre))
            }
        }),
        oid,
        tight_budget(),
    );
    recovering.observe_fact_at(
        MonotonicInstant::from_millis(0),
        &Fact::JobInDoubt { job: j1, causes: vec![] },
        None,
        None,
    );
    recovering.observe_fact_at(
        MonotonicInstant::from_millis(0),
        &Fact::JobInDoubt { job: j2, causes: vec![] },
        None,
        None,
    );
    assert_eq!(recovering.deferred_signal_count(), 2);
    assert_eq!(recovering.unsaved_signal_count(), 2);
    recovering.observe_fact_at(
        MonotonicInstant::from_millis(0),
        &Fact::JobInDoubt { job: j3, causes: vec![] },
        None,
        None,
    );
    assert_eq!(retry_calls.load(Ordering::Relaxed), 3);
    assert_eq!(recovering.sink_mode(), SignalSinkMode::Active);
    assert_eq!(recovering.deferred_signal_count(), 0);
    assert_eq!(recovering.unsaved_signal_count(), 0);
    assert_eq!(recovering.last_persist_error(), None);
    let summaries: Vec<String> = recovering
        .signal_log()
        .accepted()
        .iter()
        .filter_map(|acc| match acc.payload().body() {
            SignalBody::Observation(obs) => Some(obs.summary.as_str().to_owned()),
            _ => None,
        })
        .collect();
    assert_eq!(summaries.len(), 4);
    assert_eq!(summaries[0], "prior-event");
    assert!(summaries[1].contains("job 1:"));
    assert!(summaries[2].contains("job 2:"));
    assert!(summaries[3].contains("job 3:"));
    let mut rec_warn = Vec::new();
    recovering.finish_and_warn(&mut rec_warn);
    assert_eq!(rec_warn, Vec::<u8>::new());
}

/// Bound to `spec/features/babl.feature` (`@BABL-29`).
#[test]
fn emitter_bounds_deferred_buffer_handles_flush_failure_and_stops_on_damage() {
    let Some(oid) = resolve_commit_oid(Some("0123456789abcdef0123456789abcdef01234567")) else {
        assert!(resolve_commit_oid(None).is_some());
        return;
    };
    let j1 = JobId::const_new::<1>();
    let j2 = JobId::const_new::<2>();
    let j3 = JobId::const_new::<3>();
    let j4 = JobId::const_new::<4>();

    // 1. Deferred buffer bound drops overflow while preserving first N signals in order,
    //    and retains LockHeld warning for the dropped signals after later open succeeds.
    let overflow_calls = Arc::new(AtomicUsize::new(0));
    let overflow_calls_ref = Arc::clone(&overflow_calls);
    let mut bounded = RunPlanTelemetryEmitter::lazy_with_opener_and_limit(
        Box::new(move || {
            let attempt = overflow_calls_ref.fetch_add(1, Ordering::Relaxed);
            if attempt < 3 {
                Err(BablSignalLogError::LockHeld)
            } else {
                Ok(Box::new(InMemorySignalLogStore::new()))
            }
        }),
        oid.clone(),
        tight_budget(),
        DeferredSignalLimit::const_new::<2>(),
    );
    for job in [j1, j2, j3] {
        bounded.observe_fact_at(
            MonotonicInstant::from_millis(0),
            &Fact::JobInDoubt { job, causes: vec![] },
            None,
            None,
        );
    }
    assert_eq!(bounded.deferred_signal_count(), 2);
    assert_eq!(bounded.unsaved_signal_count(), 3);
    bounded.observe_fact_at(
        MonotonicInstant::from_millis(0),
        &Fact::JobInDoubt { job: j4, causes: vec![] },
        None,
        None,
    );
    assert_eq!(bounded.sink_mode(), SignalSinkMode::Active);
    assert_eq!(bounded.deferred_signal_count(), 0);
    assert_eq!(bounded.unsaved_signal_count(), 1);
    assert_eq!(bounded.last_persist_error(), Some(&BablSignalLogError::LockHeld));
    assert_eq!(bounded.signal_log().len(), 3);
    let mut ovf_warn = Vec::new();
    bounded.finish_and_warn(&mut ovf_warn);
    let ovf_text = String::from_utf8_lossy(&ovf_warn);
    assert_eq!(ovf_text.lines().count(), 1);
    assert!(ovf_text.contains("1 signal not saved to signal log:"));

    // 2. Flush failing partway into a capacity-1 store records exact unsaved count.
    let flush_fail_calls = Arc::new(AtomicUsize::new(0));
    let flush_fail_calls_ref = Arc::clone(&flush_fail_calls);
    let mut flush_fail = RunPlanTelemetryEmitter::lazy_with_opener(
        Box::new(move || {
            if flush_fail_calls_ref.fetch_add(1, Ordering::Relaxed) < 2 {
                Err(BablSignalLogError::LockHeld)
            } else {
                Ok(Box::new(InMemorySignalLogStore::with_capacity(
                    EventCapacity::const_new::<1>(),
                    EventCapacity::const_new::<1>(),
                )))
            }
        }),
        oid.clone(),
        tight_budget(),
    );
    flush_fail.observe_fact_at(
        MonotonicInstant::from_millis(0),
        &Fact::JobInDoubt { job: j1, causes: vec![] },
        None,
        None,
    );
    flush_fail.observe_fact_at(
        MonotonicInstant::from_millis(0),
        &Fact::JobInDoubt { job: j2, causes: vec![] },
        None,
        None,
    );
    let mut flush_fail_warn = Vec::new();
    flush_fail.finish_and_warn(&mut flush_fail_warn);
    assert_eq!(flush_fail.sink_mode(), SignalSinkMode::Active);
    assert_eq!(flush_fail.unsaved_signal_count(), 1);
    assert!(matches!(
        flush_fail.last_persist_error(),
        Some(BablSignalLogError::CausalAdmission { .. })
    ));
    assert!(String::from_utf8_lossy(&flush_fail_warn).contains("1 signal not saved"));
}

/// Bound to `spec/features/babl.feature` (`@BABL-29`).
#[test]
fn emitter_stops_reopening_on_permanent_damage_and_warns_once() {
    let Some(oid) = resolve_commit_oid(Some("0123456789abcdef0123456789abcdef01234567")) else {
        assert!(resolve_commit_oid(None).is_some());
        return;
    };
    let j1 = JobId::const_new::<1>();
    let j2 = JobId::const_new::<2>();

    // Permanent damage drops opener immediately so subsequent signals and finish_and_warn
    // never re-invoke the opener, and emits one warning with exact count.
    let dmg_calls = Arc::new(AtomicUsize::new(0));
    let dmg_calls_ref = Arc::clone(&dmg_calls);
    let mut damaged = RunPlanTelemetryEmitter::lazy_with_opener(
        Box::new(move || {
            dmg_calls_ref.fetch_add(1, Ordering::Relaxed);
            Err(BablSignalLogError::InvalidLine { line: 1, detail: "bad json".to_owned() })
        }),
        oid,
        tight_budget(),
    );
    damaged.observe_fact_at(
        MonotonicInstant::from_millis(0),
        &Fact::JobInDoubt { job: j1, causes: vec![] },
        None,
        None,
    );
    assert!(format!("{damaged:?}").contains("PermanentlyFailed"));
    damaged.observe_fact_at(
        MonotonicInstant::from_millis(0),
        &Fact::JobInDoubt { job: j2, causes: vec![] },
        None,
        None,
    );
    assert_eq!(damaged.sink_mode(), SignalSinkMode::PermanentlyFailed);
    assert_eq!(damaged.deferred_signal_count(), 0);
    assert_eq!(damaged.unsaved_signal_count(), 2);
    assert_eq!(damaged.signal_log().len(), 2);
    let mut dmg_warn = Vec::new();
    damaged.finish_and_warn(&mut dmg_warn);
    assert_eq!(dmg_calls.load(Ordering::Relaxed), 1);
    let dmg_text = String::from_utf8_lossy(&dmg_warn);
    assert_eq!(dmg_text.lines().count(), 1);
    assert!(dmg_text.contains("2 signals not saved to signal log:"));
    assert!(dmg_text.contains("invalid babl signal log line 1: bad json"));
}

mod classify_open_failure {
    use super::*;

    #[test]
    fn classifies_lock_held_as_retryable_and_all_other_errors_as_permanent() {
        assert_eq!(
            classify_open_failure(&BablSignalLogError::LockHeld),
            SignalLogOpenFailureKind::Retryable
        );
        for permanent in [
            BablSignalLogError::LineTooLong { line: 1, max: 64 },
            BablSignalLogError::InvalidLine { line: 1, detail: "corrupt".to_owned() },
            BablSignalLogError::CausalAdmission { line: 1, detail: "refused".to_owned() },
            BablSignalLogError::DepthMismatch { line: 1, recorded: 2, computed: 1 },
            BablSignalLogError::Poisoned,
            BablSignalLogError::Io { op: "open", detail: "denied".to_owned() },
        ] {
            assert_eq!(classify_open_failure(&permanent), SignalLogOpenFailureKind::Permanent);
        }
    }
}

mod tracked_breach_capacity {
    use super::*;

    mod as_u32 {
        use super::*;

        #[test]
        fn returns_exact_bounded_capacity_value() {
            assert_eq!(TrackedBreachCapacity::const_new::<1>().as_u32(), 1);
            assert_eq!(
                TrackedBreachCapacity::const_new::<DEFAULT_MAX_TRACKED_BREACH_JOBS>().as_u32(),
                DEFAULT_MAX_TRACKED_BREACH_JOBS
            );
            assert_eq!(TrackedBreachCapacity::const_new::<65_536>().as_u32(), 65_536);
        }
    }

    mod as_usize {
        use super::*;

        #[test]
        fn returns_exact_widened_capacity_value() {
            assert_eq!(TrackedBreachCapacity::const_new::<1>().as_usize(), 1);
            assert_eq!(
                TrackedBreachCapacity::const_new::<DEFAULT_MAX_TRACKED_BREACH_JOBS>().as_usize(),
                DEFAULT_MAX_TRACKED_BREACH_JOBS as usize
            );
            assert_eq!(TrackedBreachCapacity::const_new::<65_536>().as_usize(), 65_536);
        }
    }
}

mod write_unsaved_signals_warning {
    use super::*;

    #[test]
    fn suppresses_zero_and_formats_singular_and_plural_warnings() {
        let mut zero_buf = Vec::new();
        write_unsaved_signals_warning(0, &BablSignalLogError::LockHeld, &mut zero_buf);
        assert_eq!(zero_buf, Vec::<u8>::new());

        let mut one_buf = Vec::new();
        write_unsaved_signals_warning(1, &BablSignalLogError::LockHeld, &mut one_buf);
        let one_text = String::from_utf8_lossy(&one_buf);
        assert_eq!(
            one_text,
            "symbiote: warning: 1 signal not saved to signal log: exclusive babl signal log lock is held by another writer\n"
        );

        let mut many_buf = Vec::new();
        write_unsaved_signals_warning(3, &BablSignalLogError::Poisoned, &mut many_buf);
        let many_text = String::from_utf8_lossy(&many_buf);
        assert_eq!(
            many_text,
            "symbiote: warning: 3 signals not saved to signal log: babl signal log store is poisoned after failed write rollback\n"
        );
    }
}

mod active_breach_decision {
    use super::*;

    mod should_emit {
        use super::*;

        #[test]
        fn returns_true_only_for_emit_and_track() {
            assert!(!ActiveBreachDecision::WithinBudget.should_emit());
            assert!(!ActiveBreachDecision::AlreadyReported.should_emit());
            assert!(ActiveBreachDecision::EmitAndTrack.should_emit());
            assert!(!ActiveBreachDecision::SuppressedAtCapacity.should_emit());
        }
    }
}

mod completion_breach_decision {
    use super::*;

    mod should_emit {
        use super::*;

        #[test]
        fn returns_true_only_for_emit_on_completion() {
            assert!(!CompletionBreachDecision::WithinBudget.should_emit());
            assert!(!CompletionBreachDecision::AlreadyReportedClear.should_emit());
            assert!(CompletionBreachDecision::EmitOnCompletion.should_emit());
        }
    }
}

mod decide_active_breach {
    use super::*;

    #[test]
    fn classifies_within_budget_already_reported_emit_and_capacity_saturation() {
        let cap = TrackedBreachCapacity::const_new::<2>();
        assert_eq!(decide_active_breach(false, false, 0, cap), ActiveBreachDecision::WithinBudget);
        assert_eq!(decide_active_breach(false, true, 2, cap), ActiveBreachDecision::WithinBudget);
        assert_eq!(decide_active_breach(true, true, 1, cap), ActiveBreachDecision::AlreadyReported);
        assert_eq!(decide_active_breach(true, true, 2, cap), ActiveBreachDecision::AlreadyReported);
        assert_eq!(decide_active_breach(true, false, 0, cap), ActiveBreachDecision::EmitAndTrack);
        assert_eq!(decide_active_breach(true, false, 1, cap), ActiveBreachDecision::EmitAndTrack);
        assert_eq!(
            decide_active_breach(true, false, 2, cap),
            ActiveBreachDecision::SuppressedAtCapacity
        );
        assert_eq!(
            decide_active_breach(true, false, 3, cap),
            ActiveBreachDecision::SuppressedAtCapacity
        );
    }
}

mod decide_completion_breach {
    use super::*;

    #[test]
    fn suppresses_when_already_reported_and_emits_only_unreported_breaches() {
        assert_eq!(decide_completion_breach(false, false), CompletionBreachDecision::WithinBudget);
        assert_eq!(
            decide_completion_breach(true, false),
            CompletionBreachDecision::EmitOnCompletion
        );
        assert_eq!(
            decide_completion_breach(false, true),
            CompletionBreachDecision::AlreadyReportedClear
        );
        assert_eq!(
            decide_completion_breach(true, true),
            CompletionBreachDecision::AlreadyReportedClear
        );
    }
}

mod run_plan_telemetry_emitter {
    use super::*;

    mod from_store {
        use super::*;

        #[test]
        fn initializes_default_tracking_capacity_and_empty_sets() {
            let Some(oid) = test_oid() else {
                assert!(test_oid().is_some());
                return;
            };
            let em = RunPlanTelemetryEmitter::from_store(
                Box::new(InMemorySignalLogStore::new()),
                oid,
                tight_budget(),
            );
            assert_eq!(em.budget(), tight_budget());
            assert_eq!(
                em.tracked_breach_capacity(),
                TrackedBreachCapacity::const_new::<DEFAULT_MAX_TRACKED_BREACH_JOBS>()
            );
            assert_eq!(em.tracked_latency_breach_count(), 0);
            assert_eq!(em.tracked_token_cost_breach_count(), 0);
            assert_eq!(em.last_persist_error(), None);
            assert!(em.signal_log().is_empty());
        }
    }

    mod lazy_with_opener {
        use super::*;

        #[test]
        fn initializes_default_tracking_capacity_and_empty_sets_before_open() {
            let Some(oid) = test_oid() else {
                assert!(test_oid().is_some());
                return;
            };
            let em = RunPlanTelemetryEmitter::lazy_with_opener(
                Box::new(|| Ok(Box::new(InMemorySignalLogStore::new()))),
                oid,
                tight_budget(),
            );
            assert_eq!(em.budget(), tight_budget());
            assert_eq!(
                em.tracked_breach_capacity(),
                TrackedBreachCapacity::const_new::<DEFAULT_MAX_TRACKED_BREACH_JOBS>()
            );
            assert_eq!(em.tracked_latency_breach_count(), 0);
            assert_eq!(em.tracked_token_cost_breach_count(), 0);
            assert_eq!(em.last_persist_error(), None);
            assert!(em.signal_log().is_empty());
        }
    }

    mod with_tracked_breach_capacity {
        use super::*;

        #[test]
        fn overrides_capacity_and_enforces_it_during_observations() {
            let Some(oid) = test_oid() else {
                assert!(test_oid().is_some());
                return;
            };
            let cap = TrackedBreachCapacity::const_new::<1>();
            let mut em = RunPlanTelemetryEmitter::in_memory(oid, tight_budget())
                .with_tracked_breach_capacity(cap);
            assert_eq!(em.tracked_breach_capacity(), cap);

            em.observe_job_telemetry(JobTelemetrySample {
                job_id: JobId::const_new::<1>(),
                elapsed_ms: 101,
                total_tokens: 0,
                cost_micros: 0,
            });
            em.observe_job_telemetry(JobTelemetrySample {
                job_id: JobId::const_new::<2>(),
                elapsed_ms: 101,
                total_tokens: 0,
                cost_micros: 0,
            });
            assert_eq!(em.tracked_latency_breach_count(), 1);
            assert_eq!(em.signal_log().len(), 1);
        }
    }

    mod tracked_breach_capacity {
        use super::*;

        #[test]
        fn reports_default_and_overridden_capacity() {
            let Some(oid) = test_oid() else {
                assert!(test_oid().is_some());
                return;
            };
            let em = RunPlanTelemetryEmitter::in_memory(oid, tight_budget());
            assert_eq!(
                em.tracked_breach_capacity(),
                TrackedBreachCapacity::const_new::<DEFAULT_MAX_TRACKED_BREACH_JOBS>()
            );
            let updated = em.with_tracked_breach_capacity(TrackedBreachCapacity::const_new::<7>());
            assert_eq!(updated.tracked_breach_capacity(), TrackedBreachCapacity::const_new::<7>());
        }
    }

    mod tracked_latency_breach_count {
        use super::*;

        #[test]
        fn tracks_active_latency_breaches_and_clears_on_job_end() {
            let Some(oid) = test_oid() else {
                assert!(test_oid().is_some());
                return;
            };
            let mut em = RunPlanTelemetryEmitter::in_memory(oid, tight_budget());
            let j1 = JobId::const_new::<1>();
            let j2 = JobId::const_new::<2>();
            assert_eq!(em.tracked_latency_breach_count(), 0);

            em.observe_job_telemetry(JobTelemetrySample {
                job_id: j1,
                elapsed_ms: 101,
                total_tokens: 0,
                cost_micros: 0,
            });
            assert_eq!(em.tracked_latency_breach_count(), 1);

            em.observe_job_telemetry(JobTelemetrySample {
                job_id: j1,
                elapsed_ms: 500,
                total_tokens: 0,
                cost_micros: 0,
            });
            assert_eq!(em.tracked_latency_breach_count(), 1);

            em.observe_job_telemetry(JobTelemetrySample {
                job_id: j2,
                elapsed_ms: 150,
                total_tokens: 0,
                cost_micros: 0,
            });
            assert_eq!(em.tracked_latency_breach_count(), 2);

            em.observe_fact_at(
                MonotonicInstant::from_millis(500),
                &Fact::JobCancelled { job: j1, causes: vec![] },
                None,
                None,
            );
            assert_eq!(em.tracked_latency_breach_count(), 1);
        }
    }

    mod tracked_token_cost_breach_count {
        use super::*;

        #[test]
        fn tracks_active_token_cost_breaches_and_clears_on_job_end() {
            let Some(oid) = test_oid() else {
                assert!(test_oid().is_some());
                return;
            };
            let mut em = RunPlanTelemetryEmitter::in_memory(oid, tight_budget());
            let j1 = JobId::const_new::<1>();
            let j2 = JobId::const_new::<2>();
            assert_eq!(em.tracked_token_cost_breach_count(), 0);

            em.observe_job_telemetry(JobTelemetrySample {
                job_id: j1,
                elapsed_ms: 0,
                total_tokens: 501,
                cost_micros: 0,
            });
            assert_eq!(em.tracked_token_cost_breach_count(), 1);

            em.observe_job_telemetry(JobTelemetrySample {
                job_id: j1,
                elapsed_ms: 0,
                total_tokens: 900,
                cost_micros: 900,
            });
            assert_eq!(em.tracked_token_cost_breach_count(), 1);

            em.observe_job_telemetry(JobTelemetrySample {
                job_id: j2,
                elapsed_ms: 0,
                total_tokens: 0,
                cost_micros: 251,
            });
            assert_eq!(em.tracked_token_cost_breach_count(), 2);

            em.observe_fact_at(
                MonotonicInstant::from_millis(50),
                &Fact::JobCancelled { job: j1, causes: vec![] },
                None,
                None,
            );
            assert_eq!(em.tracked_token_cost_breach_count(), 1);
        }
    }

    mod observe_job_telemetry {
        use super::*;

        #[test]
        fn emits_once_per_job_and_kind_and_respects_boundaries_and_capacity() {
            let Some(oid) = test_oid() else {
                assert!(test_oid().is_some());
                return;
            };
            let mut em = RunPlanTelemetryEmitter::in_memory(oid, tight_budget())
                .with_tracked_breach_capacity(TrackedBreachCapacity::const_new::<2>());
            let j1 = JobId::const_new::<1>();
            let j2 = JobId::const_new::<2>();
            let j3 = JobId::const_new::<3>();

            // Exact threshold values do not breach (`>` is strict).
            em.observe_job_telemetry(JobTelemetrySample {
                job_id: j1,
                elapsed_ms: 100,
                total_tokens: 500,
                cost_micros: 250,
            });
            assert_eq!(em.signal_log().len(), 0);
            assert_eq!(em.tracked_latency_breach_count(), 0);
            assert_eq!(em.tracked_token_cost_breach_count(), 0);

            // First latency breach and first token breach emit once each.
            em.observe_job_telemetry(JobTelemetrySample {
                job_id: j1,
                elapsed_ms: 101,
                total_tokens: 501,
                cost_micros: 10,
            });
            assert_eq!(em.signal_log().len(), 2);
            assert_eq!(em.tracked_latency_breach_count(), 1);
            assert_eq!(em.tracked_token_cost_breach_count(), 1);

            // Repeated latency + subsequent cost breach for j1 emit zero duplicates.
            em.observe_job_telemetry(JobTelemetrySample {
                job_id: j1,
                elapsed_ms: 999,
                total_tokens: 999,
                cost_micros: 999,
            });
            assert_eq!(em.signal_log().len(), 2);

            // Second job breaches latency and cost only -> fills capacity 2 for both kinds.
            em.observe_job_telemetry(JobTelemetrySample {
                job_id: j2,
                elapsed_ms: 200,
                total_tokens: 10,
                cost_micros: 251,
            });
            assert_eq!(em.signal_log().len(), 4);
            assert_eq!(em.tracked_latency_breach_count(), 2);
            assert_eq!(em.tracked_token_cost_breach_count(), 2);

            // Third active job is suppressed fail-closed at capacity without evicting j1 or j2.
            em.observe_job_telemetry(JobTelemetrySample {
                job_id: j3,
                elapsed_ms: 300,
                total_tokens: 600,
                cost_micros: 600,
            });
            assert_eq!(em.signal_log().len(), 4);
            assert_eq!(em.tracked_latency_breach_count(), 2);
            assert_eq!(em.tracked_token_cost_breach_count(), 2);

            // Re-polling j1 still does not duplicate (proving j1 was not evicted).
            em.observe_job_telemetry(JobTelemetrySample {
                job_id: j1,
                elapsed_ms: 1_200,
                total_tokens: 1_200,
                cost_micros: 1_200,
            });
            assert_eq!(em.signal_log().len(), 4);

            let summaries = observation_summaries(&em);
            assert_eq!(
                summaries[0],
                "run-plan latency excursion on job 1: elapsed 101 ms exceeds budget 100 ms"
            );
            assert_eq!(
                summaries[1],
                "run-plan token/cost excursion on job 1: total_tokens 501 (budget 500), cost_micros 10 (budget 250)"
            );
            assert_eq!(
                summaries[2],
                "run-plan latency excursion on job 2: elapsed 200 ms exceeds budget 100 ms"
            );
            assert_eq!(
                summaries[3],
                "run-plan token/cost excursion on job 2: total_tokens 10 (budget 500), cost_micros 251 (budget 250)"
            );
        }
    }

    mod observe_fact_at {
        use super::*;

        #[test]
        fn bounds_job_starts_and_updates_existing_submission_timestamp() {
            let Some(oid) = test_oid() else {
                assert!(test_oid().is_some());
                return;
            };
            let mut em = RunPlanTelemetryEmitter::in_memory(oid, tight_budget())
                .with_tracked_breach_capacity(TrackedBreachCapacity::const_new::<2>());
            let j1 = JobId::const_new::<1>();
            let j2 = JobId::const_new::<2>();
            let j3 = JobId::const_new::<3>();

            // Submit j1 twice (exercises contains_key == true update) and j2 (fills cap = 2).
            em.observe_fact_at(
                MonotonicInstant::from_millis(0),
                &job_submitted_fact(j1),
                None,
                None,
            );
            em.observe_fact_at(
                MonotonicInstant::from_millis(200),
                &job_submitted_fact(j1),
                None,
                None,
            );
            em.observe_fact_at(
                MonotonicInstant::from_millis(0),
                &job_submitted_fact(j2),
                None,
                None,
            );
            // Submit j3 when job_started_at is at capacity (2): ignored without evicting j1/j2.
            em.observe_fact_at(
                MonotonicInstant::from_millis(0),
                &job_submitted_fact(j3),
                None,
                None,
            );

            // Completing j3 at t=500ms without worker telemetry sees clock_elapsed=0 (not tracked).
            em.observe_fact_at(
                MonotonicInstant::from_millis(500),
                &Fact::JobCancelled { job: j3, causes: vec![] },
                None,
                None,
            );
            assert_eq!(em.signal_log().len(), 0);

            // Completing j1 at t=300ms sees elapsed = 300 - 200 = 100ms (exact budget, no breach),
            // proving the second JobSubmitted updated j1's start timestamp.
            em.observe_fact_at(
                MonotonicInstant::from_millis(300),
                &job_succeeded_fact(j1),
                None,
                Some(WorkerProgressTelemetry {
                    job_id: j1,
                    elapsed_ms: 50,
                    idle_ms: 0,
                    bytes_observed: 4,
                }),
            );
            assert_eq!(em.signal_log().len(), 0);
        }

        #[test]
        fn deduplicates_completion_and_clears_active_breach_tracking() {
            let Some(oid) = test_oid() else {
                assert!(test_oid().is_some());
                return;
            };
            let mut em = RunPlanTelemetryEmitter::in_memory(oid, tight_budget())
                .with_tracked_breach_capacity(TrackedBreachCapacity::const_new::<2>());
            let j2 = JobId::const_new::<2>();
            let j4 = JobId::const_new::<4>();

            em.observe_fact_at(
                MonotonicInstant::from_millis(0),
                &job_submitted_fact(j2),
                None,
                None,
            );
            // Active breach for j2 (both latency and token/cost), then completion emits 0 duplicates
            // and clears BOTH tracking sets.
            em.observe_job_telemetry(JobTelemetrySample {
                job_id: j2,
                elapsed_ms: 150,
                total_tokens: 600,
                cost_micros: 0,
            });
            assert_eq!(em.signal_log().len(), 2);
            assert_eq!(em.tracked_latency_breach_count(), 1);
            assert_eq!(em.tracked_token_cost_breach_count(), 1);

            em.observe_fact_at(
                MonotonicInstant::from_millis(500),
                &job_succeeded_fact(j2),
                None,
                Some(WorkerProgressTelemetry {
                    job_id: j2,
                    elapsed_ms: 600,
                    idle_ms: 0,
                    bytes_observed: 8,
                }),
            );
            assert_eq!(em.signal_log().len(), 2);
            assert_eq!(em.tracked_latency_breach_count(), 0);
            assert_eq!(em.tracked_token_cost_breach_count(), 0);

            // Completion-only slow job (j4) emits once on completion and leaves sets empty.
            em.observe_fact_at(
                MonotonicInstant::from_millis(100),
                &job_submitted_fact(j4),
                None,
                None,
            );
            em.observe_fact_at(
                MonotonicInstant::from_millis(250),
                &job_succeeded_fact(j4),
                None,
                None,
            );
            assert_eq!(em.signal_log().len(), 3);
            assert_eq!(em.tracked_latency_breach_count(), 0);
            assert_eq!(
                observation_summaries(&em)[2],
                "run-plan latency excursion on job 4: elapsed 150 ms exceeds budget 100 ms"
            );
        }

        #[test]
        fn clears_superseded_job_tracking_on_retry() {
            let Some(oid) = test_oid() else {
                assert!(test_oid().is_some());
                return;
            };
            let mut em = RunPlanTelemetryEmitter::in_memory(oid, tight_budget())
                .with_tracked_breach_capacity(TrackedBreachCapacity::const_new::<2>());
            let j5 = JobId::const_new::<5>();
            let j6 = JobId::const_new::<6>();
            let j7 = JobId::const_new::<7>();

            em.observe_fact_at(
                MonotonicInstant::from_millis(0),
                &job_submitted_fact(j5),
                None,
                None,
            );
            em.observe_fact_at(
                MonotonicInstant::from_millis(0),
                &job_submitted_fact(j6),
                None,
                None,
            );
            em.observe_job_telemetry(JobTelemetrySample {
                job_id: j5,
                elapsed_ms: 200,
                total_tokens: 700,
                cost_micros: 0,
            });
            assert_eq!(em.tracked_latency_breach_count(), 1);
            assert_eq!(em.tracked_token_cost_breach_count(), 1);
            if let Ok(ev_id) = EventId::try_new(1, 1) {
                em.observe_fact_at(
                    MonotonicInstant::from_millis(200),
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
            assert_eq!(em.tracked_latency_breach_count(), 0);
            assert_eq!(em.tracked_token_cost_breach_count(), 0);

            // Because j5 was removed from job_started_at, j7 now fits within capacity 2.
            em.observe_fact_at(
                MonotonicInstant::from_millis(100),
                &job_submitted_fact(j7),
                None,
                None,
            );
            em.observe_fact_at(
                MonotonicInstant::from_millis(300),
                &Fact::JobCancelled { job: j7, causes: vec![] },
                None,
                None,
            );
            let summaries = observation_summaries(&em);
            assert!(summaries.iter().any(|s| s.contains("job 5 retried as replacement job 7")));
            assert!(summaries.iter().any(|s| {
                s == "run-plan latency excursion on job 7: elapsed 200 ms exceeds budget 100 ms"
            }));
        }

        #[test]
        fn records_failure_diagnostics_in_doubt_and_ignores_unrelated_facts() {
            let Some(oid) = test_oid() else {
                assert!(test_oid().is_some());
                return;
            };
            let mut em = RunPlanTelemetryEmitter::in_memory(oid, tight_budget());
            let j6 = JobId::const_new::<6>();
            em.observe_fact_at(
                MonotonicInstant::from_millis(0),
                &job_submitted_fact(j6),
                None,
                None,
            );
            let t = MonotonicInstant::from_millis(300);
            if let (Ok(parse_diag), Ok(non_parse_diag)) = (
                CliFailureDiagnostic::try_new(CliFailureClass::MalformedOutput, None, None),
                CliFailureDiagnostic::try_new(CliFailureClass::TimedOut, None, None),
            ) {
                let f_val = Fact::JobFailed {
                    job: j6,
                    reason: FailureKind::ValidationRejected,
                    causes: vec![],
                };
                let f_cap = Fact::JobFailed {
                    job: j6,
                    reason: FailureKind::CapabilityError,
                    causes: vec![],
                };
                let before_fail = em.signal_log().len();
                em.observe_fact_at(t, &f_val, Some(&parse_diag), None);
                assert_eq!(em.signal_log().len(), before_fail + 2);
                em.observe_fact_at(t, &f_cap, Some(&non_parse_diag), None);
                assert_eq!(em.signal_log().len(), before_fail + 2);
                em.observe_fact_at(t, &f_val, None, None);
                assert_eq!(em.signal_log().len(), before_fail + 3);
                em.observe_fact_at(t, &f_cap, None, None);
                assert_eq!(em.signal_log().len(), before_fail + 3);
            }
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
            assert!(
                summaries
                    .iter()
                    .any(|s| s.contains("provider parse rejection on job 6 (malformed_output)"))
            );
            assert!(
                summaries
                    .iter()
                    .any(|s| s.contains("provider parse rejection on job 6 (validation_rejected)"))
            );
            assert!(summaries.iter().any(|s| s.contains("job entered in_doubt")));
            assert!(summaries.iter().any(|s| s.contains("retry safety evidence recorded")));
        }
    }
}

mod sanitize_signal_summary {
    use super::*;

    #[test]
    fn always_returns_escaped_printable_ascii_and_falls_back_on_blank() {
        assert_eq!(sanitize_signal_summary("line1\n\tline2", "fb").as_str(), "line1  line2");
        assert_eq!(
            sanitize_signal_summary("╭─ café │ 😀 ─╯", "fb").as_str(),
            "\\u{256d}\\u{2500} caf\\u{e9} \\u{2502} \\u{1f600} \\u{2500}\\u{256f}"
        );
        assert_eq!(sanitize_signal_summary("  \x07\t\u{85} ", "fallback").as_str(), "fallback");
        assert_eq!(sanitize_signal_summary(" \t ", " \n ").as_str(), "empty summary");
        let boundary = format!("{}éZ", "a".repeat(509));
        assert_eq!(sanitize_signal_summary(&boundary, "fb").as_str(), "a".repeat(509));
    }
}

mod build_operational_signal_event {
    use super::*;

    #[test]
    fn builds_observed_signal_for_non_ascii_and_blank_diagnostics_without_dropping() {
        let Some(oid) = resolve_commit_oid(None) else {
            assert!(resolve_commit_oid(None).is_some());
            return;
        };
        for &kind in OperationalSignalKind::members() {
            let ev_non_ascii = build_operational_signal_event(
                kind,
                "error: ╭─ café 😀 ─╯",
                oid.clone(),
                CausalParents::empty(),
            );
            assert!(ev_non_ascii.is_some());
            if let Some(signal) = ev_non_ascii {
                assert_eq!(signal.source(), SignalSource::RunPlanTelemetry);
                assert_eq!(signal.status(), ClaimStatus::Observed);
                assert!(matches!(
                    signal.body(),
                    symbiote_babl::SignalBody::Observation(obs)
                        if obs.summary.as_str()
                            == "error: \\u{256d}\\u{2500} caf\\u{e9} \\u{1f600} \\u{2500}\\u{256f}"
                ));
            }
            let ev_blank = build_operational_signal_event(
                kind,
                " \t\n\u{85} ",
                oid.clone(),
                CausalParents::empty(),
            );
            assert!(ev_blank.is_some());
            if let Some(signal) = ev_blank {
                assert!(matches!(
                    signal.body(),
                    symbiote_babl::SignalBody::Observation(obs) if obs.summary.as_str() == kind.as_str()
                ));
            }
        }
    }
}
