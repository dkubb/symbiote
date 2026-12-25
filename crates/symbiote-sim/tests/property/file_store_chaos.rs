use std::fs;
use std::sync::atomic::{AtomicU64, Ordering};

use proptest::prelude::*;

use super::{
    MAX_TEMP_DIR_ATTEMPTS, TEMP_DIR_SEQ, TempSessionDir, run_file_store_chaos,
    run_file_store_chaos_in,
};
use crate::fault::FaultProfile;

mod run_file_store_chaos {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(8))]

        #[test]
        fn reproduces_identical_disk_report_and_memory_parity_for_any_seed(seed in any::<u64>()) {
            let first = run_file_store_chaos(seed, FaultProfile::chaos());
            let second = run_file_store_chaos(seed, FaultProfile::chaos());
            prop_assert_eq!(&first, &second);
            prop_assert!(first.is_ok(), "seed {seed} failed: {first:?}");
        }

        #[test]
        fn skips_colliding_preexisting_dir_without_deleting_marker_for_any_seed(seed in any::<u64>()) {
            let sandbox = TempSessionDir::create_in(
                &std::env::temp_dir(),
                "prop-collision",
                seed,
                &TEMP_DIR_SEQ,
                MAX_TEMP_DIR_ATTEMPTS,
            );
            prop_assert!(sandbox.is_ok());
            if let Ok(sandbox) = sandbox {
                let pid = std::process::id();
                let colliding =
                    sandbox.path().join(format!("symbiote-sim-fs-chaos-{pid}-{seed}-0"));
                let marker = colliding.join("sentinel.txt");
                prop_assert!(fs::create_dir(&colliding).is_ok());
                prop_assert!(fs::write(&marker, b"keep").is_ok());

                let exhausted = run_file_store_chaos_in(
                    sandbox.path(),
                    seed,
                    FaultProfile::chaos(),
                    &AtomicU64::new(0),
                    1,
                );
                prop_assert!(exhausted.is_err());
                prop_assert!(marker.exists());

                let ok_run = run_file_store_chaos_in(
                    sandbox.path(),
                    seed,
                    FaultProfile::chaos(),
                    &AtomicU64::new(0),
                    MAX_TEMP_DIR_ATTEMPTS,
                );
                prop_assert!(ok_run.is_ok());
                let marker_text = fs::read_to_string(&marker).ok();
                prop_assert_eq!(marker_text.as_deref(), Some("keep"));

                let file_base = sandbox.path().join("blocker");
                prop_assert!(fs::write(&file_base, b"x").is_ok());
                let bad_base_counter = AtomicU64::new(0);
                let bad_base = run_file_store_chaos_in(
                    &file_base,
                    seed,
                    FaultProfile::chaos(),
                    &bad_base_counter,
                    MAX_TEMP_DIR_ATTEMPTS,
                );
                prop_assert!(bad_base.is_err());
                prop_assert_eq!(bad_base_counter.load(Ordering::Relaxed), 1);
                prop_assert!(file_base.exists());
            }
        }
    }
}

mod run_durable_artifact_and_hostile_fs_track {
    use proptest::prelude::*;

    use super::super::run_durable_artifact_and_hostile_fs_track;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(2))]

        #[test]
        fn reproduces_identical_report_for_any_seed(seed in any::<u64>()) {
            let a = run_durable_artifact_and_hostile_fs_track(seed);
            let b = run_durable_artifact_and_hostile_fs_track(seed);
            prop_assert_eq!(&a, &b);
            prop_assert!(a.is_ok());
        }
    }
}

#[cfg(unix)]
mod run_power_loss_chaos_track {
    use core::ops::ControlFlow;
    use std::fs;

    use proptest::prelude::*;
    use symbiote_runtime::{CorruptLogReason, PersistedArtifactKind, SessionPersistence};

    use super::super::{
        DiskStepState, MAX_TEMP_DIR_ATTEMPTS, TEMP_DIR_SEQ, TempSessionDir, disk_step_to_flow,
        is_corrupt_log, recover_and_finish_power_crash, run_disk_backed_demo,
        run_power_loss_chaos_track,
    };
    use crate::SimError;
    use crate::fault::FaultProfile;
    use crate::power_loss::{DirOrder, PowerRecorder};

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(2))]

        #[test]
        fn reproduces_identical_power_loss_report_for_any_seed(seed in any::<u64>()) {
            // Exercise both even (Posix) and odd (Journaled) directory ordering modes.
            let a = run_power_loss_chaos_track(seed);
            let b = run_power_loss_chaos_track(seed);
            prop_assert_eq!(&a, &b);
            prop_assert!(a.is_ok(), "seed {seed} failed: {a:?}");
            let flipped = run_power_loss_chaos_track(seed ^ 1);
            prop_assert!(flipped.is_ok(), "seed {} failed: {flipped:?}", seed ^ 1);

            // Error propagation, zero-tick budget exhaustion, and non-corrupt store-error helpers.
            let err_flow = disk_step_to_flow(Err::<DiskStepState, _>(SimError::TickBudgetExceeded {
                limit: 0,
            }));
            let is_budget_break = matches!(
                err_flow,
                ControlFlow::Break(Err(SimError::TickBudgetExceeded { limit: 0 }))
            );
            prop_assert!(is_budget_break);
            prop_assert!(!is_corrupt_log(
                None,
                PersistedArtifactKind::EventLog,
                CorruptLogReason::MalformedJson,
            ));

            let sandbox = TempSessionDir::create_in(
                &std::env::temp_dir(),
                "prop-fs-edge",
                seed,
                &TEMP_DIR_SEQ,
                MAX_TEMP_DIR_ATTEMPTS,
            );
            prop_assert!(sandbox.is_ok());
            if let Ok(sandbox) = sandbox {
                let budget_dir = sandbox.path().join("budget");
                prop_assert!(fs::create_dir(&budget_dir).is_ok());
                if let Ok(persistence) = SessionPersistence::open(&budget_dir) {
                    let exhausted = run_disk_backed_demo(
                        &persistence,
                        seed,
                        FaultProfile::clean(),
                        0,
                    );
                    prop_assert_eq!(exhausted.err(), Some(SimError::TickBudgetExceeded { limit: 0 }));
                }

                // Recovering an empty pre-first-ack crash image returns 0 confluence trials with no error.
                let empty_live = sandbox.path().join("empty-live");
                prop_assert!(fs::create_dir(&empty_live).is_ok());
                if let Ok(recorder) = PowerRecorder::with_order(&empty_live, DirOrder::Posix, seed, 1) {
                    let crashes = recorder.crashes();
                    prop_assert!(crashes.is_ok());
                    if let Ok(crashes) = crashes
                        && let Some(empty_crash) = crashes.first()
                    {
                        let crash_dir = sandbox.path().join("empty-crash");
                        let mut failure = None;
                        let trials = recover_and_finish_power_crash(
                            empty_crash,
                            &crash_dir,
                            seed,
                            &[],
                            &mut failure,
                        );
                        prop_assert_eq!(trials, 0);
                        prop_assert_eq!(failure, None);
                    }
                }
            }
        }
    }
}
