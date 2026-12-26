use core::num::NonZeroU32;
use core::str::FromStr as _;
use core::time::Duration;

use symbiote_adapter_cli::{CliFailureClass, CliFailureDiagnostic, WorkerProgressTelemetry};
use symbiote_babl::{
    CausalParents, ClaimStatus, FormatVersion as BablFormatVersion, PreventionLayer, SignalSource,
    WorkStratum,
};
use symbiote_event_log::{EventCapacity, EventId};
use symbiote_kernel::{Fact, FailureKind, JobId, RetrySafetyEvidence, RetryWitnessId};
use symbiote_runtime::{
    BablSignalLogError, BoundedResourceKind, InMemorySignalLogStore, ManualClock, MonotonicInstant,
    SoftLimitCrossing, resolve_commit_oid,
};

use symbiote_babl_runner::{
    CostBudgetMicros, DEFAULT_MAX_COST_MICROS, DEFAULT_MAX_LATENCY_MS, DEFAULT_MAX_TOTAL_TOKENS,
    JobTelemetrySample, LatencyBudgetMs, OperationalSignalKind, RunPlanTelemetryEmitter,
    TelemetryBudget, TokenBudgetLimit, build_operational_signal_event, is_provider_parse_rejection,
    operational_signal_stratum, operational_signal_subgraph, operational_signal_subgraph_spec,
    operational_signal_target_layer, persist_soft_limit_crossings_with_store,
    sanitize_signal_summary, write_soft_limit_warnings,
};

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

    assert_eq!(
        sanitize_signal_summary("line1\n\tline2", "fb")
            .as_ref()
            .map(symbiote_babl::SignalSummary::as_str),
        Some("line1  line2")
    );
    assert_eq!(
        sanitize_signal_summary("  \n\t ", "fallback")
            .as_ref()
            .map(symbiote_babl::SignalSummary::as_str),
        Some("fallback")
    );
    let long = "a".repeat(600);
    assert_eq!(sanitize_signal_summary(&long, "fb").map(|s| s.as_str().len()), Some(512));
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
    assert!(format!("{lazy_ok:?}").contains("Lazy"));
    assert!(lazy_ok.signal_log().is_empty());
    lazy_ok.observe_fact_at(
        MonotonicInstant::from_millis(0),
        &Fact::JobInDoubt { job: j1, causes: vec![] },
        None,
        None,
    );
    assert_eq!(lazy_ok.last_persist_error(), None);
    assert_eq!(lazy_ok.signal_log().len(), 1);

    // Lazy opener failure path falls back to in-memory store and records error.
    let mut lazy_err = RunPlanTelemetryEmitter::lazy_with_opener(
        Box::new(|| Err(BablSignalLogError::LockHeld)),
        oid.clone(),
        tight_budget(),
    );
    lazy_err.observe_fact_at(
        MonotonicInstant::from_millis(0),
        &Fact::JobInDoubt { job: j1, causes: vec![] },
        None,
        None,
    );
    assert_eq!(lazy_err.last_persist_error(), Some(&BablSignalLogError::LockHeld));
    assert_eq!(lazy_err.signal_log().len(), 1);
    lazy_err.observe_fact_at(
        MonotonicInstant::from_millis(0),
        &Fact::JobInDoubt { job: j2, causes: vec![] },
        None,
        None,
    );
    assert_eq!(lazy_err.signal_log().len(), 2);

    // Capacity-1 injected store captures CausalAdmission in last_persist_error.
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
    assert!(matches!(
        cap_em.last_persist_error(),
        Some(BablSignalLogError::CausalAdmission { .. })
    ));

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
