//! Shared seed-window parser, parallel runner, and receipt writer for DST tracks.
//!
//! Both `crates/symbiote-sim` and `apps/symbiote` DST tracks read the same
//! `SYMBIOTE_DST_*` environment variables, execute each seed in the requested
//! window, format `DST-FAILURE` replay lines identically, and write one receipt
//! per passing track proving the window that executed.

use std::env;
use std::fs;
use std::num::{NonZeroU8, NonZeroU32};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;
use std::sync::atomic::{AtomicU32, Ordering};
use std::thread;

use symbiote_runtime::ClockPort;

/// Environment variable naming the first seed in the requested DST window.
pub const DST_START_SEED_ENV: &str = "SYMBIOTE_DST_START_SEED";

/// Environment variable naming the number of consecutive seeds in the window.
pub const DST_SEED_COUNT_ENV: &str = "SYMBIOTE_DST_SEED_COUNT";

/// Environment variable naming the confluence trial count per seed.
pub const DST_CONFLUENCE_TRIALS_ENV: &str = "SYMBIOTE_DST_CONFLUENCE_TRIALS";

/// Environment variable naming the directory where passing tracks write receipts.
pub const DST_RECEIPT_DIR_ENV: &str = "SYMBIOTE_DST_RECEIPT_DIR";

/// Upper bound on seeds in one window, equal to the `cargo xtask dst --seeds` bound.
pub const MAX_DST_SEED_COUNT: u32 = 100_000;

/// Upper bound on confluence trials, equal to the `cargo xtask dst --trials` bound.
pub const MAX_DST_CONFLUENCE_TRIALS: u8 = 64;

/// Upper bound on worker threads that share one track's window.
const MAX_WINDOW_WORKERS: u32 = 4;

/// Upper bound on individual failing seeds reported per track.
pub const MAX_REPORTED_DST_FAILURES: usize = 8;

/// Seeds `start..start + count`, each checked with `trials` confluence trials.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RequestedSeedWindow {
    start: u64,
    count: NonZeroU32,
    trials: NonZeroU8,
}

impl RequestedSeedWindow {
    /// Default bounded window for ordinary test runs that request no window.
    pub const DEFAULT: Self =
        Self { start: 1, count: NonZeroU32::MIN.saturating_add(1), trials: NonZeroU8::MIN };

    /// Return the first seed in the window.
    #[must_use]
    pub const fn start(self) -> u64 {
        self.start
    }

    /// Return the non-zero number of consecutive seeds in the window.
    #[must_use]
    pub const fn count(self) -> NonZeroU32 {
        self.count
    }

    /// Return the non-zero confluence trial count per seed.
    #[must_use]
    pub const fn trials(self) -> NonZeroU8 {
        self.trials
    }

    /// Construct a validated seed window within `cargo xtask dst` bounds.
    ///
    /// # Errors
    ///
    /// Returns an error if `count` exceeds [`MAX_DST_SEED_COUNT`], `trials`
    /// exceeds [`MAX_DST_CONFLUENCE_TRIALS`], or `start + count - 1` overflows
    /// `u64`.
    pub fn try_new(start: u64, count: NonZeroU32, trials: NonZeroU8) -> Result<Self, String> {
        if count.get() > MAX_DST_SEED_COUNT {
            return Err(format!("{DST_SEED_COUNT_ENV}=`{count}`: more than {MAX_DST_SEED_COUNT}"));
        }
        if trials.get() > MAX_DST_CONFLUENCE_TRIALS {
            return Err(format!(
                "{DST_CONFLUENCE_TRIALS_ENV}=`{trials}`: more than {MAX_DST_CONFLUENCE_TRIALS}"
            ));
        }
        if start.checked_add(u64::from(count.get() - 1)).is_none() {
            return Err(format!("{DST_START_SEED_ENV}=`{start}`: the window passes the last seed"));
        }
        Ok(Self { start, count, trials })
    }

    /// Parse a requested window where all three values are present or none is.
    ///
    /// # Errors
    ///
    /// Returns an error if only a subset of values is provided, any value fails
    /// to parse, or any bound in [`Self::try_new`] is violated.
    pub fn parse(
        start: Option<&str>,
        count: Option<&str>,
        trials: Option<&str>,
    ) -> Result<Self, String> {
        let (start, count, trials) = match (start, count, trials) {
            (None, None, None) => return Ok(Self::DEFAULT),
            (Some(start), Some(count), Some(trials)) => (start, count, trials),
            _ => {
                return Err(format!(
                    "set all of {DST_START_SEED_ENV}, {DST_SEED_COUNT_ENV}, and {DST_CONFLUENCE_TRIALS_ENV}, or none"
                ));
            }
        };
        let parsed_start =
            start.parse().map_err(|err| format!("{DST_START_SEED_ENV}=`{start}`: {err}"))?;
        let parsed_count =
            count.parse().map_err(|err| format!("{DST_SEED_COUNT_ENV}=`{count}`: {err}"))?;
        let parsed_trials = trials
            .parse()
            .map_err(|err| format!("{DST_CONFLUENCE_TRIALS_ENV}=`{trials}`: {err}"))?;
        Self::try_new(parsed_start, parsed_count, parsed_trials)
    }

    /// Read and validate the requested window using `lookup` for environment variables.
    ///
    /// # Errors
    ///
    /// Returns an error if any variable is non-UTF-8 or fails [`Self::parse`].
    pub fn from_env_with<F>(lookup: F) -> Result<Self, String>
    where
        F: Fn(&str) -> Result<String, env::VarError>,
    {
        Self::from_env_dyn(&lookup)
    }

    fn from_env_dyn(
        lookup: &dyn Fn(&str) -> Result<String, env::VarError>,
    ) -> Result<Self, String> {
        let read = |name: &str| match lookup(name) {
            Ok(value) => Ok(Some(value)),
            Err(env::VarError::NotPresent) => Ok(None),
            Err(err @ env::VarError::NotUnicode(_)) => Err(format!("{name}: {err}")),
        };
        let start = read(DST_START_SEED_ENV)?;
        let count = read(DST_SEED_COUNT_ENV)?;
        let trials = read(DST_CONFLUENCE_TRIALS_ENV)?;
        Self::parse(start.as_deref(), count.as_deref(), trials.as_deref())
    }

    /// Read and validate the requested window from the current process environment.
    ///
    /// # Errors
    ///
    /// Returns an error if any `SYMBIOTE_DST_*` variable is non-UTF-8, partial,
    /// malformed, or out of range.
    pub fn from_env() -> Result<Self, String> {
        Self::from_env_with(|name| env::var(name))
    }

    /// Format the receipt payload proving this window executed in `elapsed_ms` milliseconds.
    #[must_use]
    pub fn format_receipt(self, elapsed_ms: u64) -> String {
        let Self { start, count, trials } = self;
        format!("start_seed={start} seeds={count} trials={trials} elapsed_ms={elapsed_ms}\n")
    }

    /// Write the proof receipt that `track` ran this whole window in `elapsed_ms` milliseconds.
    ///
    /// # Errors
    ///
    /// Returns an error if the receipt file cannot be written inside `dir`.
    pub fn write_receipt(self, dir: &Path, track: &str, elapsed_ms: u64) -> Result<(), String> {
        fs::write(dir.join(format!("{track}.receipt")), self.format_receipt(elapsed_ms))
            .map_err(|err| format!("{track}: cannot write the receipt: {err}"))
    }

    /// Run `check` for every seed in the window, measuring elapsed time through `clock`,
    /// and report each seed that fails or panics.
    #[must_use]
    pub fn run_seeds(
        self,
        track: &str,
        clock: &dyn ClockPort,
        check: impl Fn(u64, usize) -> Result<(), String> + Sync,
    ) -> SeedWindowFailures {
        self.run_seeds_dyn(track, clock, &check)
    }

    fn run_seeds_dyn(
        self,
        track: &str,
        clock: &dyn ClockPort,
        check: &(dyn Fn(u64, usize) -> Result<(), String> + Sync),
    ) -> SeedWindowFailures {
        let started = clock.now();
        let next = AtomicU32::new(0);
        let workers = self.count.get().min(MAX_WINDOW_WORKERS);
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
        let mut shards: Vec<(u32, Vec<(u64, String)>)> =
            (0..workers).map(|_| (0, Vec::new())).collect();
        thread::scope(|scope| {
            for slot in &mut shards {
                drop(scope.spawn(|| {
                    *slot = work();
                }));
            }
        });
        let mut failures = SeedWindowFailures::default();
        let mut failed = Vec::new();
        for (executed, shard_failed) in shards {
            failures.executed += executed;
            failed.extend(shard_failed);
        }
        failed.sort();
        failures.failed_seeds = failed.len();
        for (seed, error) in failed.into_iter().take(MAX_REPORTED_DST_FAILURES) {
            // Run the seed again, alone, to tell a defect from an effect of machine load.
            let repeats = run_seed(seed).is_err();
            let trials = self.trials;
            failures.lines.push(format!(
                "DST-FAILURE track={track} seed={seed} trials={trials} repeats={repeats} \
                 replay=\"cargo xtask dst --profile bounded --start-seed {seed} --seeds 1 \
                 --trials {trials} --filter 'test(=seed_window::{track})'\" error={error}"
            ));
        }
        failures.elapsed_ms = clock.now().saturating_duration_since(started);
        failures
    }
}

/// Outcome summary observed by one track across a [`RequestedSeedWindow`].
#[derive(Debug, Default, PartialEq, Eq)]
pub struct SeedWindowFailures {
    /// Total number of seeds executed in the window.
    pub executed: u32,
    /// Total number of seeds that failed or panicked.
    pub failed_seeds: usize,
    /// Measured duration of the track sweep in milliseconds via [`ClockPort`].
    pub elapsed_ms: u64,
    /// Formatted `DST-FAILURE` lines for up to [`MAX_REPORTED_DST_FAILURES`] failing seeds.
    pub lines: Vec<String>,
}

/// Run `check` for each seed in the window read via `lookup`, run `check_window`
/// once across the completed window, and write a receipt if `receipt_dir` is set.
///
/// # Errors
///
/// Returns an error if window parsing fails, any seed fails or panics,
/// `check_window` fails, or writing the receipt fails.
pub fn run_seed_window_track_with_env<F, C, W>(
    lookup: F,
    receipt_dir: Option<&Path>,
    track: &str,
    clock: &dyn ClockPort,
    check: C,
    mut check_window: W,
) -> Result<(), String>
where
    F: Fn(&str) -> Result<String, env::VarError>,
    C: Fn(u64, usize) -> Result<(), String> + Sync,
    W: FnMut(u32) -> Result<(), String>,
{
    run_seed_window_track_dyn(&lookup, receipt_dir, track, clock, &check, &mut check_window)
}

fn run_seed_window_track_dyn(
    lookup: &dyn Fn(&str) -> Result<String, env::VarError>,
    receipt_dir: Option<&Path>,
    track: &str,
    clock: &dyn ClockPort,
    check: &(dyn Fn(u64, usize) -> Result<(), String> + Sync),
    check_window: &mut dyn FnMut(u32) -> Result<(), String>,
) -> Result<(), String> {
    let window = RequestedSeedWindow::from_env_dyn(lookup)?;
    let failures = window.run_seeds_dyn(track, clock, check);
    if !failures.lines.is_empty() {
        return Err(format!(
            "{track}: {} of {} seeds failed ({} ran)\n{}",
            failures.failed_seeds,
            window.count(),
            failures.executed,
            failures.lines.join("\n")
        ));
    }
    check_window(window.count().get()).map_err(|error| {
        let start = window.start();
        let count = window.count();
        let trials = window.trials();
        format!(
            "DST-FAILURE track={track} start_seed={start} seeds={count} trials={trials} \
             replay=\"cargo xtask dst --profile bounded --start-seed {start} --seeds {count} \
             --trials {trials} --filter 'test(=seed_window::{track})'\" error={error}"
        )
    })?;
    match receipt_dir {
        Some(dir) => window.write_receipt(dir, track, failures.elapsed_ms),
        None => Ok(()),
    }
}

#[cfg(test)]
#[path = "../tests/unit/seed_window.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/seed_window.rs"]
mod proptests;
