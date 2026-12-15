use core::str::FromStr;

use proptest::prelude::*;
use symbiote_atlas::InMemoryPatternCatalog;
use symbiote_context::Context;
use symbiote_kernel::{CapabilityId, JobId, SessionId};
use symbiote_petri::GuardTag;
use symbiote_runtime::{Coordinator, DeterministicEnv, SessionPersistence};
use symbiote_scheduler::{Capacity, CausalFifoRanker, SchedulerPolicy};

use super::{ReconcileResolution, is_reconcilable_phase, reconcile_session_jobs};
use crate::cli::{OutputFormat, ReconcileEvidence, ReconcileOptions, ReconcileTarget};
use crate::status::{StatusDisposition, inspect_session_status};

mod reconcile_session_jobs {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(10))]

        #[test]
        fn reconciles_any_evidence_target_and_cancel_state_cleanly(
            evidence_raw in "[a-z][a-z0-9 _-]{0,24}",
            target_kind in 0u8..3,
            cancel_j2 in any::<bool>(),
            mark_j2_in_doubt in any::<bool>(),
            mark_j3_in_doubt in any::<bool>(),
        ) {
            let Ok(evidence) = ReconcileEvidence::from_str(&evidence_raw) else {
                return Err(TestCaseError::fail("invalid ReconcileEvidence"));
            };
            let Ok(tmp) = super::super::tests::TempReconcileDir::new("prop-reconcile") else {
                return Err(TestCaseError::fail("failed to create TempReconcileDir"));
            };
            let Some(state_dir) = tmp.state_dir() else {
                return Err(TestCaseError::fail("failed to build StateDirPath"));
            };
            let Some(wf) = super::super::tests::two_parallel_workflow() else {
                return Err(TestCaseError::fail("failed to build two_parallel_workflow"));
            };
            let Ok(persistence) = SessionPersistence::open(state_dir.as_str()) else {
                return Err(TestCaseError::fail("failed to open SessionPersistence"));
            };
            let Ok((store, ctx_log, ctxs)) = persistence.open_session_logs::<String>() else {
                return Err(TestCaseError::fail("failed to open session logs"));
            };
            let Ok(init_ctx) = Context::try_new(vec!["root".to_owned()]) else {
                return Err(TestCaseError::fail("failed to build initial Context"));
            };

            let tag = GuardTag::const_new::<1>();
            let j1 = JobId::const_new::<1>();
            let j2 = JobId::const_new::<2>();
            let j3 = JobId::const_new::<3>();
            let mut coord = Coordinator::with_context_sink(
                store,
                InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                super::super::tests::ScriptedWorker::default(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                ctxs,
                ctx_log,
            );
            prop_assert!(
                coord.start_session(SessionId::const_new::<1>(), wf, init_ctx, tag).is_ok()
            );
            prop_assert!(coord.tick().is_ok());
            prop_assert!(coord.tick().is_ok());
            coord
                .worker_mut()
                .reports
                .push_back(symbiote_runtime::WorkerReport::Started { job: j1 });
            coord.worker_mut().reports.push_back(
                symbiote_runtime::WorkerReport::Succeeded {
                    job: j1,
                    outcome: tag,
                    context_delta: vec!["forked".to_owned()],
                    expansion: None,
                },
            );
            for _ in 0..6 {
                prop_assert!(coord.tick().is_ok());
            }
            if cancel_j2 {
                prop_assert!(coord.request_cancel(j2).is_ok());
            }
            if mark_j2_in_doubt {
                prop_assert!(coord.mark_in_doubt(j2).is_ok());
            }
            if mark_j3_in_doubt {
                prop_assert!(coord.mark_in_doubt(j3).is_ok());
            }
            drop(coord);

            let target = match target_kind {
                0 => ReconcileTarget::Job(j2),
                1 => ReconcileTarget::Job(j3),
                _ => ReconcileTarget::All,
            };
            let Ok(summary) = reconcile_session_jobs(&ReconcileOptions {
                state_dir: state_dir.clone(),
                target,
                evidence,
                format: OutputFormat::Json,
            }) else {
                return Err(TestCaseError::fail("reconcile_session_jobs failed"));
            };
            let expected_ids: Vec<JobId> = match target {
                ReconcileTarget::Job(id) => vec![id],
                ReconcileTarget::All => vec![j2, j3],
            };
            let expected_remaining_ids: Vec<JobId> = match target {
                ReconcileTarget::Job(id) if id == j2 => vec![j3],
                ReconcileTarget::Job(_) => vec![j2],
                ReconcileTarget::All => Vec::new(),
            };
            let expected_count = expected_ids.len();
            let expected_remaining = expected_remaining_ids.len();
            let expected_disposition = if expected_remaining > 0 {
                StatusDisposition::InDoubt
            } else {
                StatusDisposition::Active
            };
            let actual_ids: Vec<JobId> =
                summary.reconciled_jobs.iter().map(|entry| entry.original_job).collect();
            prop_assert_eq!(actual_ids, expected_ids);
            prop_assert_eq!(summary.reconciled_jobs.len(), expected_count);
            prop_assert_eq!(summary.remaining_in_doubt.into_inner(), expected_remaining);
            prop_assert_eq!(summary.disposition, expected_disposition);
            for entry in summary.reconciled_jobs.as_slice() {
                if entry.original_job == j2 && cancel_j2 {
                    let is_cancelled = matches!(
                        entry.resolution,
                        ReconcileResolution::Cancelled { .. }
                    );
                    prop_assert!(is_cancelled);
                } else {
                    let is_retried = matches!(
                        entry.resolution,
                        ReconcileResolution::Retried { .. }
                    );
                    prop_assert!(is_retried);
                }
            }
            let Ok(post) = inspect_session_status(&state_dir) else {
                return Err(TestCaseError::fail("post-reconcile inspect_session_status failed"));
            };
            let actual_remaining_ids: Vec<JobId> = post
                .jobs
                .iter()
                .filter(|j| is_reconcilable_phase(j.phase))
                .map(|j| j.job_id)
                .collect();
            prop_assert_eq!(actual_remaining_ids, expected_remaining_ids);
            prop_assert_eq!(post.disposition, expected_disposition);
        }
    }
}
