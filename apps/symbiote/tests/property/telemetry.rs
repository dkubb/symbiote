use std::fs;
use std::sync::atomic::{AtomicU64, Ordering};

use proptest::prelude::*;
use symbiote::{
    CostBudgetMicros, LatencyBudgetMs, TelemetryBudget, TokenBudgetLimit, WorkerTelemetryEvent,
    for_state_dir_telemetry_emitter, observe_execution_soft_limits_with_log,
    observe_refusal_soft_limit_with_log, open_durable_telemetry_emitter,
    persist_soft_limit_crossings, resolve_telemetry_commit_oid, worker_telemetry_to_sample,
};
use symbiote_adapter_llm::{CostMicros, TokenCount, TokenUsage};
use symbiote_context::{Context, ContextStore, EXPECTED_MAX_CONTEXT_TOTAL_BYTES};
use symbiote_kernel::{ExecutionState, Fact, JobId};
use symbiote_runtime::{
    BABL_SIGNAL_LOG_FILE_NAME, BablSignalLogError, BoundedResourceKind, FileSignalLogStore,
    MonotonicInstant, SoftLimitCrossing,
};

static PROP_TMP: AtomicU64 = AtomicU64::new(0);

proptest! {
    #![proptest_config(ProptestConfig::with_cases(8))]

    #[test]
    fn composition_root_telemetry_wiring_persists_and_enforces_single_writer_lock(
        elapsed_ms in 0u64..1_000,
    ) {
        let n = PROP_TMP.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir()
            .join(format!("symbiote-app-telemetry-prop-{}-{n}", std::process::id()));
        drop(fs::remove_dir_all(&dir));
        let Some(oid) = resolve_telemetry_commit_oid(Some(&dir)) else {
            return Err(TestCaseError::fail("expected commit oid"));
        };
        let budget = TelemetryBudget {
            max_latency_ms: LatencyBudgetMs::const_new::<100>(),
            max_total_tokens: TokenBudgetLimit::const_new::<500>(),
            max_cost_micros: CostBudgetMicros::const_new::<250>(),
        };

        if let Ok(usage) = TokenUsage::try_new(
            TokenCount::const_new::<2>(),
            TokenCount::const_new::<0>(),
            TokenCount::const_new::<3>(),
            TokenCount::const_new::<0>(),
        ) {
            let sample = worker_telemetry_to_sample(&WorkerTelemetryEvent {
                job_id: JobId::const_new::<1>(),
                elapsed_ms,
                bytes_observed: 0,
                token_usage: Some(usage),
                cost_micros: Some(CostMicros::const_new::<10>()),
            });
            prop_assert_eq!(sample.elapsed_ms, elapsed_ms);
            prop_assert_eq!(sample.total_tokens, 5);
        }

        let mem = for_state_dir_telemetry_emitter(None, oid.clone(), budget);
        prop_assert!(mem.signal_log().is_empty());

        let mut lazy = for_state_dir_telemetry_emitter(Some(&dir), oid.clone(), budget);
        lazy.observe_fact_at(
            MonotonicInstant::from_millis(0),
            &Fact::JobInDoubt { job: JobId::const_new::<1>(), causes: vec![] },
            None,
            None,
        );
        let log_path = dir.join(BABL_SIGNAL_LOG_FILE_NAME);
        let contended = matches!(
            open_durable_telemetry_emitter(&log_path, oid.clone(), budget),
            Err(BablSignalLogError::LockHeld)
        );
        prop_assert!(contended);
        drop(lazy);
        prop_assert!(open_durable_telemetry_emitter(&log_path, oid.clone(), budget).is_ok());

        let soft_path = dir.join("soft.jsonl");
        prop_assert!(persist_soft_limit_crossings(&soft_path, oid.clone(), &[]).is_ok());
        if let Some(c) = SoftLimitCrossing::check(BoundedResourceKind::StoredRefusalsOfJob, 17) {
            prop_assert!(persist_soft_limit_crossings(&soft_path, oid.clone(), &[c]).is_ok());
            let blocker = dir.join("blocker");
            prop_assert!(fs::write(&blocker, b"x").is_ok());
            prop_assert!(persist_soft_limit_crossings(&blocker.join("x.jsonl"), oid, &[c]).is_err());
        }

        let mut buf = Vec::new();
        let ref_dir = dir.join("ref");
        observe_refusal_soft_limit_with_log(Some(&ref_dir), 17, &mut buf);
        prop_assert!(!buf.is_empty());
        if let Ok(held_ref) = FileSignalLogStore::open(ref_dir.join(BABL_SIGNAL_LOG_FILE_NAME)) {
            let mut held_buf = Vec::new();
            observe_refusal_soft_limit_with_log(Some(&ref_dir), 17, &mut held_buf);
            let held_text = String::from_utf8_lossy(&held_buf);
            prop_assert!(held_text.contains("1 signal not saved to signal log:"));
            drop(held_ref);
        }

        let state = ExecutionState::new();
        let mut contexts = ContextStore::<String>::new();
        if let Ok(big_ctx) =
            Context::try_new(vec!["x".repeat(EXPECTED_MAX_CONTEXT_TOTAL_BYTES + 1)])
        {
            let _ = contexts.intern(big_ctx);
        }
        let exec_dir = dir.join("exec");
        let mut ebuf = Vec::new();
        observe_execution_soft_limits_with_log(Some(&exec_dir), state.view(), &contexts, &mut ebuf);
        prop_assert!(!ebuf.is_empty());
        if let Ok(held_exec) = FileSignalLogStore::open(exec_dir.join(BABL_SIGNAL_LOG_FILE_NAME)) {
            let mut held_ebuf = Vec::new();
            observe_execution_soft_limits_with_log(
                Some(&exec_dir),
                state.view(),
                &contexts,
                &mut held_ebuf,
            );
            let held_exec_text = String::from_utf8_lossy(&held_ebuf);
            prop_assert!(held_exec_text.contains("1 signal not saved to signal log:"));
            drop(held_exec);
        }

        drop(fs::remove_dir_all(&dir));
    }
}

mod open_durable_telemetry_emitter {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(8))]

        #[test]
        fn enforces_single_writer_lock_and_persists_observed_fact(tag in 1u16..1_000) {
            let n = PROP_TMP.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "symbiote-app-open-prop-{}-{tag}-{n}",
                std::process::id()
            ));
            drop(fs::remove_dir_all(&dir));
            let log_path = dir.join(BABL_SIGNAL_LOG_FILE_NAME);
            let budget = TelemetryBudget::default();
            if let Some(oid) = resolve_telemetry_commit_oid(Some(&dir)) {
                let opened = open_durable_telemetry_emitter(&log_path, oid.clone(), budget);
                prop_assert!(opened.is_ok());
                if let Ok(mut em) = opened {
                    prop_assert_eq!(em.budget(), budget);
                    let contended = matches!(
                        open_durable_telemetry_emitter(&log_path, oid, budget),
                        Err(BablSignalLogError::LockHeld)
                    );
                    prop_assert!(contended);
                    em.observe_fact_at(
                        MonotonicInstant::from_millis(0),
                        &Fact::JobInDoubt { job: JobId::const_new::<1>(), causes: vec![] },
                        None,
                        None,
                    );
                    prop_assert_eq!(em.signal_log().len(), 1);
                    drop(em);
                }
                if let Ok(replayed) =
                    symbiote_runtime::FileSignalLogStore::load_readonly(&log_path)
                {
                    prop_assert_eq!(replayed.len(), 1);
                }
            }
            drop(fs::remove_dir_all(&dir));
        }
    }
}

mod persist_soft_limit_crossings {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(8))]

        #[test]
        fn noops_on_empty_and_persists_non_empty_crossings(tag in 1u16..1_000) {
            let n = PROP_TMP.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "symbiote-app-soft-prop-{}-{tag}-{n}",
                std::process::id()
            ));
            drop(fs::remove_dir_all(&dir));
            let soft_path = dir.join("soft.jsonl");
            if let (Some(oid), Some(c)) = (
                resolve_telemetry_commit_oid(Some(&dir)),
                SoftLimitCrossing::check(BoundedResourceKind::StoredRefusalsOfJob, 17),
            ) {
                prop_assert_eq!(persist_soft_limit_crossings(&soft_path, oid.clone(), &[]), Ok(()));
                prop_assert!(!soft_path.exists());
                prop_assert_eq!(
                    persist_soft_limit_crossings(&soft_path, oid.clone(), &[c]),
                    Ok(())
                );
                if let Ok(replayed) =
                    symbiote_runtime::FileSignalLogStore::load_readonly(&soft_path)
                {
                    prop_assert_eq!(replayed.len(), 1);
                }
                let blocker = dir.join("blocker");
                prop_assert!(fs::write(&blocker, b"x").is_ok());
                prop_assert!(
                    persist_soft_limit_crossings(&blocker.join("x.jsonl"), oid, &[c]).is_err()
                );
            }
            drop(fs::remove_dir_all(&dir));
        }
    }
}
