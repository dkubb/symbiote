use super::run_continuous_sweep;
use crate::fault::FaultProfile;
use crate::rng::SimSeed;

mod run_continuous_sweep {
    use super::*;

    #[test]
    fn fast_multi_scenario_chaos_sweep_exercises_every_world_and_fault_class() {
        let result = run_continuous_sweep(1, 10, 4, FaultProfile::chaos());
        assert_eq!(
            result.map(|m| {
                assert_eq!(m.start_seed, SimSeed(1));
                assert_eq!(m.seed_count, 10);
                assert_eq!(m.confluence_trials_per_run, 4);
                // Per seed: 21 prior tracks + 2 plan-to-Petri differential + 3 concurrent adapters
                // = 26 sessions/seed, plus 2 file-store parity sessions on every 10th seed = 262.
                assert_eq!(m.total_sessions, 262);
                assert!(m.total_ticks > 1000);
                assert!(m.total_crashes_recovered > 0);
                assert!(m.total_store_faults_recovered > 0);
                assert!(m.total_splices_admitted >= 220);
                assert!(m.total_splices_rejected >= 30);
                assert!(m.total_composite_entry_rejections >= 20);
                assert!(m.total_retries_executed > 0);
                assert!(m.total_cancel_races > 0);
                assert_eq!(m.total_stuck_diagnosed, 4);
                assert!(m.total_blocked_ticks > 0);
                assert!(m.total_adapter_validation_failures > 0);
                assert!(m.total_adapter_capability_failures > 0);
                assert!(m.total_adapter_timeout_failures > 0);
                assert!(m.total_adapter_cancelled_jobs > 0);
                assert_eq!(m.total_artifact_faults_verified, 500);
                assert!(m.total_reports_refused > 0);
                assert_eq!(m.total_generated_differential_verified, 10);
                assert_eq!(m.total_plans_verified, 10);
                assert_eq!(m.total_file_store_runs_verified, 1);
                assert!(m.total_confluence_trials_passed >= 1300);
            }),
            Ok(())
        );
    }
}
