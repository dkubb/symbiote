//! Seeded tracks that run over the seed window requested by `cargo xtask dst`.
//!
//! Every track is one test, so a failure names its track, and tracks run in
//! parallel. Without a requested window the tracks run a small default window.
//! With `SYMBIOTE_DST_RECEIPT_DIR` set, each track that finishes the window
//! writes a receipt stating the window, elapsed milliseconds, and whether it
//! passed or failed, and `cargo xtask dst` refuses a run that cannot prove
//! every required track ran.

#![expect(
    clippy::disallowed_methods,
    reason = "tests exercise real OS clocks, threads, or subprocess fixtures"
)]

use std::env;
use std::fmt::Debug;
use std::path::Path;
use std::sync::Mutex;

use crate::artifact_damage::run_artifact_damage_chaos;
use crate::babl_commands::run_babl_commands_chaos;
use crate::backtest_loop::run_backtest_loop_chaos;
use crate::cancel_wait::run_cancel_wait_chaos;
use crate::cgroup_leaf::run_cgroup_leaf_chaos;
use crate::extra_args::run_extra_args_chaos;
use crate::log_creation::run_log_creation_chaos;
use crate::mixed_reports::run_mixed_report_chaos;
use crate::noisy_reports::run_noisy_report_chaos;
use crate::plan_text::run_plan_text_chaos;
use crate::preference_rulings::run_preference_ruling_chaos;
use crate::producer_descriptor::run_producer_descriptor_chaos;
use crate::real_children::run_real_children_chaos;
use crate::review_diff::run_review_diff_chaos;
use crate::review_loop::run_review_loop_chaos;
use crate::review_pack::run_review_pack_chaos;
use crate::run_signals::run_run_signals_chaos;
use crate::shared_log::run_shared_log_chaos;
use crate::signal_power::run_signal_power_chaos;
use crate::sweep_output::run_sweep_output_chaos;
use crate::unconfirmed_stop::run_unconfirmed_stop_chaos;
use crate::watch_loop::run_watch_loop_chaos;

use symbiote_adapter_cli::ContainmentTier;
use symbiote_plan::MaxTaskTries;
use symbiote_runtime::SystemClock;
use symbiote_sim::{
    DST_RECEIPT_DIR_ENV, FaultFiredCounts, FaultFiredFloor, FaultProfile,
    MultiSessionChaosScenario, PlanGateLoopMode, SimSeed, check_min_faults_fired,
    run_atlas_combinator_and_routing_track, run_clock_deadline_and_stop_contract_track,
    run_continuous_sweep, run_coordinator_misuse_and_runtime_faults_track,
    run_durable_artifact_and_hostile_fs_track, run_env_policy_chaos, run_kernel_targeted_fuzz,
    run_ordered_reports_and_cancel_token_track, run_plan_dag_context_oracle_track,
    run_plan_gate_loop_chaos, run_plan_grammar_and_hostile_yaml_track,
    run_port_lifecycle_and_orphan_drain_track, run_power_loss_chaos_track,
    run_process_control_chaos, run_provider_json_edge_track, run_seed_window_track_with_env,
    run_setsid_containment_chaos,
};

fn check<T, E: Debug>(result: Result<T, E>) -> Result<(), String> {
    result.map(drop).map_err(|err| format!("{err:?}"))
}

fn run_track(
    track: &str,
    check: impl Fn(u64, usize) -> Result<(), String> + Sync,
    check_window: impl FnMut(u32) -> Result<(), String>,
) -> Result<(), String> {
    let clock = SystemClock::new();
    let receipt_dir = env::var_os(DST_RECEIPT_DIR_ENV);
    run_seed_window_track_with_env(
        |name| env::var(name),
        receipt_dir.as_deref().map(Path::new),
        track,
        &clock,
        check,
        check_window,
    )
}

/// Define one test per track. `cargo xtask dst` lists the same names and expects a
/// receipt from each.
macro_rules! seed_tracks {
    ($($name:ident => $check:expr;)+) => {
        $(
            #[test]
            fn $name() {
                let result = run_track(stringify!($name), $check, |_| Ok(()));
                assert_eq!(result.map_err(report), Ok(()));
            }
        )+
    };
}

/// Print a failure on its own lines, because `assert_eq!` escapes line breaks.
fn report(failure: String) -> String {
    eprintln!("{failure}");
    failure
}

/// The sweep skips its own minimum-fault check for one seed, so check the whole window here.
#[test]
fn continuous_sweep() {
    let fired = Mutex::new(FaultFiredCounts::default());
    let sweep = |seed, trials| {
        let run = run_continuous_sweep(seed, 1, trials, FaultProfile::chaos())
            .map_err(|err| format!("{err:?}"))?;
        let mut total = fired.lock().map_err(|err| err.to_string())?;
        total.crashes += run.total_crashes_recovered;
        total.store_faults += run.total_store_faults_recovered;
        total.retries += run.total_retries_executed;
        total.cancel_races += run.total_cancel_races;
        total.splices_rejected += run.total_splices_rejected;
        total.reports_refused += run.total_reports_refused;
        drop(total);
        Ok(())
    };
    let result = run_track("continuous_sweep", sweep, |count| {
        let observed = *fired.lock().map_err(|err| err.to_string())?;
        let floor = FaultFiredFloor::for_chaos_sweep(FaultProfile::chaos(), count.into());
        check(check_min_faults_fired(observed, floor))
    });
    assert_eq!(result.map_err(report), Ok(()));
}

seed_tracks! {
    multi_session => |seed, trials| {
        check(
            MultiSessionChaosScenario::new()
                .with_confluence_trials(trials)
                .run(SimSeed(seed), FaultProfile::chaos()),
        )
    };
    plan_gate_loop => |seed, _| {
        check(run_plan_gate_loop_chaos(
            seed,
            PlanGateLoopMode::RandomizedMixed,
            MaxTaskTries::const_new::<3>(),
            FaultProfile::chaos(),
        ))
    };
    response_stream => |seed, _| check(crate::response_stream::run_responses_stream_chaos(seed));
    inactivity => |seed, _| check(crate::inactivity::run_liveness_chaos(seed));
    artifact_damage => |seed, _| check(run_artifact_damage_chaos(seed));
    log_creation => |seed, _| check(run_log_creation_chaos(seed));
    cancel_wait => |seed, _| check(run_cancel_wait_chaos(seed));
    mixed_reports => |seed, _| check(run_mixed_report_chaos(seed));
    noisy_reports => |seed, _| check(run_noisy_report_chaos(seed));
    preference_rulings => |seed, _| check(run_preference_ruling_chaos(seed));
    producer_descriptor => |seed, _| check(run_producer_descriptor_chaos(seed));
    atlas_routing_contract => |seed, _| check(crate::atlas_contracts::check_routing_seed(seed));
    atlas_worlds => |seed, _| check(crate::atlas_contracts::check_world_seed(seed));
    cgroup_leaf => |seed, _| check(run_cgroup_leaf_chaos(seed));
    cli_stop_contract => |seed, _| check(crate::cli_stop_contract::check_seed(seed));
    durable_worlds => |seed, _| check(crate::durable_world::check_seed(seed));
    extra_args => |seed, _| check(run_extra_args_chaos(seed));
    full_disk => |seed, _| check(crate::enospc::check_seed(seed));
    gemini_wire => |seed, _| check(crate::gemini_chaos::check_seed(seed));
    http_transport => |seed, _| check(crate::transport_contract::check_seed(seed));
    kernel_commands => |seed, _| check(crate::kernel_fuzz::check_command_seed(seed));
    kernel_targeted_model => |seed, _| check(crate::kernel_fuzz::check_targeted_seed(seed));
    real_children => |seed, _| check(run_real_children_chaos(seed));
    runner_contract => |seed, _| check(crate::runner_contract::check_seed(seed));
    tier0_context => |seed, _| check(crate::tier0_reference_models::check_context_seed(seed));
    tier0_event_log => |seed, _| check(crate::tier0_reference_models::check_event_log_seed(seed));
    tier0_petri => |seed, _| check(crate::tier0_reference_models::check_petri_seed(seed));
    tier0_scheduler => |seed, _| check(crate::tier0_reference_models::check_scheduler_seed(seed));
    kernel_targeted_fuzz => |seed, _| check(run_kernel_targeted_fuzz(seed));
    power_loss => |seed, _| check(run_power_loss_chaos_track(seed));
    durable_artifact => |seed, _| check(run_durable_artifact_and_hostile_fs_track(seed));
    env_policy => |seed, _| check(run_env_policy_chaos(seed));
    process_control => |seed, _| check(run_process_control_chaos(seed, FaultProfile::chaos()));
    setsid_containment => |seed, _| {
        [ContainmentTier::FullContainment, ContainmentTier::ProcessGroupOnly].into_iter().try_for_each(|tier| {
            check(run_setsid_containment_chaos(seed, tier, FaultProfile::chaos()))
        })
    };
    unconfirmed_stop => |seed, _| check(run_unconfirmed_stop_chaos(seed));
    shared_log => |seed, _| check(run_shared_log_chaos(seed));
    sweep_output => |seed, _| check(run_sweep_output_chaos(seed));
    babl_commands => |seed, _| check(run_babl_commands_chaos(seed));
    signal_power => |seed, _| check(run_signal_power_chaos(seed));
    backtest_loop => |seed, _| check(run_backtest_loop_chaos(seed));
    review_diff => |seed, _| check(run_review_diff_chaos(seed));
    review_pack => |seed, _| check(run_review_pack_chaos(seed));
    review_loop => |seed, _| check(run_review_loop_chaos(seed));
    run_signals => |seed, _| check(run_run_signals_chaos(seed));
    watch_loop => |seed, _| check(run_watch_loop_chaos(seed));
    clock_deadline => |seed, _| check(run_clock_deadline_and_stop_contract_track(seed));
    port_lifecycle => |seed, _| check(run_port_lifecycle_and_orphan_drain_track(seed));
    ordered_reports => |seed, _| check(run_ordered_reports_and_cancel_token_track(seed));
    coordinator_misuse => |seed, _| {
        check(run_coordinator_misuse_and_runtime_faults_track(seed))
    };
    provider_json => |seed, _| check(run_provider_json_edge_track(seed));
    plan_grammar => |seed, _| check(run_plan_grammar_and_hostile_yaml_track(seed));
    plan_text => |seed, _| check(run_plan_text_chaos(seed));
    plan_dag_context => |seed, _| check(run_plan_dag_context_oracle_track(seed));
    atlas_routing => |seed, _| check(run_atlas_combinator_and_routing_track(seed));
    worker_log => |seed, _| crate::worker_log::check_seed(seed);
}

mod requested_window {
    use std::num::{NonZeroU8, NonZeroU32};
    use std::process::Command;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::{env, fs};

    use symbiote_runtime::ManualClock;
    use symbiote_sim::{
        DST_CONFLUENCE_TRIALS_ENV, DST_RECEIPT_DIR_ENV, DST_SEED_COUNT_ENV, DST_START_SEED_ENV,
        MAX_REPORTED_DST_FAILURES, RequestedSeedWindow, SeedWindowFailures,
        SeedWindowReceiptStatus, run_seed_window_track_with_env,
    };

    fn window(start: u64, count: u32, trials: u8) -> Option<RequestedSeedWindow> {
        RequestedSeedWindow::try_new(start, NonZeroU32::new(count)?, NonZeroU8::new(trials)?).ok()
    }

    #[test]
    fn parses_a_whole_window_or_none() {
        assert_eq!(RequestedSeedWindow::parse(None, None, None), Ok(RequestedSeedWindow::DEFAULT));
        assert_eq!(
            RequestedSeedWindow::parse(Some("5000"), Some("25"), Some("8")).ok(),
            window(5000, 25, 8)
        );
        assert_eq!(
            RequestedSeedWindow::parse(Some("0"), Some("100000"), Some("64")).ok(),
            window(0, 100_000, 64)
        );
    }

    #[test]
    fn rejects_partial_malformed_and_out_of_range_windows() {
        for (start, count, trials) in [
            (Some("1"), None, None),
            (None, Some("1"), Some("1")),
            (Some("1"), Some("1"), None),
            (Some("-1"), Some("1"), Some("1")),
            (Some(""), Some("1"), Some("1")),
            (Some("1"), Some("0"), Some("1")),
            (Some("1"), Some("100001"), Some("1")),
            (Some("1"), Some("1"), Some("0")),
            (Some("1"), Some("1"), Some("65")),
            (Some("18446744073709551615"), Some("2"), Some("1")),
        ] {
            assert!(
                RequestedSeedWindow::parse(start, count, trials).is_err(),
                "accepted {start:?} {count:?} {trials:?}"
            );
        }
        assert!(
            RequestedSeedWindow::parse(Some("18446744073709551615"), Some("1"), Some("1")).is_ok(),
            "refused the last seed"
        );
    }

    /// Negative control: a defect that only some seeds reach is found exactly when the
    /// requested window contains those seeds.
    ///
    /// Bound to `spec/features/sim.feature` (`@SIM-30`).
    #[test]
    fn finds_a_seed_specific_defect_only_inside_the_window() {
        let defect = |seed: u64, _: usize| match seed {
            5003 => Err("planted".to_owned()),
            5007 => std::panic::resume_unwind(Box::new("planted panic")),
            _ => Ok(()),
        };
        let clock = ManualClock::new();
        let inside = window(5000, 25, 8).map(|w| w.run_seeds("planted", &clock, defect));
        assert!(inside.as_ref().is_some_and(|f| f.executed == 25 && f.failed_seeds == 2));
        let lines = inside.map_or_default(|f| f.lines);
        assert!(lines.first().is_some_and(|line| {
            line.starts_with("DST-FAILURE track=planted seed=5003 trials=8 repeats=true ")
                && line.contains("--start-seed 5003 --seeds 1 --trials 8")
                && line.ends_with("error=planted")
        }));
        assert!(lines.get(1).is_some_and(|line| line.contains(" seed=5007 ")));

        let outside = window(5008, 25, 8).map(|w| w.run_seeds("planted", &clock, defect));
        assert_eq!(
            outside,
            Some(SeedWindowFailures { executed: 25, ..SeedWindowFailures::default() })
        );
    }

    #[test]
    fn runs_each_seed_one_time_with_the_requested_trials() {
        let clock = ManualClock::new();
        let calls = Mutex::new(Vec::new());
        let result = window(5000, 25, 8).map(|w| {
            w.run_seeds("planted", &clock, |seed, trials| {
                calls.lock().map(|mut calls| calls.push((seed, trials))).map_err(|e| e.to_string())
            })
        });
        assert_eq!(
            result,
            Some(SeedWindowFailures { executed: 25, ..SeedWindowFailures::default() })
        );
        let mut calls = calls.into_inner().unwrap_or_default();
        calls.sort_unstable();
        assert_eq!(calls, (5000..5025).map(|seed| (seed, 8)).collect::<Vec<_>>());
    }

    #[test]
    fn reports_a_failure_that_does_not_repeat() {
        let clock = ManualClock::new();
        let calls = AtomicU32::new(0);
        let once = window(7, 1, 1).map(|w| {
            w.run_seeds("planted", &clock, |_, _| match calls.fetch_add(1, Ordering::Relaxed) {
                0 => Err("planted".to_owned()),
                _ => Ok(()),
            })
        });
        assert!(once.is_some_and(|f| {
            f.failed_seeds == 1 && f.lines.iter().all(|line| line.contains(" repeats=false "))
        }));
    }

    /// Run a real track in a child process with the variables that `cargo xtask dst` sets.
    #[test]
    fn a_track_takes_its_window_from_the_environment() {
        let dir = env::temp_dir().join(format!("symbiote-sim-env-{}", std::process::id()));
        assert!(fs::create_dir_all(&dir).is_ok());
        let run = |count: &str| {
            env::current_exe().and_then(|exe| {
                Command::new(exe)
                    .args(["--exact", "seed_window::ordered_reports"])
                    .env(DST_START_SEED_ENV, "5000")
                    .env(DST_SEED_COUNT_ENV, count)
                    .env(DST_CONFLUENCE_TRIALS_ENV, "8")
                    .env(DST_RECEIPT_DIR_ENV, &dir)
                    .output()
            })
        };
        let rejected = run("0").map(|output| output.status.success());
        let unwritten = fs::read_dir(&dir).map(Iterator::count);
        let accepted = run("3").map(|output| output.status.success());
        let receipt = fs::read_to_string(dir.join("ordered_reports.receipt"));
        assert!(fs::remove_dir_all(&dir).is_ok());
        assert_eq!((rejected.ok(), unwritten.ok()), (Some(false), Some(0)));
        assert_eq!(accepted.ok(), Some(true));
        assert!(receipt.as_ref().is_ok_and(|raw| {
            raw.trim_end()
                .strip_prefix("start_seed=5000 seeds=3 trials=8 elapsed_ms=")
                .and_then(|rest| rest.strip_suffix(" status=passed"))
                .is_some_and(|ms| ms.parse::<u64>().is_ok())
        }));
    }

    #[test]
    fn limits_the_reported_failures_but_counts_them_all() {
        let clock = ManualClock::new();
        let all = window(1, 50, 1)
            .map(|w| w.run_seeds("planted", &clock, |_, _| Err("planted".to_owned())));
        assert!(all.is_some_and(|f| {
            f.executed == 50 && f.failed_seeds == 50 && f.lines.len() == MAX_REPORTED_DST_FAILURES
        }));
    }

    #[test]
    fn a_receipt_states_the_window_elapsed_ms_and_status() {
        let dir = env::temp_dir().join(format!("symbiote-sim-receipt-{}", std::process::id()));
        assert!(fs::create_dir_all(&dir).is_ok());
        let passed_written = window(5000, 25, 8)
            .map(|w| w.write_receipt(&dir, "planted_ok", 125, SeedWindowReceiptStatus::Passed));
        let passed_receipt = fs::read_to_string(dir.join("planted_ok.receipt"));
        let failed_written = window(5000, 25, 8)
            .map(|w| w.write_receipt(&dir, "planted_fail", 42, SeedWindowReceiptStatus::Failed));
        let failed_receipt = fs::read_to_string(dir.join("planted_fail.receipt"));
        assert!(fs::remove_dir_all(&dir).is_ok());
        assert_eq!(passed_written, Some(Ok(())));
        assert_eq!(
            passed_receipt.ok(),
            Some("start_seed=5000 seeds=25 trials=8 elapsed_ms=125 status=passed\n".to_owned())
        );
        assert_eq!(failed_written, Some(Ok(())));
        assert_eq!(
            failed_receipt.ok(),
            Some("start_seed=5000 seeds=25 trials=8 elapsed_ms=42 status=failed\n".to_owned())
        );
        assert!(window(1, 1, 1).is_some_and(|w| {
            w.write_receipt(&dir, "planted", 0, SeedWindowReceiptStatus::Passed).is_err()
        }));
    }

    #[test]
    fn a_failed_track_writes_a_failed_receipt_after_finishing_the_window() {
        let dir = env::temp_dir().join(format!("symbiote-sim-fail-receipt-{}", std::process::id()));
        assert!(fs::create_dir_all(&dir).is_ok());
        let clock = ManualClock::new();
        let lookup = |name: &str| match name {
            DST_START_SEED_ENV => Ok("5000".to_owned()),
            DST_SEED_COUNT_ENV => Ok("4".to_owned()),
            DST_CONFLUENCE_TRIALS_ENV => Ok("2".to_owned()),
            _ => Err(env::VarError::NotPresent),
        };

        let seed_err = run_seed_window_track_with_env(
            lookup,
            Some(&dir),
            "seed_fail_track",
            &clock,
            |seed, _| if seed == 5002 { Err("planted".to_owned()) } else { Ok(()) },
            |_| Ok(()),
        );
        assert!(
            seed_err.as_ref().is_err_and(|msg| msg.contains("DST-FAILURE track=seed_fail_track"))
        );
        assert_eq!(
            fs::read_to_string(dir.join("seed_fail_track.receipt")).ok(),
            Some("start_seed=5000 seeds=4 trials=2 elapsed_ms=0 status=failed\n".to_owned())
        );

        let window_err = run_seed_window_track_with_env(
            lookup,
            Some(&dir),
            "window_fail_track",
            &clock,
            |_, _| Ok(()),
            |_| Err("too few faults".to_owned()),
        );
        assert!(
            window_err
                .as_ref()
                .is_err_and(|msg| msg.contains("DST-FAILURE track=window_fail_track"))
        );
        assert_eq!(
            fs::read_to_string(dir.join("window_fail_track.receipt")).ok(),
            Some("start_seed=5000 seeds=4 trials=2 elapsed_ms=0 status=failed\n".to_owned())
        );

        assert!(fs::remove_dir_all(&dir).is_ok());
    }

    /// Canary contract check: planted defects reachable only at seed 3 in kernel
    /// (`kernel_commands`) and file-store (`durable_worlds`) tracks pass window 1
    /// `[0..2)`, fail window 2 `[2..4)` with exact replay commands, and reproduce
    /// identically under standalone replay `[3..4)`.
    ///
    /// Bound to `spec/features/sim.feature` (`@SIM-37`).
    #[test]
    fn planted_seed_canary_passes_first_window_and_reproduces_in_target_window() {
        let clock = ManualClock::new();
        for (track, marker) in [
            ("kernel_commands", "canary_kernel_defect"),
            ("durable_worlds", "canary_file_store_defect"),
        ] {
            let defect = |seed: u64, _: usize| {
                if seed == 3 { Err(marker.to_owned()) } else { Ok(()) }
            };
            let first = window(0, 2, 8).map(|w| w.run_seeds(track, &clock, defect));
            assert_eq!(
                first,
                Some(SeedWindowFailures { executed: 2, ..SeedWindowFailures::default() }),
                "track {track}: window 1 [0..2) must pass before target seed 3"
            );

            let second = window(2, 2, 8).map(|w| w.run_seeds(track, &clock, defect));
            assert!(
                second.as_ref().is_some_and(|f| f.executed == 2 && f.failed_seeds == 1),
                "track {track}: window 2 [2..4) must fail on target seed 3"
            );
            let line = second.and_then(|f| f.lines.into_iter().next()).unwrap_or_default();
            let expected_replay = format!(
                "cargo xtask dst --profile bounded --start-seed 3 --seeds 1 --trials 8 --filter 'test(=seed_window::{track})'"
            );
            assert!(
                line.starts_with(&format!(
                    "DST-FAILURE track={track} seed=3 trials=8 repeats=true "
                )) && line.contains(&format!("replay=\"{expected_replay}\""))
                    && line.ends_with(&format!("error={marker}")),
                "track {track}: unexpected DST-FAILURE diagnostic: {line}"
            );

            let replay = window(3, 1, 8).map(|w| w.run_seeds(track, &clock, defect));
            assert!(
                replay.as_ref().is_some_and(|f| {
                    f.executed == 1
                        && f.failed_seeds == 1
                        && f.lines.first().is_some_and(|r| r == &line)
                }),
                "track {track}: standalone replay [3..4) must reproduce the exact DST-FAILURE line"
            );
        }
    }
}
