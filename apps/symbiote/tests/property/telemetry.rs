use core::num::NonZeroU32;
use core::str::FromStr as _;
use core::time::Duration;
use std::fs;
use std::sync::atomic::{AtomicU64, Ordering};

use proptest::prelude::*;
use symbiote_adapter_cli::{CliFailureClass, CliFailureDiagnostic, WorkerProgressTelemetry};
use symbiote_adapter_llm::{CostMicros, TokenCount, TokenUsage};
use symbiote_babl::{CausalParents, ClaimStatus, FormatVersion as BablFormatVersion, SignalSource};
use symbiote_context::{Context, ContextId, ContextStore, EXPECTED_MAX_CONTEXT_TOTAL_BYTES};
use symbiote_event_log::{EventCapacity, EventId};
use symbiote_kernel::{
    ExecutionState, Fact, FailureKind, JobId, RetrySafetyEvidence, RetryWitnessId,
};
use symbiote_petri::GuardTag;
use symbiote_runtime::{
    BABL_SIGNAL_LOG_FILE_NAME, BablSignalLogError, BoundedResourceKind, FileSignalLogStore,
    ManualClock, MonotonicInstant, SoftLimitCrossing, resolve_commit_oid,
};

use super::{
    CostBudgetMicros, LatencyBudgetMs, OperationalSignalKind, RunPlanTelemetryEmitter,
    TelemetryBudget, TokenBudgetLimit, build_operational_signal_event, is_provider_parse_rejection,
    observe_execution_soft_limits_with_log, observe_refusal_soft_limit_with_log,
    operational_signal_stratum, operational_signal_subgraph, operational_signal_subgraph_spec,
    operational_signal_target_layer, persist_soft_limit_crossings, resolve_telemetry_commit_oid,
    sanitize_signal_summary,
};
use crate::plan_runner::WorkerTelemetryEvent;

static TELEMETRY_PROP_TMP: AtomicU64 = AtomicU64::new(0);

mod telemetry {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(16))]

        #[test]
        fn operational_domains_subgraphs_and_sanitization_preserve_invariants(
            kind_idx in 0usize..4,
            class_idx in 0usize..13,
            lat_raw in 1u32..=10_000,
            tok_raw in 1u32..=10_000,
            cost_raw in 1u32..=10_000,
            extra_len in 0usize..=64,
        ) {
            let def = TelemetryBudget::default();
            prop_assert!(def.max_latency_ms.as_u64() > 0);
            prop_assert!(def.max_total_tokens.as_u64() > 0);
            prop_assert!(def.max_cost_micros.as_u64() > 0);

            if let (Some(nl), Some(nt), Some(nc)) =
                (NonZeroU32::new(lat_raw), NonZeroU32::new(tok_raw), NonZeroU32::new(cost_raw))
                && let (Ok(l), Ok(t), Ok(c)) = (
                    LatencyBudgetMs::try_new(nl),
                    TokenBudgetLimit::try_new(nt),
                    CostBudgetMicros::try_new(nc),
                )
            {
                prop_assert_eq!(l.as_u32(), lat_raw);
                prop_assert_eq!(l.as_u64(), u64::from(lat_raw));
                prop_assert_eq!(t.as_u32(), tok_raw);
                prop_assert_eq!(t.as_u64(), u64::from(tok_raw));
                prop_assert_eq!(c.as_u32(), cost_raw);
                prop_assert_eq!(c.as_u64(), u64::from(cost_raw));
                prop_assert_eq!(l.to_string(), lat_raw.to_string());
                prop_assert_eq!(t.to_string(), tok_raw.to_string());
                prop_assert_eq!(c.to_string(), cost_raw.to_string());
                prop_assert_eq!(LatencyBudgetMs::from_str(&l.to_string()).ok(), Some(l));
                prop_assert_eq!(TokenBudgetLimit::from_str(&t.to_string()).ok(), Some(t));
                prop_assert_eq!(CostBudgetMicros::from_str(&c.to_string()).ok(), Some(c));
                prop_assert!(LatencyBudgetMs::from_str("0").is_err());
                prop_assert!(TokenBudgetLimit::from_str("0").is_err());
                prop_assert!(CostBudgetMicros::from_str("0").is_err());
                prop_assert_eq!(serde_json::from_str::<LatencyBudgetMs>(&l.to_string()).ok(), Some(l));
                prop_assert_eq!(serde_json::from_str::<TokenBudgetLimit>(&t.to_string()).ok(), Some(t));
                prop_assert_eq!(serde_json::from_str::<CostBudgetMicros>(&c.to_string()).ok(), Some(c));
                prop_assert!(serde_json::to_string(&l).is_ok());
                prop_assert!(serde_json::to_string(&t).is_ok());
                prop_assert!(serde_json::to_string(&c).is_ok());
            }
            prop_assert!(NonZeroU32::new(86_400_001).is_some_and(|n| LatencyBudgetMs::try_new(n).is_err()));
            prop_assert!(NonZeroU32::new(100_000_001).is_some_and(|n| TokenBudgetLimit::try_new(n).is_err()));
            prop_assert!(NonZeroU32::new(1_000_000_001).is_some_and(|n| CostBudgetMicros::try_new(n).is_err()));
            prop_assert!(serde_json::from_str::<LatencyBudgetMs>("0").is_err());
            prop_assert!(serde_json::from_str::<TokenBudgetLimit>("0").is_err());
            prop_assert!(serde_json::from_str::<CostBudgetMicros>("0").is_err());

            let kind = OperationalSignalKind::members()[kind_idx];
            prop_assert_eq!(OperationalSignalKind::parse(kind.as_str()), Ok(kind));
            let (raw_c, raw_t) = operational_signal_subgraph_spec(kind);
            let (crates, tags) = operational_signal_subgraph(kind);
            prop_assert_eq!(crates.len(), raw_c.len());
            prop_assert_eq!(tags.len(), raw_t.len());
            let _ = operational_signal_stratum(kind);
            let _ = operational_signal_target_layer(kind);

            let class = CliFailureClass::members()[class_idx];
            let expected_parse = matches!(
                class,
                CliFailureClass::EmptyOutput
                    | CliFailureClass::MalformedOutput
                    | CliFailureClass::MissingAssistantText
                    | CliFailureClass::ValidationRejected
            );
            prop_assert_eq!(is_provider_parse_rejection(class), expected_parse);

            let long = format!("ok\n\t{}", "x".repeat(520 + extra_len));
            let s1 = sanitize_signal_summary(&long, "fb");
            prop_assert!(s1.is_some_and(|s| s.as_str().len() <= 512));
            let s2 = sanitize_signal_summary(" \t\n ", "fb");
            prop_assert_eq!(s2.as_ref().map(symbiote_babl::SignalSummary::as_str), Some("fb"));

            if let Some(oid) = resolve_telemetry_commit_oid(None) {
                let ev = build_operational_signal_event(kind, "summary", oid, CausalParents::empty());
                prop_assert!(ev.is_some());
                if let Some(event) = ev {
                    prop_assert_eq!(event.format_version(), BablFormatVersion::V1);
                    prop_assert_eq!(event.source(), SignalSource::RunPlanTelemetry);
                    prop_assert_eq!(event.status(), ClaimStatus::Observed);
                }
            }
        }

        #[test]
        fn emitter_and_soft_limit_wiring_record_and_persist_all_observed_classes(
            lat_over in 1u64..=500,
            tok_over in 1u64..=500,
            cost_over in 1u64..=500,
            hex in "[0-9a-f]{40}",
        ) {
            let n = TELEMETRY_PROP_TMP.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "symbiote-telemetry-prop-{}-{n}",
                std::process::id()
            ));
            drop(fs::remove_dir_all(&dir));

            let Some(oid) = resolve_commit_oid(Some(&hex)) else {
                return Err(TestCaseError::fail("valid oid"));
            };
            let budget = TelemetryBudget {
                max_latency_ms: LatencyBudgetMs::const_new::<100>(),
                max_total_tokens: TokenBudgetLimit::const_new::<200>(),
                max_cost_micros: CostBudgetMicros::const_new::<300>(),
            };
            let clock = ManualClock::new();
            let mut em = RunPlanTelemetryEmitter::for_state_dir(None, oid.clone(), budget);
            prop_assert_eq!(em.budget(), budget);
            prop_assert_eq!(em.last_persist_error(), None);
            prop_assert!(em.signal_log().is_empty());

            let j1 = JobId::const_new::<1>();
            let j2 = JobId::const_new::<2>();
            let j3 = JobId::const_new::<3>();

            // Within budget -> 0 events.
            em.observe_worker_telemetry(&WorkerTelemetryEvent {
                job_id: j1,
                elapsed_ms: 50,
                bytes_observed: 1,
                token_usage: None,
                cost_micros: None,
            });
            prop_assert!(em.signal_log().is_empty());

            // Clock-based latency excursion on JobSucceeded + JobCancelled + no-op JobRunning.
            em.observe_fact_with_clock(
                &clock,
                &Fact::JobSubmitted {
                    job: j1,
                    deadline_epoch_ms: None,
                    producer_descriptor_id: None,
                    consumed_guidance_count: None,
                    causes: vec![],
                },
                None,
                None,
            );
            em.observe_fact_with_clock(
                &clock,
                &Fact::JobRunning { job: j1, causes: vec![] },
                None,
                None,
            );
            let _ = clock.advance(Duration::from_millis(100 + lat_over));
            em.observe_fact_with_clock(
                &clock,
                &Fact::JobSucceeded {
                    job: j1,
                    outcome: GuardTag::const_new::<1>(),
                    output_context_id: ContextId::const_new::<1>(),
                    proposed_expansion: None,
                    causes: vec![],
                },
                None,
                None,
            );
            em.observe_fact_at(
                MonotonicInstant::from_millis(10),
                &Fact::JobCancelled { job: j2, causes: vec![] },
                None,
                Some(WorkerProgressTelemetry {
                    job_id: j2,
                    elapsed_ms: 100 + lat_over,
                    idle_ms: 0,
                    bytes_observed: 5,
                }),
            );

            // Token excursion and cost excursion.
            let total = 200 + tok_over;
            if let Ok(usage) = TokenUsage::try_new(
                TokenCount::saturating_from_u64(total),
                TokenCount::const_new::<0>(),
                TokenCount::const_new::<0>(),
                TokenCount::const_new::<0>(),
            ) {
                em.observe_worker_telemetry(&WorkerTelemetryEvent {
                    job_id: j1,
                    elapsed_ms: 10,
                    bytes_observed: 0,
                    token_usage: Some(usage),
                    cost_micros: None,
                });
            }
            em.observe_worker_telemetry(&WorkerTelemetryEvent {
                job_id: j1,
                elapsed_ms: 10,
                bytes_observed: 0,
                token_usage: None,
                cost_micros: Some(CostMicros::saturating_from_u64(300 + cost_over)),
            });

            // Parse rejection with diagnostic, non-parse diagnostic, fallback ValidationRejected, non-parse fallback.
            if let (Ok(parse_d), Ok(other_d)) = (
                CliFailureDiagnostic::try_new(CliFailureClass::EmptyOutput, None, None),
                CliFailureDiagnostic::try_new(CliFailureClass::TimedOut, None, None),
            ) {
                em.observe_fact_at(
                    MonotonicInstant::from_millis(0),
                    &Fact::JobFailed {
                        job: j2,
                        reason: FailureKind::ValidationRejected,
                        causes: vec![],
                    },
                    Some(&parse_d),
                    None,
                );
                em.observe_fact_at(
                    MonotonicInstant::from_millis(0),
                    &Fact::JobFailed { job: j2, reason: FailureKind::TimedOut, causes: vec![] },
                    Some(&other_d),
                    None,
                );
            }
            em.observe_fact_at(
                MonotonicInstant::from_millis(0),
                &Fact::JobFailed { job: j3, reason: FailureKind::ValidationRejected, causes: vec![] },
                None,
                None,
            );
            em.observe_fact_at(
                MonotonicInstant::from_millis(0),
                &Fact::JobFailed { job: j3, reason: FailureKind::TimedOut, causes: vec![] },
                None,
                None,
            );

            // Retry & InDoubt facts.
            em.observe_fact_at(
                MonotonicInstant::from_millis(0),
                &Fact::JobInDoubt { job: j3, causes: vec![] },
                None,
                None,
            );
            em.observe_fact_at(
                MonotonicInstant::from_millis(0),
                &Fact::RetryEvidenceRecorded {
                    job: j3,
                    evidence: RetrySafetyEvidence::typed_semantics(RetryWitnessId::from(j3)),
                    causes: vec![],
                },
                None,
                None,
            );
            if let Ok(ev_id) = EventId::try_new(1, 1) {
                em.observe_fact_at(
                    MonotonicInstant::from_millis(0),
                    &Fact::JobRetried {
                        superseded: j3,
                        replacement: JobId::const_new::<4>(),
                        evidence_event: ev_id,
                        causes: vec![],
                    },
                    None,
                    None,
                );
            }
            prop_assert_eq!(em.signal_log().len(), 9);

            // Durable lazy emitter, direct open, failed lazy open, and capacity-1 durable failure.
            let mut lazy = RunPlanTelemetryEmitter::for_state_dir(Some(&dir), oid.clone(), budget);
            prop_assert!(lazy.signal_log().is_empty());
            lazy.observe_fact_at(
                MonotonicInstant::from_millis(0),
                &Fact::JobInDoubt { job: j1, causes: vec![] },
                None,
                None,
            );
            prop_assert_eq!(lazy.signal_log().len(), 1);
            let contended = RunPlanTelemetryEmitter::open(
                dir.join(BABL_SIGNAL_LOG_FILE_NAME),
                oid.clone(),
                budget,
            );
            let lock_held = matches!(contended, Err(BablSignalLogError::LockHeld));
            prop_assert!(lock_held);
            drop(lazy);
            let opened =
                RunPlanTelemetryEmitter::open(dir.join(BABL_SIGNAL_LOG_FILE_NAME), oid.clone(), budget);
            prop_assert!(opened.is_ok());

            let blocker = dir.join("blocker");
            prop_assert!(fs::write(&blocker, b"x").is_ok());
            let mut bad_lazy =
                RunPlanTelemetryEmitter::for_state_dir(Some(&blocker), oid.clone(), budget);
            bad_lazy.observe_fact_at(
                MonotonicInstant::from_millis(0),
                &Fact::JobInDoubt { job: j1, causes: vec![] },
                None,
                None,
            );
            let bad_lazy_io =
                matches!(bad_lazy.last_persist_error(), Some(BablSignalLogError::Io { .. }));
            prop_assert!(bad_lazy_io);

            if let Ok(flog) = FileSignalLogStore::open_with_capacity(
                dir.join("cap1.jsonl"),
                EventCapacity::const_new::<1>(),
                EventCapacity::const_new::<1>(),
            ) {
                let mut cap_em = RunPlanTelemetryEmitter::from_file_log(flog, oid.clone(), budget);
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
            }

            // Soft-limit persistence helpers (empty, non-empty, error, execution + refusal wiring).
            let soft_path = dir.join("soft.jsonl");
            prop_assert!(persist_soft_limit_crossings(&soft_path, oid.clone(), &[]).is_ok());
            if let Some(c) = SoftLimitCrossing::check(BoundedResourceKind::StoredRefusalsOfJob, 17)
            {
                prop_assert!(persist_soft_limit_crossings(&soft_path, oid.clone(), &[c]).is_ok());
                prop_assert!(
                    persist_soft_limit_crossings(&blocker.join("bad.jsonl"), oid, &[c]).is_err()
                );
            }
            let mut warn_buf = Vec::new();
            observe_refusal_soft_limit_with_log(Some(&dir.join("refusal_sd")), 17, &mut warn_buf);
            prop_assert!(!warn_buf.is_empty());

            let state = ExecutionState::new();
            let mut contexts = ContextStore::<String>::new();
            if let Ok(big_ctx) =
                Context::try_new(vec!["x".repeat(EXPECTED_MAX_CONTEXT_TOTAL_BYTES + 1)])
            {
                let _ = contexts.intern(big_ctx);
            }
            let mut exec_buf = Vec::new();
            observe_execution_soft_limits_with_log(
                Some(&dir.join("exec_sd")),
                state.view(),
                &contexts,
                &mut exec_buf,
            );
            prop_assert!(!exec_buf.is_empty());

            drop(fs::remove_dir_all(&dir));
        }
    }
}
