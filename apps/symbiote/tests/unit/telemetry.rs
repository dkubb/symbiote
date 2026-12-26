use core::num::NonZeroU32;
use core::str::FromStr as _;
use core::time::Duration;
use std::fs;
use std::sync::atomic::{AtomicU64, Ordering};

use symbiote_adapter_cli::{CliFailureClass, CliFailureDiagnostic, WorkerProgressTelemetry};
use symbiote_adapter_llm::{CostMicros, TokenCount, TokenUsage};
use symbiote_babl::{
    CausalParents, ClaimStatus, CrateName, FormatVersion as BablFormatVersion, PreventionLayer,
    RequirementTag, SignalSource, WorkStratum,
};
use symbiote_context::{Context, ContextId, ContextStore, EXPECTED_MAX_CONTEXT_TOTAL_BYTES};
use symbiote_event_log::EventCapacity;
use symbiote_kernel::{
    ExecutionState, Fact, FailureKind, JobId, RetrySafetyEvidence, RetryWitnessId,
};
use symbiote_petri::GuardTag;
use symbiote_runtime::{
    BABL_SIGNAL_LOG_FILE_NAME, BablSignalLogError, BoundedResourceKind, FileSignalLogStore,
    ManualClock, MonotonicInstant, SoftLimitCrossing, resolve_commit_oid,
};

use super::{
    CostBudgetMicros, DEFAULT_MAX_COST_MICROS, DEFAULT_MAX_LATENCY_MS, DEFAULT_MAX_TOTAL_TOKENS,
    LatencyBudgetMs, OperationalSignalKind, RunPlanTelemetryEmitter, TelemetryBudget,
    TokenBudgetLimit, build_operational_signal_event, is_provider_parse_rejection,
    observe_execution_soft_limits_with_log, observe_refusal_soft_limit_with_log,
    operational_signal_stratum, operational_signal_subgraph, operational_signal_subgraph_spec,
    operational_signal_target_layer, persist_soft_limit_crossings, resolve_telemetry_commit_oid,
    sanitize_signal_summary,
};
use crate::plan_runner::WorkerTelemetryEvent;

static TELEMETRY_UNIT_TMP: AtomicU64 = AtomicU64::new(0);

fn fresh_dir(label: &str) -> std::path::PathBuf {
    let n = TELEMETRY_UNIT_TMP.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir()
        .join(format!("symbiote-telemetry-unit-{label}-{}-{n}", std::process::id()));
    drop(fs::remove_dir_all(&dir));
    dir
}

fn tight_budget() -> TelemetryBudget {
    TelemetryBudget {
        max_latency_ms: LatencyBudgetMs::const_new::<100>(),
        max_total_tokens: TokenBudgetLimit::const_new::<500>(),
        max_cost_micros: CostBudgetMicros::const_new::<1_000>(),
    }
}

mod domains_and_helpers {
    use super::*;

    #[test]
    fn validates_budget_domains_closed_set_and_subgraph_mappings() {
        let def = TelemetryBudget::default();
        assert_eq!(def.max_latency_ms.as_u32(), DEFAULT_MAX_LATENCY_MS);
        assert_eq!(def.max_latency_ms.as_u64(), u64::from(DEFAULT_MAX_LATENCY_MS));
        assert_eq!(def.max_total_tokens.as_u32(), DEFAULT_MAX_TOTAL_TOKENS);
        assert_eq!(def.max_total_tokens.as_u64(), u64::from(DEFAULT_MAX_TOTAL_TOKENS));
        assert_eq!(def.max_cost_micros.as_u32(), DEFAULT_MAX_COST_MICROS);
        assert_eq!(def.max_cost_micros.as_u64(), u64::from(DEFAULT_MAX_COST_MICROS));

        if let (Some(nl), Some(nt), Some(nc)) =
            (NonZeroU32::new(100), NonZeroU32::new(500), NonZeroU32::new(1_000))
            && let (Ok(l), Ok(t), Ok(c)) = (
                LatencyBudgetMs::try_new(nl),
                TokenBudgetLimit::try_new(nt),
                CostBudgetMicros::try_new(nc),
            )
        {
            assert_eq!(l.to_string(), "100");
            assert_eq!(t.to_string(), "500");
            assert_eq!(c.to_string(), "1000");
            assert_eq!(LatencyBudgetMs::from_str("100").ok(), Some(l));
            assert_eq!(TokenBudgetLimit::from_str("500").ok(), Some(t));
            assert_eq!(CostBudgetMicros::from_str("1000").ok(), Some(c));
            assert!(LatencyBudgetMs::from_str("0").is_err());
            assert!(TokenBudgetLimit::from_str("0").is_err());
            assert!(CostBudgetMicros::from_str("0").is_err());
            assert_eq!(serde_json::from_str::<LatencyBudgetMs>("100").ok(), Some(l));
            assert_eq!(serde_json::from_str::<TokenBudgetLimit>("500").ok(), Some(t));
            assert_eq!(serde_json::from_str::<CostBudgetMicros>("1000").ok(), Some(c));
            assert!(serde_json::to_string(&l).is_ok());
            assert!(serde_json::to_string(&t).is_ok());
            assert!(serde_json::to_string(&c).is_ok());
            assert!(l < def.max_latency_ms);
            assert!(t < def.max_total_tokens);
            assert!(c < def.max_cost_micros);
        }
        assert!(NonZeroU32::new(86_400_001).is_some_and(|n| LatencyBudgetMs::try_new(n).is_err()));
        assert!(
            NonZeroU32::new(100_000_001).is_some_and(|n| TokenBudgetLimit::try_new(n).is_err())
        );
        assert!(
            NonZeroU32::new(1_000_000_001).is_some_and(|n| CostBudgetMicros::try_new(n).is_err())
        );
        assert!(serde_json::from_str::<LatencyBudgetMs>("0").is_err());
        assert!(serde_json::from_str::<TokenBudgetLimit>("0").is_err());
        assert!(serde_json::from_str::<CostBudgetMicros>("0").is_err());
    }

    #[test]
    fn maps_operational_signal_kinds_parse_rejection_and_summary_sanitization() {
        assert_eq!(
            OperationalSignalKind::members(),
            &[
                OperationalSignalKind::LatencyExcursion,
                OperationalSignalKind::TokenCostExcursion,
                OperationalSignalKind::ProviderParseRejection,
                OperationalSignalKind::RetryOrInDoubt,
            ]
        );
        for &kind in OperationalSignalKind::members() {
            assert_eq!(OperationalSignalKind::parse(kind.as_str()), Ok(kind));
            let (raw_c, raw_t) = operational_signal_subgraph_spec(kind);
            let (crates, tags) = operational_signal_subgraph(kind);
            assert_eq!(crates.len(), raw_c.len());
            assert_eq!(tags.len(), raw_t.len());
            if let Some(oid) = resolve_telemetry_commit_oid(None) {
                let ev = build_operational_signal_event(kind, "ok", oid, CausalParents::empty());
                assert!(ev.is_some());
                if let Some(event) = ev {
                    assert_eq!(event.format_version(), BablFormatVersion::V1);
                    assert_eq!(event.source(), SignalSource::RunPlanTelemetry);
                    assert_eq!(event.status(), ClaimStatus::Observed);
                    assert_eq!(event.stratum(), operational_signal_stratum(kind));
                }
            }
        }
        assert_eq!(
            operational_signal_target_layer(OperationalSignalKind::ProviderParseRejection),
            PreventionLayer::BoundaryProof
        );
        assert_eq!(
            operational_signal_target_layer(OperationalSignalKind::LatencyExcursion),
            PreventionLayer::Evaluation
        );
        assert_eq!(
            operational_signal_stratum(OperationalSignalKind::LatencyExcursion),
            WorkStratum::L1
        );
        assert_eq!(
            operational_signal_stratum(OperationalSignalKind::RetryOrInDoubt),
            WorkStratum::L2
        );

        // Provider parse rejection classification.
        for &class in CliFailureClass::members() {
            let expected = matches!(
                class,
                CliFailureClass::EmptyOutput
                    | CliFailureClass::MalformedOutput
                    | CliFailureClass::MissingAssistantText
                    | CliFailureClass::ValidationRejected
            );
            assert_eq!(is_provider_parse_rejection(class), expected);
        }

        // Summary sanitization handles control chars, over-512 truncation, and blank fallback.
        let clean = sanitize_signal_summary("line1\n\tline2", "fallback");
        assert_eq!(clean.as_ref().map(symbiote_babl::SignalSummary::as_str), Some("line1  line2"));
        let long_raw = "a".repeat(600);
        let truncated = sanitize_signal_summary(&long_raw, "fallback");
        assert_eq!(truncated.as_ref().map(|s| s.as_str().len()), Some(512));
        let blank = sanitize_signal_summary(" \n\t ", "fallback");
        assert_eq!(blank.as_ref().map(symbiote_babl::SignalSummary::as_str), Some("fallback"));
    }
}

mod run_plan_telemetry_emitter {
    use super::*;

    #[test]
    fn records_latency_token_cost_parse_rejection_and_retry_in_doubt_in_memory() {
        let Some(oid) = resolve_commit_oid(Some("0123456789abcdef0123456789abcdef01234567")) else {
            assert!(resolve_commit_oid(None).is_some());
            return;
        };
        let clock = ManualClock::new();
        let mut emitter = RunPlanTelemetryEmitter::in_memory(oid, tight_budget());
        assert_eq!(emitter.budget(), tight_budget());
        assert_eq!(emitter.last_persist_error(), None);
        assert!(emitter.signal_log().is_empty());

        let j1 = JobId::const_new::<1>();
        let j2 = JobId::const_new::<2>();

        // 1. Within-budget telemetry emits nothing.
        emitter.observe_worker_telemetry(&WorkerTelemetryEvent {
            job_id: j1,
            elapsed_ms: 50,
            bytes_observed: 10,
            token_usage: None,
            cost_micros: None,
        });
        assert!(emitter.signal_log().is_empty());

        // 2. Clock-driven latency excursion on JobSucceeded + JobCancelled + non-triggering JobRunning.
        emitter.observe_fact_with_clock(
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
        emitter.observe_fact_with_clock(
            &clock,
            &Fact::JobRunning { job: j1, causes: vec![] },
            None,
            None,
        );
        let _ = clock.advance(Duration::from_millis(250));
        emitter.observe_fact_with_clock(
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
        emitter.observe_fact_at(
            MonotonicInstant::from_millis(500),
            &Fact::JobCancelled { job: j2, causes: vec![] },
            None,
            Some(WorkerProgressTelemetry {
                job_id: j2,
                elapsed_ms: 150,
                idle_ms: 0,
                bytes_observed: 20,
            }),
        );
        assert_eq!(emitter.signal_log().len(), 2);

        // 3. Token and cost excursions.
        if let Ok(usage) = TokenUsage::try_new(
            TokenCount::const_new::<400>(),
            TokenCount::const_new::<0>(),
            TokenCount::const_new::<200>(),
            TokenCount::const_new::<0>(),
        ) {
            emitter.observe_worker_telemetry(&WorkerTelemetryEvent {
                job_id: j1,
                elapsed_ms: 10,
                bytes_observed: 0,
                token_usage: Some(usage),
                cost_micros: None,
            });
        }
        emitter.observe_worker_telemetry(&WorkerTelemetryEvent {
            job_id: j1,
            elapsed_ms: 10,
            bytes_observed: 0,
            token_usage: None,
            cost_micros: Some(CostMicros::const_new::<2_500>()),
        });
        assert_eq!(emitter.signal_log().len(), 4);
    }

    #[test]
    fn records_parse_rejections_and_retry_or_in_doubt_episodes_in_memory() {
        let Some(oid) = resolve_commit_oid(Some("0123456789abcdef0123456789abcdef01234567")) else {
            assert!(resolve_commit_oid(None).is_some());
            return;
        };
        let mut emitter = RunPlanTelemetryEmitter::in_memory(oid, tight_budget());
        let j2 = JobId::const_new::<2>();
        let j3 = JobId::const_new::<3>();
        let j4 = JobId::const_new::<4>();

        // Provider parse rejections (with diagnostic + fallback ValidationRejected) and non-parse failure.
        if let (Ok(parse_diag), Ok(non_parse_diag)) = (
            CliFailureDiagnostic::try_new(CliFailureClass::MalformedOutput, None, None),
            CliFailureDiagnostic::try_new(CliFailureClass::TimedOut, None, None),
        ) {
            emitter.observe_fact_at(
                MonotonicInstant::from_millis(10),
                &Fact::JobFailed {
                    job: j2,
                    reason: FailureKind::ValidationRejected,
                    causes: vec![],
                },
                Some(&parse_diag),
                None,
            );
            emitter.observe_fact_at(
                MonotonicInstant::from_millis(10),
                &Fact::JobFailed { job: j2, reason: FailureKind::TimedOut, causes: vec![] },
                Some(&non_parse_diag),
                None,
            );
        }
        emitter.observe_fact_at(
            MonotonicInstant::from_millis(10),
            &Fact::JobFailed { job: j3, reason: FailureKind::ValidationRejected, causes: vec![] },
            None,
            None,
        );
        emitter.observe_fact_at(
            MonotonicInstant::from_millis(10),
            &Fact::JobFailed { job: j3, reason: FailureKind::TimedOut, causes: vec![] },
            None,
            None,
        );
        assert_eq!(emitter.signal_log().len(), 2);

        // Retry and InDoubt episodes.
        emitter.observe_fact_at(
            MonotonicInstant::from_millis(10),
            &Fact::JobInDoubt { job: j3, causes: vec![] },
            None,
            None,
        );
        emitter.observe_fact_at(
            MonotonicInstant::from_millis(10),
            &Fact::RetryEvidenceRecorded {
                job: j3,
                evidence: RetrySafetyEvidence::typed_semantics(RetryWitnessId::from(j3)),
                causes: vec![],
            },
            None,
            None,
        );
        if let Ok(ev_id) = symbiote_event_log::EventId::try_new(1, 1) {
            emitter.observe_fact_at(
                MonotonicInstant::from_millis(10),
                &Fact::JobRetried {
                    superseded: j3,
                    replacement: j4,
                    evidence_event: ev_id,
                    causes: vec![],
                },
                None,
                None,
            );
        }
        assert_eq!(emitter.signal_log().len(), 5);
        if let (Ok(app_crate), Ok(tag)) =
            (CrateName::try_new("symbiote".to_owned()), RequirementTag::parse("@BABL-10"))
        {
            assert_eq!(emitter.signal_log().events_for_crate(&app_crate).count(), 5);
            assert_eq!(emitter.signal_log().events_for_tag(&tag).count(), 5);
        }
    }

    #[test]
    fn persists_lazily_and_handles_durable_open_and_capacity_errors() {
        let dir = fresh_dir("durable");
        let Some(oid) = resolve_commit_oid(Some("0123456789abcdef0123456789abcdef01234567")) else {
            assert!(resolve_commit_oid(None).is_some());
            return;
        };

        // 1. for_state_dir(None) stays in-memory.
        let mem = RunPlanTelemetryEmitter::for_state_dir(None, oid.clone(), tight_budget());
        assert!(mem.signal_log().is_empty());

        // 2. for_state_dir(Some) stays lazy until first observation, then persists JSONL.
        let mut lazy =
            RunPlanTelemetryEmitter::for_state_dir(Some(&dir), oid.clone(), tight_budget());
        assert!(lazy.signal_log().is_empty());
        assert!(!dir.join(BABL_SIGNAL_LOG_FILE_NAME).exists());
        lazy.observe_fact_at(
            MonotonicInstant::from_millis(0),
            &Fact::JobInDoubt { job: JobId::const_new::<1>(), causes: vec![] },
            None,
            None,
        );
        assert_eq!(lazy.last_persist_error(), None);
        assert_eq!(lazy.signal_log().len(), 1);
        assert!(dir.join(BABL_SIGNAL_LOG_FILE_NAME).is_file());

        // 3. Concurrent writer fails closed with LockHeld until `lazy` drops; then open replays and continues.
        let contended = RunPlanTelemetryEmitter::open(
            dir.join(BABL_SIGNAL_LOG_FILE_NAME),
            oid.clone(),
            tight_budget(),
        );
        assert!(matches!(contended, Err(BablSignalLogError::LockHeld)));
        drop(lazy);

        let reopened = RunPlanTelemetryEmitter::open(
            dir.join(BABL_SIGNAL_LOG_FILE_NAME),
            oid.clone(),
            tight_budget(),
        );
        assert!(reopened.is_ok());
        if let Ok(mut em) = reopened {
            em.observe_fact_at(
                MonotonicInstant::from_millis(0),
                &Fact::JobInDoubt { job: JobId::const_new::<2>(), causes: vec![] },
                None,
                None,
            );
            assert_eq!(em.signal_log().len(), 2);
            assert_eq!(em.signal_log().accepted()[1].depth().as_u16(), 1);
        }

        // 4. LazyDurable open failure captures error and falls back to in-memory log.
        let blocker = dir.join("blocker_file");
        assert!(fs::write(&blocker, b"x").is_ok());
        let mut bad_lazy =
            RunPlanTelemetryEmitter::for_state_dir(Some(&blocker), oid.clone(), tight_budget());
        bad_lazy.observe_fact_at(
            MonotonicInstant::from_millis(0),
            &Fact::JobInDoubt { job: JobId::const_new::<1>(), causes: vec![] },
            None,
            None,
        );
        assert!(matches!(bad_lazy.last_persist_error(), Some(BablSignalLogError::Io { .. })));
        assert_eq!(bad_lazy.signal_log().len(), 1);

        // 5. Capacity-1 durable FileSignalLogStore captures CausalAdmission on 2nd event.
        let cap_path = dir.join("cap1.jsonl");
        if let Ok(flog) = FileSignalLogStore::open_with_capacity(
            &cap_path,
            EventCapacity::const_new::<1>(),
            EventCapacity::const_new::<1>(),
        ) {
            let mut em = RunPlanTelemetryEmitter::from_file_log(flog, oid, tight_budget());
            em.observe_fact_at(
                MonotonicInstant::from_millis(0),
                &Fact::JobInDoubt { job: JobId::const_new::<1>(), causes: vec![] },
                None,
                None,
            );
            em.observe_fact_at(
                MonotonicInstant::from_millis(0),
                &Fact::JobInDoubt { job: JobId::const_new::<2>(), causes: vec![] },
                None,
                None,
            );
            assert!(matches!(
                em.last_persist_error(),
                Some(BablSignalLogError::CausalAdmission { .. })
            ));
        }

        drop(fs::remove_dir_all(&dir));
    }
}

mod soft_limit_wiring {
    use super::*;

    #[test]
    fn persists_soft_limit_crossings_when_state_dir_present_and_skips_when_empty() {
        let dir = fresh_dir("soft");
        let Some(oid) = resolve_telemetry_commit_oid(Some(&dir)) else {
            assert!(resolve_telemetry_commit_oid(None).is_some());
            return;
        };
        let log_path = dir.join(BABL_SIGNAL_LOG_FILE_NAME);
        assert!(persist_soft_limit_crossings(&log_path, oid.clone(), &[]).is_ok());
        assert!(!log_path.exists());

        if let Some(c) = SoftLimitCrossing::check(BoundedResourceKind::StoredRefusalsOfJob, 17) {
            assert!(persist_soft_limit_crossings(&log_path, oid.clone(), &[c]).is_ok());
            assert!(log_path.is_file());
            let blocker = dir.join("blocker");
            assert!(fs::write(&blocker, b"x").is_ok());
            assert!(persist_soft_limit_crossings(&blocker.join("x.jsonl"), oid, &[c]).is_err());
        }

        // observe_refusal_soft_limit_with_log with Some(state_dir) persists crossing + warns.
        let refusal_dir = dir.join("refusals");
        let mut warn_buf = Vec::new();
        observe_refusal_soft_limit_with_log(Some(&refusal_dir), 17, &mut warn_buf);
        assert_ne!(warn_buf.len(), 0);
        assert!(refusal_dir.join(BABL_SIGNAL_LOG_FILE_NAME).is_file());

        // observe_execution_soft_limits_with_log with Some(state_dir) persists crossing + warns.
        let exec_dir = dir.join("exec");
        let state = ExecutionState::new();
        let mut contexts = ContextStore::<String>::new();
        if let Ok(big_ctx) =
            Context::try_new(vec!["x".repeat(EXPECTED_MAX_CONTEXT_TOTAL_BYTES + 1)])
        {
            let _ = contexts.intern(big_ctx);
        }
        let mut exec_buf = Vec::new();
        observe_execution_soft_limits_with_log(
            Some(&exec_dir),
            state.view(),
            &contexts,
            &mut exec_buf,
        );
        assert_ne!(exec_buf.len(), 0);
        let replayed = FileSignalLogStore::load_readonly(exec_dir.join(BABL_SIGNAL_LOG_FILE_NAME));
        assert!(replayed.is_ok());
        if let Ok(log) = replayed {
            assert_eq!(log.len(), 1);
            assert_eq!(log.accepted()[0].payload().source(), SignalSource::SoftLimit);
            assert_eq!(log.accepted()[0].payload().status(), ClaimStatus::Observed);
        }

        drop(fs::remove_dir_all(&dir));
    }
}
