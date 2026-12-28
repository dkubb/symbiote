use std::fs;
use std::sync::atomic::{AtomicU64, Ordering};

use symbiote::{
    CostBudgetMicros, LatencyBudgetMs, TelemetryBudget, TokenBudgetLimit, WorkerTelemetryEvent,
    for_state_dir_telemetry_emitter, observe_execution_soft_limits_with_log,
    observe_refusal_soft_limit_with_log, open_durable_telemetry_emitter,
    persist_soft_limit_crossings, resolve_telemetry_commit_oid, worker_telemetry_to_sample,
};
use symbiote_adapter_llm::{CostMicros, TokenCount, TokenUsage};
use symbiote_babl::{ClaimStatus, SignalSource};
use symbiote_context::{Context, ContextStore, EXPECTED_MAX_CONTEXT_TOTAL_BYTES};
use symbiote_kernel::{ExecutionState, Fact, JobId};
use symbiote_runtime::{
    BABL_SIGNAL_LOG_FILE_NAME, BablSignalLogError, BoundedResourceKind, FileSignalLogStore,
    MonotonicInstant, SoftLimitCrossing,
};

static UNIT_TMP: AtomicU64 = AtomicU64::new(0);

fn fresh_dir(label: &str) -> std::path::PathBuf {
    let n = UNIT_TMP.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir()
        .join(format!("symbiote-app-telemetry-unit-{label}-{}-{n}", std::process::id()));
    drop(fs::remove_dir_all(&dir));
    dir
}

fn tight_budget() -> TelemetryBudget {
    TelemetryBudget {
        max_latency_ms: LatencyBudgetMs::const_new::<100>(),
        max_total_tokens: TokenBudgetLimit::const_new::<500>(),
        max_cost_micros: CostBudgetMicros::const_new::<250>(),
    }
}

#[test]
fn wires_durable_file_signal_log_store_and_soft_limit_helpers() {
    let dir = fresh_dir("wiring");
    let Some(oid) = resolve_telemetry_commit_oid(Some(&dir)) else {
        assert!(resolve_telemetry_commit_oid(None).is_some());
        return;
    };

    if let Ok(usage) = TokenUsage::try_new(
        TokenCount::const_new::<10>(),
        TokenCount::const_new::<0>(),
        TokenCount::const_new::<5>(),
        TokenCount::const_new::<0>(),
    ) {
        let sample = worker_telemetry_to_sample(&WorkerTelemetryEvent {
            job_id: JobId::const_new::<1>(),
            elapsed_ms: 42,
            bytes_observed: 7,
            token_usage: Some(usage),
            cost_micros: Some(CostMicros::const_new::<99>()),
        });
        assert_eq!(sample.elapsed_ms, 42);
        assert_eq!(sample.total_tokens, 15);
        assert_eq!(sample.cost_micros, 99);
    }

    let mem = for_state_dir_telemetry_emitter(None, oid.clone(), tight_budget());
    assert!(mem.signal_log().is_empty());

    let mut lazy = for_state_dir_telemetry_emitter(Some(&dir), oid.clone(), tight_budget());
    lazy.observe_fact_at(
        MonotonicInstant::from_millis(0),
        &Fact::JobInDoubt { job: JobId::const_new::<1>(), causes: vec![] },
        None,
        None,
    );
    assert_eq!(lazy.last_persist_error(), None);
    let log_path = dir.join(BABL_SIGNAL_LOG_FILE_NAME);
    assert!(matches!(
        open_durable_telemetry_emitter(&log_path, oid.clone(), tight_budget()),
        Err(BablSignalLogError::LockHeld)
    ));
    drop(lazy);

    let reopened = open_durable_telemetry_emitter(&log_path, oid.clone(), tight_budget());
    assert!(reopened.is_ok());
    drop(reopened);

    let soft_path = dir.join("soft.jsonl");
    assert!(persist_soft_limit_crossings(&soft_path, oid.clone(), &[]).is_ok());
    assert!(!soft_path.exists());
    if let Some(c) = SoftLimitCrossing::check(BoundedResourceKind::StoredRefusalsOfJob, 17) {
        assert!(persist_soft_limit_crossings(&soft_path, oid.clone(), &[c]).is_ok());
        assert!(soft_path.is_file());
        let blocker = dir.join("blocker");
        assert!(fs::write(&blocker, b"x").is_ok());
        assert!(persist_soft_limit_crossings(&blocker.join("x.jsonl"), oid, &[c]).is_err());
    }

    let refusal_dir = dir.join("refusals");
    let mut warn_buf = Vec::new();
    observe_refusal_soft_limit_with_log(Some(&refusal_dir), 17, &mut warn_buf);
    assert_ne!(warn_buf, Vec::<u8>::new());
    assert!(refusal_dir.join(BABL_SIGNAL_LOG_FILE_NAME).is_file());

    // Held lock on refusal soft-limit log emits an unsaved-signals warning to warning_sink.
    if let Ok(held_refusal_lock) =
        FileSignalLogStore::open(refusal_dir.join(BABL_SIGNAL_LOG_FILE_NAME))
    {
        let mut held_warn_buf = Vec::new();
        observe_refusal_soft_limit_with_log(Some(&refusal_dir), 17, &mut held_warn_buf);
        let held_text = String::from_utf8_lossy(&held_warn_buf);
        assert!(held_text.contains("1 signal not saved to signal log:"));
        assert!(held_text.contains("lock is held by another writer"));
        drop(held_refusal_lock);
    }

    let exec_dir = dir.join("exec");
    let state = ExecutionState::new();
    let mut contexts = ContextStore::<String>::new();
    if let Ok(big_ctx) = Context::try_new(vec!["x".repeat(EXPECTED_MAX_CONTEXT_TOTAL_BYTES + 1)]) {
        let _ = contexts.intern(big_ctx);
    }
    let mut exec_buf = Vec::new();
    observe_execution_soft_limits_with_log(Some(&exec_dir), state.view(), &contexts, &mut exec_buf);
    assert_ne!(exec_buf, Vec::<u8>::new());
    if let Ok(log) = FileSignalLogStore::load_readonly(exec_dir.join(BABL_SIGNAL_LOG_FILE_NAME)) {
        assert_eq!(log.len(), 1);
        assert_eq!(log.accepted()[0].payload().source(), SignalSource::SoftLimit);
        assert_eq!(log.accepted()[0].payload().status(), ClaimStatus::Observed);
    }
    // Held lock on execution soft-limit log emits an unsaved-signals warning to warning_sink.
    if let Ok(held_exec_lock) = FileSignalLogStore::open(exec_dir.join(BABL_SIGNAL_LOG_FILE_NAME)) {
        let mut held_exec_buf = Vec::new();
        observe_execution_soft_limits_with_log(
            Some(&exec_dir),
            state.view(),
            &contexts,
            &mut held_exec_buf,
        );
        let held_exec_text = String::from_utf8_lossy(&held_exec_buf);
        assert!(held_exec_text.contains("1 signal not saved to signal log:"));
        assert!(held_exec_text.contains("lock is held by another writer"));
        drop(held_exec_lock);
    }

    drop(fs::remove_dir_all(&dir));
}

mod open_durable_telemetry_emitter {
    use super::*;

    #[test]
    fn opens_and_enforces_exclusive_lock_with_budget() {
        let dir = fresh_dir("rti-open");
        let log_path = dir.join(BABL_SIGNAL_LOG_FILE_NAME);
        if let Some(oid) = resolve_telemetry_commit_oid(Some(&dir)) {
            let opened = open_durable_telemetry_emitter(&log_path, oid.clone(), tight_budget());
            assert!(opened.is_ok());
            if let Ok(mut em) = opened {
                assert_eq!(em.budget(), tight_budget());
                assert!(matches!(
                    open_durable_telemetry_emitter(&log_path, oid.clone(), tight_budget()),
                    Err(BablSignalLogError::LockHeld)
                ));
                em.observe_fact_at(
                    MonotonicInstant::from_millis(0),
                    &Fact::JobInDoubt { job: JobId::const_new::<1>(), causes: vec![] },
                    None,
                    None,
                );
                assert_eq!(em.signal_log().len(), 1);
                drop(em);
            }
            if let Ok(replayed) = FileSignalLogStore::load_readonly(&log_path) {
                assert_eq!(replayed.len(), 1);
            }
        }
        drop(fs::remove_dir_all(&dir));
    }
}

mod persist_soft_limit_crossings {
    use super::*;

    #[test]
    fn skips_empty_persists_non_empty_and_propagates_open_error() {
        let dir = fresh_dir("rti-soft");
        let soft_path = dir.join("soft.jsonl");
        if let (Some(oid), Some(c)) = (
            resolve_telemetry_commit_oid(Some(&dir)),
            SoftLimitCrossing::check(BoundedResourceKind::StoredRefusalsOfJob, 17),
        ) {
            assert_eq!(persist_soft_limit_crossings(&soft_path, oid.clone(), &[]), Ok(()));
            assert!(!soft_path.exists());
            assert_eq!(persist_soft_limit_crossings(&soft_path, oid.clone(), &[c]), Ok(()));
            if let Ok(replayed) = FileSignalLogStore::load_readonly(&soft_path) {
                assert_eq!(replayed.len(), 1);
            }
            let blocker = dir.join("blocker");
            assert!(fs::write(&blocker, b"x").is_ok());
            assert!(persist_soft_limit_crossings(&blocker.join("x.jsonl"), oid, &[c]).is_err());
        }
        drop(fs::remove_dir_all(&dir));
    }
}
