//! Seeded tracks that run over the seed window requested by `cargo xtask dst`.
//!
//! Every track is one test, so a failure names its track, and tracks run in
//! parallel. Without a requested window the tracks run a small default window.
//! With `SYMBIOTE_DST_RECEIPT_DIR` set, each track that finishes the window
//! writes a receipt stating the window and whether it passed or failed, and
//! `cargo xtask dst` refuses a run that cannot prove every required track ran.

use crate::log_creation::run_log_creation_chaos;
use std::fmt::Debug;
use std::num::{NonZeroU8, NonZeroU32};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;
use std::process::Command;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};
use std::{env, fs, thread};

use symbiote_adapter_cli::ContainmentTier;
use symbiote_plan::MaxTaskTries;
use symbiote_sim::{
    FaultFiredCounts, FaultFiredFloor, FaultProfile, MultiSessionChaosScenario, PlanGateLoopMode,
    SimSeed, check_min_faults_fired, run_atlas_combinator_and_routing_track,
    run_clock_deadline_and_stop_contract_track, run_continuous_sweep,
    run_coordinator_misuse_and_runtime_faults_track, run_durable_artifact_and_hostile_fs_track,
    run_env_policy_chaos, run_kernel_targeted_fuzz, run_ordered_reports_and_cancel_token_track,
    run_plan_dag_context_oracle_track, run_plan_gate_loop_chaos,
    run_plan_grammar_and_hostile_yaml_track, run_port_lifecycle_and_orphan_drain_track,
    run_power_loss_chaos_track, run_process_control_chaos, run_provider_json_edge_track,
    run_setsid_containment_chaos,
};

const START_SEED_VAR: &str = "SYMBIOTE_DST_START_SEED";
const SEED_COUNT_VAR: &str = "SYMBIOTE_DST_SEED_COUNT";
const TRIALS_VAR: &str = "SYMBIOTE_DST_CONFLUENCE_TRIALS";
const RECEIPT_DIR_VAR: &str = "SYMBIOTE_DST_RECEIPT_DIR";

/// Upper bound on seeds in one window, equal to the `cargo xtask dst --seeds` bound.
const MAX_SEED_COUNT: u32 = 100_000;
/// Upper bound on confluence trials, equal to the `cargo xtask dst --trials` bound.
const MAX_TRIALS: u8 = 64;
/// Upper bound on threads that share one track's window.
const MAX_WORKERS: usize = 4;
/// Upper bound on failures that one track reports.
const MAX_REPORTED_FAILURES: usize = 8;

/// Whether a track that finished its requested window passed or failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReceiptStatus {
    Passed,
    Failed,
}

impl ReceiptStatus {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Passed => "passed",
            Self::Failed => "failed",
        }
    }
}

/// Seeds `start..start + count`, each checked with `trials` confluence trials.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RequestedWindow {
    start: u64,
    count: NonZeroU32,
    trials: NonZeroU8,
}

impl RequestedWindow {
    /// The window for ordinary test runs, which request none.
    const DEFAULT: Self =
        Self { start: 1, count: NonZeroU32::MIN.saturating_add(1), trials: NonZeroU8::MIN };

    /// Parse a requested window. All three values are present, or none is.
    fn parse(
        start: Option<&str>,
        count: Option<&str>,
        trials: Option<&str>,
    ) -> Result<Self, String> {
        let (start, count, trials) = match (start, count, trials) {
            (None, None, None) => return Ok(Self::DEFAULT),
            (Some(start), Some(count), Some(trials)) => (start, count, trials),
            _ => {
                return Err(format!(
                    "set all of {START_SEED_VAR}, {SEED_COUNT_VAR}, and {TRIALS_VAR}, or none"
                ));
            }
        };
        let window = Self {
            start: start.parse().map_err(|err| format!("{START_SEED_VAR}=`{start}`: {err}"))?,
            count: count.parse().map_err(|err| format!("{SEED_COUNT_VAR}=`{count}`: {err}"))?,
            trials: trials.parse().map_err(|err| format!("{TRIALS_VAR}=`{trials}`: {err}"))?,
        };
        if window.count.get() > MAX_SEED_COUNT {
            return Err(format!("{SEED_COUNT_VAR}=`{count}`: more than {MAX_SEED_COUNT}"));
        }
        if window.trials.get() > MAX_TRIALS {
            return Err(format!("{TRIALS_VAR}=`{trials}`: more than {MAX_TRIALS}"));
        }
        if window.start.checked_add(u64::from(window.count.get() - 1)).is_none() {
            return Err(format!("{START_SEED_VAR}=`{start}`: the window passes the last seed"));
        }
        Ok(window)
    }

    fn from_env() -> Result<Self, String> {
        let read = |name: &str| match env::var(name) {
            Ok(value) => Ok(Some(value)),
            Err(env::VarError::NotPresent) => Ok(None),
            Err(err @ env::VarError::NotUnicode(_)) => Err(format!("{name}: {err}")),
        };
        let (start, count, trials) =
            (read(START_SEED_VAR)?, read(SEED_COUNT_VAR)?, read(TRIALS_VAR)?);
        Self::parse(start.as_deref(), count.as_deref(), trials.as_deref())
    }

    /// Run `check` for every seed and describe each seed that fails or panics.
    fn run(self, track: &str, check: impl Fn(u64, usize) -> Result<(), String> + Sync) -> Failures {
        let next = AtomicU32::new(0);
        let workers = thread::available_parallelism()
            .map_or(1, usize::from)
            .min(MAX_WORKERS)
            .min(usize::try_from(self.count.get()).unwrap_or(MAX_WORKERS));
        let run_seed = |seed: u64| {
            catch_unwind(AssertUnwindSafe(|| check(seed, usize::from(self.trials.get()))))
                .unwrap_or_else(|_| Err("panicked; the message is above".to_owned()))
        };
        let work = || {
            let mut executed = 0u32;
            let mut failed = Vec::new();
            loop {
                let offset = next.fetch_add(1, Ordering::Relaxed);
                if offset >= self.count.get() {
                    return (executed, failed);
                }
                let seed = self.start + u64::from(offset);
                executed += 1;
                if let Err(error) = run_seed(seed) {
                    failed.push((seed, error));
                }
            }
        };
        let shards: Vec<_> = thread::scope(|scope| {
            let handles: Vec<_> = (0..workers).map(|_| scope.spawn(work)).collect();
            handles.into_iter().map(thread::ScopedJoinHandle::join).collect()
        });
        let mut failures = Failures::default();
        let mut failed = Vec::new();
        for shard in shards {
            match shard {
                Ok((executed, shard_failed)) => {
                    failures.executed += executed;
                    failed.extend(shard_failed);
                }
                Err(_) => failures.lines.push(format!("{track}: a worker thread stopped")),
            }
        }
        failed.sort();
        failures.failed_seeds = failed.len();
        for (seed, error) in failed.into_iter().take(MAX_REPORTED_FAILURES) {
            // Run the seed again, alone, to tell a defect from an effect of machine load.
            let repeats = run_seed(seed).is_err();
            let trials = self.trials;
            failures.lines.push(format!(
                "DST-FAILURE track={track} seed={seed} trials={trials} repeats={repeats} \
                 replay=\"cargo xtask dst --profile bounded --start-seed {seed} --seeds 1 \
                 --trials {trials} --filter 'test(=seed_window::{track})'\" error={error}"
            ));
        }
        failures
    }

    /// Write the proof that `track` ran this whole window and record whether it passed or failed.
    fn write_receipt(self, dir: &Path, track: &str, status: ReceiptStatus) -> Result<(), String> {
        let Self { start, count, trials } = self;
        fs::write(
            dir.join(format!("{track}.receipt")),
            format!(
                "start_seed={start} seeds={count} trials={trials} status={}\n",
                status.as_str()
            ),
        )
        .map_err(|err| format!("{track}: cannot write the receipt: {err}"))
    }
}

/// What one track observed over a window.
#[derive(Debug, Default, PartialEq, Eq)]
struct Failures {
    executed: u32,
    failed_seeds: usize,
    lines: Vec<String>,
}

fn maybe_write_receipt(
    window: RequestedWindow,
    receipt_dir: Option<&Path>,
    track: &str,
    status: ReceiptStatus,
) -> Result<(), String> {
    match receipt_dir {
        Some(dir) => window.write_receipt(dir, track, status),
        None => Ok(()),
    }
}

fn run_track_with_receipt_dir(
    track: &str,
    window: RequestedWindow,
    receipt_dir: Option<&Path>,
    check: impl Fn(u64, usize) -> Result<(), String> + Sync,
    check_window: impl FnOnce(u32) -> Result<(), String>,
) -> Result<(), String> {
    let failures = window.run(track, check);
    if !failures.lines.is_empty() || failures.executed != window.count.get() {
        let mut msg = format!(
            "{track}: {} of {} seeds failed ({} ran)\n{}",
            failures.failed_seeds,
            window.count,
            failures.executed,
            failures.lines.join("\n")
        );
        if failures.executed == window.count.get()
            && let Err(receipt_err) =
                maybe_write_receipt(window, receipt_dir, track, ReceiptStatus::Failed)
        {
            msg.push('\n');
            msg.push_str(&receipt_err);
        }
        return Err(msg);
    }
    if let Err(error) = check_window(window.count.get()) {
        let RequestedWindow { start, count, trials } = window;
        let mut msg = format!(
            "DST-FAILURE track={track} start_seed={start} seeds={count} trials={trials} \
             replay=\"cargo xtask dst --profile bounded --start-seed {start} --seeds {count} \
             --trials {trials} --filter 'test(=seed_window::{track})'\" error={error}"
        );
        if let Err(receipt_err) =
            maybe_write_receipt(window, receipt_dir, track, ReceiptStatus::Failed)
        {
            msg.push('\n');
            msg.push_str(&receipt_err);
        }
        return Err(msg);
    }
    maybe_write_receipt(window, receipt_dir, track, ReceiptStatus::Passed)
}

/// Run `check` for each seed, then `check_window` one time, and write a receipt
/// whenever every seed in the requested window executed (whether passing or failing).
fn run_track(
    track: &str,
    check: impl Fn(u64, usize) -> Result<(), String> + Sync,
    check_window: impl FnOnce(u32) -> Result<(), String>,
) -> Result<(), String> {
    let window = RequestedWindow::from_env()?;
    let receipt_dir = env::var_os(RECEIPT_DIR_VAR);
    run_track_with_receipt_dir(
        track,
        window,
        receipt_dir.as_deref().map(Path::new),
        check,
        check_window,
    )
}

fn check<T, E: Debug>(result: Result<T, E>) -> Result<(), String> {
    result.map(drop).map_err(|err| format!("{err:?}"))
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
    log_creation => |seed, _| check(run_log_creation_chaos(seed));
    atlas_routing_contract => |seed, _| check(crate::atlas_contracts::check_routing_seed(seed));
    atlas_worlds => |seed, _| check(crate::atlas_contracts::check_world_seed(seed));
    cli_stop_contract => |seed, _| check(crate::cli_stop_contract::check_seed(seed));
    durable_worlds => |seed, _| check(crate::durable_world::check_seed(seed));
    full_disk => |seed, _| check(crate::enospc::check_seed(seed));
    gemini_wire => |seed, _| check(crate::gemini_chaos::check_seed(seed));
    http_transport => |seed, _| check(crate::transport_contract::check_seed(seed));
    kernel_commands => |seed, _| check(crate::kernel_fuzz::check_command_seed(seed));
    kernel_targeted_model => |seed, _| check(crate::kernel_fuzz::check_targeted_seed(seed));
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
    clock_deadline => |seed, _| check(run_clock_deadline_and_stop_contract_track(seed));
    port_lifecycle => |seed, _| check(run_port_lifecycle_and_orphan_drain_track(seed));
    ordered_reports => |seed, _| check(run_ordered_reports_and_cancel_token_track(seed));
    coordinator_misuse => |seed, _| {
        check(run_coordinator_misuse_and_runtime_faults_track(seed))
    };
    provider_json => |seed, _| check(run_provider_json_edge_track(seed));
    plan_grammar => |seed, _| check(run_plan_grammar_and_hostile_yaml_track(seed));
    plan_dag_context => |seed, _| check(run_plan_dag_context_oracle_track(seed));
    atlas_routing => |seed, _| check(run_atlas_combinator_and_routing_track(seed));
}

mod requested_window {
    use super::*;

    fn window(start: u64, count: u32, trials: u8) -> Option<RequestedWindow> {
        Some(RequestedWindow {
            start,
            count: NonZeroU32::new(count)?,
            trials: NonZeroU8::new(trials)?,
        })
    }

    #[test]
    fn parses_a_whole_window_or_none() {
        assert_eq!(RequestedWindow::parse(None, None, None), Ok(RequestedWindow::DEFAULT));
        assert_eq!(
            RequestedWindow::parse(Some("5000"), Some("25"), Some("8")).ok(),
            window(5000, 25, 8)
        );
        assert_eq!(
            RequestedWindow::parse(Some("0"), Some("100000"), Some("64")).ok(),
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
                RequestedWindow::parse(start, count, trials).is_err(),
                "accepted {start:?} {count:?} {trials:?}"
            );
        }
        assert!(
            RequestedWindow::parse(Some("18446744073709551615"), Some("1"), Some("1")).is_ok(),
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
        let inside = window(5000, 25, 8).map(|w| w.run("planted", defect));
        assert!(inside.as_ref().is_some_and(|f| f.executed == 25 && f.failed_seeds == 2));
        let lines = inside.map_or_default(|f| f.lines);
        assert!(lines.first().is_some_and(|line| {
            line.starts_with("DST-FAILURE track=planted seed=5003 trials=8 repeats=true ")
                && line.contains("--start-seed 5003 --seeds 1 --trials 8")
                && line.ends_with("error=planted")
        }));
        assert!(lines.get(1).is_some_and(|line| line.contains(" seed=5007 ")));

        let outside = window(5008, 25, 8).map(|w| w.run("planted", defect));
        assert_eq!(outside, Some(Failures { executed: 25, ..Failures::default() }));
    }

    #[test]
    fn runs_each_seed_one_time_with_the_requested_trials() {
        let calls = Mutex::new(Vec::new());
        let result = window(5000, 25, 8).map(|w| {
            w.run("planted", |seed, trials| {
                calls.lock().map(|mut calls| calls.push((seed, trials))).map_err(|e| e.to_string())
            })
        });
        assert_eq!(result, Some(Failures { executed: 25, ..Failures::default() }));
        let mut calls = calls.into_inner().unwrap_or_default();
        calls.sort_unstable();
        assert_eq!(calls, (5000..5025).map(|seed| (seed, 8)).collect::<Vec<_>>());
    }

    #[test]
    fn reports_a_failure_that_does_not_repeat() {
        let calls = AtomicU32::new(0);
        let once = window(7, 1, 1).map(|w| {
            w.run("planted", |_, _| match calls.fetch_add(1, Ordering::Relaxed) {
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
                    .env(START_SEED_VAR, "5000")
                    .env(SEED_COUNT_VAR, count)
                    .env(TRIALS_VAR, "8")
                    .env(RECEIPT_DIR_VAR, &dir)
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
        assert_eq!(
            receipt.ok(),
            Some("start_seed=5000 seeds=3 trials=8 status=passed\n".to_owned())
        );
    }

    #[test]
    fn limits_the_reported_failures_but_counts_them_all() {
        let all = window(1, 50, 1).map(|w| w.run("planted", |_, _| Err("planted".to_owned())));
        assert!(all.is_some_and(|f| {
            f.executed == 50 && f.failed_seeds == 50 && f.lines.len() == MAX_REPORTED_FAILURES
        }));
    }

    #[test]
    fn a_receipt_states_the_window_and_status() {
        let dir = env::temp_dir().join(format!("symbiote-sim-receipt-{}", std::process::id()));
        assert!(fs::create_dir_all(&dir).is_ok());
        let passed_written =
            window(5000, 25, 8).map(|w| w.write_receipt(&dir, "planted_ok", ReceiptStatus::Passed));
        let passed_receipt = fs::read_to_string(dir.join("planted_ok.receipt"));
        let failed_written = window(5000, 25, 8)
            .map(|w| w.write_receipt(&dir, "planted_fail", ReceiptStatus::Failed));
        let failed_receipt = fs::read_to_string(dir.join("planted_fail.receipt"));
        assert!(fs::remove_dir_all(&dir).is_ok());
        assert_eq!(passed_written, Some(Ok(())));
        assert_eq!(
            passed_receipt.ok(),
            Some("start_seed=5000 seeds=25 trials=8 status=passed\n".to_owned())
        );
        assert_eq!(failed_written, Some(Ok(())));
        assert_eq!(
            failed_receipt.ok(),
            Some("start_seed=5000 seeds=25 trials=8 status=failed\n".to_owned())
        );
        assert!(
            window(1, 1, 1)
                .is_some_and(|w| w.write_receipt(&dir, "planted", ReceiptStatus::Passed).is_err())
        );
    }

    #[test]
    fn a_failed_track_writes_a_failed_receipt_after_finishing_the_window() {
        let dir = env::temp_dir().join(format!("symbiote-sim-fail-receipt-{}", std::process::id()));
        assert!(fs::create_dir_all(&dir).is_ok());
        let win = window(5000, 4, 2);

        let seed_err = win.map(|w| {
            run_track_with_receipt_dir(
                "seed_fail_track",
                w,
                Some(&dir),
                |seed, _| if seed == 5002 { Err("planted".to_owned()) } else { Ok(()) },
                |_| Ok(()),
            )
        });
        assert!(seed_err.as_ref().is_some_and(|res| {
            res.as_ref().is_err_and(|msg| msg.contains("DST-FAILURE track=seed_fail_track"))
        }));
        assert_eq!(
            fs::read_to_string(dir.join("seed_fail_track.receipt")).ok(),
            Some("start_seed=5000 seeds=4 trials=2 status=failed\n".to_owned())
        );

        let window_err = win.map(|w| {
            run_track_with_receipt_dir(
                "window_fail_track",
                w,
                Some(&dir),
                |_, _| Ok(()),
                |_| Err("too few faults".to_owned()),
            )
        });
        assert!(window_err.as_ref().is_some_and(|res| {
            res.as_ref().is_err_and(|msg| msg.contains("DST-FAILURE track=window_fail_track"))
        }));
        assert_eq!(
            fs::read_to_string(dir.join("window_fail_track.receipt")).ok(),
            Some("start_seed=5000 seeds=4 trials=2 status=failed\n".to_owned())
        );

        assert!(fs::remove_dir_all(&dir).is_ok());
    }
}
