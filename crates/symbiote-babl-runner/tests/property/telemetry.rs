use core::num::NonZeroU32;
use core::str::FromStr as _;
use core::time::Duration;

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
    CostBudgetMicros, JobTelemetrySample, LatencyBudgetMs, OperationalSignalKind,
    RunPlanTelemetryEmitter, TelemetryBudget, TokenBudgetLimit, build_operational_signal_event,
    is_provider_parse_rejection, operational_signal_stratum, operational_signal_subgraph,
    operational_signal_subgraph_spec, operational_signal_target_layer,
    persist_soft_limit_crossings_with_store, sanitize_signal_summary, write_soft_limit_warnings,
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
        prop_assert!(lazy_dbg.contains("Lazy"));
        prop_assert!(lazy_ok.signal_log().is_empty());
        lazy_ok.observe_fact_at(
            MonotonicInstant::from_millis(0),
            &Fact::JobInDoubt { job: j1, causes: vec![] },
            None,
            None,
        );
        prop_assert_eq!(lazy_ok.signal_log().len(), 1);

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
        prop_assert_eq!(lazy_err.signal_log().len(), 2);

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
