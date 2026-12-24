use std::fs;
use std::sync::atomic::{AtomicU64, Ordering};

use symbiote_runtime::SessionPersistence;

use super::{
    MAX_TEMP_DIR_ATTEMPTS, TEMP_DIR_SEQ, TempSessionDir, run_file_store_chaos,
    run_file_store_chaos_in,
};
use crate::fault::FaultProfile;
use crate::scenario::EXPECTED_DEMO_CONTEXT;

mod run_file_store_chaos {
    use super::*;

    #[test]
    fn preserves_preexisting_marker_on_collision_for_normal_and_early_error_paths() {
        let sandbox = TempSessionDir::create_in(
            &std::env::temp_dir(),
            "collision-sandbox",
            0,
            &TEMP_DIR_SEQ,
            MAX_TEMP_DIR_ATTEMPTS,
        );
        assert!(sandbox.is_ok(), "failed to create test sandbox: {:?}", sandbox.as_ref().err());
        let Ok(sandbox) = sandbox else {
            return;
        };
        let pid = std::process::id();

        // 1. Normal completion: pre-existing colliding candidate and sentinel survive;
        //    the exclusively created retry sibling is cleaned up on drop.
        let seed_ok = 7_u64;
        let existing_ok = sandbox.path().join(format!("symbiote-sim-fs-chaos-{pid}-{seed_ok}-0"));
        let marker_ok = existing_ok.join("preexisting.txt");
        let created_ok = sandbox.path().join(format!("symbiote-sim-fs-chaos-{pid}-{seed_ok}-1"));
        assert!(fs::create_dir(&existing_ok).is_ok());
        assert!(fs::write(&marker_ok, b"older work").is_ok());
        let counter_ok = AtomicU64::new(0);
        let res_ok = run_file_store_chaos_in(
            sandbox.path(),
            seed_ok,
            FaultProfile::chaos(),
            &counter_ok,
            MAX_TEMP_DIR_ATTEMPTS,
        );
        assert!(res_ok.is_ok(), "chaos run should retry past collision: {res_ok:?}");
        assert!(existing_ok.exists(), "colliding pre-existing dir must survive normal exit");
        assert_eq!(fs::read_to_string(&marker_ok).ok().as_deref(), Some("older work"));
        assert!(!created_ok.exists(), "exclusively created retry dir must be cleaned up");

        // 2. Early-error startup path (retry exhaustion on collision with blocking `live` file):
        //    Drop is never armed, error is returned, and colliding sentinel survives.
        let seed_err = 9_u64;
        let existing_err = sandbox.path().join(format!("symbiote-sim-fs-chaos-{pid}-{seed_err}-0"));
        let marker_err = existing_err.join("preexisting.txt");
        assert!(fs::create_dir(&existing_err).is_ok());
        assert!(fs::write(&marker_err, b"early error owner").is_ok());
        assert!(fs::write(existing_err.join("live"), b"blocking file").is_ok());
        let counter_exhaust = AtomicU64::new(0);
        let res_exhaust = run_file_store_chaos_in(
            sandbox.path(),
            seed_err,
            FaultProfile::chaos(),
            &counter_exhaust,
            1,
        );
        assert!(res_exhaust.is_err(), "exhausted retry budget must fail closed");
        assert!(existing_err.exists(), "colliding dir must survive exhausted retry error");
        assert_eq!(fs::read_to_string(&marker_err).ok().as_deref(), Some("early error owner"));

        // 3. Early-error startup path after skipping collision to an exclusively owned leaf:
        //    only the owned leaf is cleaned up while the colliding sentinel survives.
        let counter_early = AtomicU64::new(0);
        let owned = TempSessionDir::create_in(
            sandbox.path(),
            "fs-chaos",
            seed_err,
            &counter_early,
            MAX_TEMP_DIR_ATTEMPTS,
        );
        assert!(owned.is_ok(), "expected exclusive retry dir: {:?}", owned.as_ref().err());
        if let Ok(temp) = owned {
            let owned_path = temp.path().to_path_buf();
            assert_ne!(owned_path, existing_err);
            let live_blocker = owned_path.join("live");
            assert!(fs::write(&live_blocker, b"ordinary file").is_ok());
            assert!(SessionPersistence::open(&live_blocker).is_err());
            drop(temp);
            assert!(!owned_path.exists(), "owned dir must be cleaned up after early error");
        }
        assert!(existing_err.exists(), "colliding dir must survive sibling early error");
        assert_eq!(fs::read_to_string(&marker_err).ok().as_deref(), Some("early error owner"));

        // 4. Non-AlreadyExists creation error (base path is an ordinary file):
        //    fails closed on attempt 1 without exhausting retries, arming Drop,
        //    or deleting the blocking file.
        let not_a_dir = sandbox.path().join("not-a-dir");
        assert!(fs::write(&not_a_dir, b"file-marker").is_ok());
        let counter_bad_base = AtomicU64::new(0);
        let res_bad_base = run_file_store_chaos_in(
            &not_a_dir,
            11,
            FaultProfile::chaos(),
            &counter_bad_base,
            MAX_TEMP_DIR_ATTEMPTS,
        );
        assert!(res_bad_base.is_err(), "non-directory base must fail closed");
        assert_eq!(
            counter_bad_base.load(Ordering::Relaxed),
            1,
            "non-AlreadyExists base error must fail on attempt 1 rather than exhausting retries"
        );
        assert_eq!(fs::read_to_string(&not_a_dir).ok().as_deref(), Some("file-marker"));
    }

    #[test]
    fn survives_mid_flight_disk_reopens_matches_memory_and_rejects_all_corruptions() {
        let expected: Vec<String> = EXPECTED_DEMO_CONTEXT.iter().map(|s| (*s).to_owned()).collect();
        let mut total_reopens = 0usize;
        let mut total_refused = 0usize;

        for seed in 1u64..=12 {
            let res = run_file_store_chaos(seed, FaultProfile::chaos());
            assert!(res.is_ok(), "file store chaos seed {seed} failed: {res:?}");
            if let Ok(rep) = res {
                assert!(rep.in_memory_parity_verified);
                assert!(rep.contexts_snapshot_round_trip_verified);
                assert_eq!(rep.splices_admitted, 2);
                assert_eq!(rep.corruption_probes_rejected, 29);
                assert_eq!(rep.confluence_trials_passed, 8);
                assert_eq!(rep.final_context_items, expected);
                total_reopens += rep.disk_reopens;
                total_refused += rep.reports_refused;
            }
        }

        assert!(total_reopens > 0, "expected mid-flight disk reopens");
        assert!(total_refused > 0, "expected hostile reports persisted as rejected lines");

        if let Ok(temp) = TempSessionDir::create_in(
            &std::env::temp_dir(),
            "fs-budget",
            0,
            &TEMP_DIR_SEQ,
            MAX_TEMP_DIR_ATTEMPTS,
        ) && let Ok(persistence) = SessionPersistence::open(temp.path().join("live"))
        {
            assert_eq!(
                super::super::run_disk_backed_demo(&persistence, 1, FaultProfile::clean(), 1).err(),
                Some(crate::scenario::SimError::TickBudgetExceeded { limit: 1 })
            );
        }
    }
}

mod run_durable_artifact_and_hostile_fs_track {
    use super::super::run_durable_artifact_and_hostile_fs_track;

    #[test]
    fn verifies_multi_crash_torn_tail_artifact_parity_and_hostile_fs_probes() {
        for seed in 1u64..=2 {
            let rep = run_durable_artifact_and_hostile_fs_track(seed);
            assert!(rep.is_ok(), "durable artifact seed {seed} failed: {rep:?}");
            if let Ok(r) = rep {
                assert_eq!(r.artifact_payloads_verified, 8);
                assert_eq!(r.torn_tail_probes_rejected, 2);
                assert_eq!(r.hostile_artifact_probes_rejected, 5);
                assert_eq!(r.confluence_trials_passed, 4);
            }
        }
    }
}

#[cfg(unix)]
mod run_power_loss_chaos_track {
    use super::super::run_power_loss_chaos_track;
    use crate::power_loss::DirOrder;

    #[test]
    fn recovers_posix_and_journaled_post_crash_disks_and_enospc_probes() {
        for (seed, expected_order) in [(1u64, DirOrder::Journaled), (2u64, DirOrder::Posix)] {
            let rep = run_power_loss_chaos_track(seed);
            assert!(rep.is_ok(), "power-loss seed {seed} failed: {rep:?}");
            if let Ok(r) = rep {
                assert_eq!(r.dir_order, expected_order);
                assert_eq!(r.crash_images_recovered, 3);
                assert_eq!(r.enospc_probes_verified, 3);
                assert!(r.confluence_trials_passed >= 4);
            }
        }
    }

    #[test]
    fn is_corrupt_log_returns_false_for_none_and_non_corrupt_errors() {
        use symbiote_runtime::{
            CorruptLogReason, PersistedArtifactKind, StoreError, StoreIoErrorKind, StoreIoOp,
        };

        assert!(!super::super::is_corrupt_log(
            None,
            PersistedArtifactKind::EventLog,
            CorruptLogReason::MalformedJson,
        ));
        assert!(!super::super::is_corrupt_log(
            Some(StoreError::Io { op: StoreIoOp::ReadFile, kind: StoreIoErrorKind::NotFound }),
            PersistedArtifactKind::EventLog,
            CorruptLogReason::MalformedJson,
        ));
        assert!(matches!(
            super::super::disk_step_to_flow(Err(crate::scenario::SimError::TickBudgetExceeded {
                limit: 1,
            })),
            core::ops::ControlFlow::Break(Err(crate::scenario::SimError::TickBudgetExceeded {
                limit: 1,
            }))
        ));
    }
}
