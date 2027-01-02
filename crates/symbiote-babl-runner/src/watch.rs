//! Local post-push and continuous-exploration `sym watch` listener over immutable detached Git worktrees.
//!
//! Polls a configured local Git ref (default `main`) using injectable
//! [`ProcessRunner`], [`ClockPort`], [`TempIdPort`], and [`DrainWaitPort`]
//! seams. For each commit OID, pins an immutable detached worktree with an
//! isolated `CARGO_TARGET_DIR`, executes budgeted verification and continuous
//! exploration passes (`cargo xtask verify`, windowed `cargo xtask dst`,
//! periodic `cargo xtask dst-cov` plateau probes, and diff-scoped
//! `cargo xtask dst-mutants`), persists per-commit seed cursors (attaching
//! `seed_window` strictly to the final emitted signal of a completed sweep so
//! a mid-sweep kill, power loss, or failed append re-executes the window on
//! restart—harmlessly re-logging any earlier flushed failure witnesses rather
//! than silently losing remaining failures) and coverage readings inside the
//! append-only `babl-f` JSONL signal log, enforces strict per-pass and
//! per-cycle wall-clock budgets, preempts cleanly when a newer commit arrives
//! mid-cycle, and removes scratch worktrees deterministically on startup,
//! preemption, and exit.

use core::fmt::Write as _;
use core::num::{NonZeroU8, NonZeroU16, NonZeroU32};
use core::sync::atomic::{AtomicBool, Ordering};
use core::time::Duration;
use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};

#[cfg(verus_keep_ghost)]
use vstd::prelude::{Seq, int, nat};

use serde_json::json;
use symbiote_adapter_cli::{
    ChildEnvPolicy, CliTimeoutSecs, CommandArg, CommandArgs, CommandSpec, CommandStdin,
    ProcessError, ProcessFailure, ProcessOutput, ProcessRunner, ProgramName, SharedBuildCacheMode,
    WorkingDir, short_command_arg, static_command_arg,
};
use symbiote_babl::{
    AffectedCrates, CausalParents, ClaimStatus, CrateName, FormatVersion, GitOid, LinkedTags,
    MutantSpec, ObservationPayload, PreventionLayer, ReproWitness, RequirementTag, SignalBody,
    SignalEvent, SignalEventParams, SignalLog, SignalSource, SignalSummary, WorkStratum,
};
use symbiote_event_log::{EventCapacity, EventId};
use symbiote_kernel::{ArtifactDigest, ArtifactDigestError, PathText};
use symbiote_runtime::sync_probe::sync_all;
use symbiote_runtime::{ClockPort, DrainWaitKind, DrainWaitPort, TempIdPort};

use crate::babl_f::{LockedBablSignalLog, LockedSignalLogOps};
use crate::error::RunnerError;
use crate::types::{
    ExclusiveFileGuard, LockedAppendOps, LockedAppendResult, LockedTailRepairOps, OutputFormat,
    PollIntervalMs, SeedCount, append_locked_file, committed_jsonl_prefix_utf8,
    load_and_repair_locked_jsonl, lock_signal_log_file, read_and_repair_locked_jsonl_with_io,
};

/// Subdirectory name under the system temporary directory holding per-repository `sym watch` scratch roots.
pub const WATCH_SCRATCH_ROOT_DIR_NAME: &str = "symbiote-watch";

/// Lock file name held exclusively inside a `sym watch` scratch directory for the full run.
pub const WATCH_SCRATCH_LOCK_FILE_NAME: &str = ".symbiote-watch.lock";

/// Prefix for scratch detached worktree directories created under `scratch_dir`.
pub const WATCH_WORKTREE_PREFIX: &str = "symbiote-watch-wt-";

/// Prefix for isolated `CARGO_TARGET_DIR` directories created under `scratch_dir`.
pub const WATCH_TARGET_PREFIX: &str = "symbiote-watch-target-";

/// Subdirectory name under the repository's common Git directory holding Symbiote durable files.
pub const WATCH_SIGNAL_LOG_DIR_NAME: &str = "symbiote";

/// Default file name of the append-only `babl-f` JSONL signal log inside `<git-common-dir>/symbiote/`.
pub const WATCH_SIGNAL_LOG_FILE_NAME: &str = "babl-f-signals.jsonl";

/// Directory name next to the signal log storing bounded content-addressed pass outputs.
pub const WATCH_ARTIFACTS_DIR_NAME: &str = "artifacts";

/// Canonical Gherkin requirement tag attached to [`ReproWitness::DstSeed`] witnesses.
pub const WATCH_DST_FAILURE_TAG: &str = "@SIM-30";

/// Truncation marker inserted between preserved head and tail segments of oversized pass outputs.
const WATCH_OUTPUT_TRUNCATION_MARKER: &str = "\n...[truncated]...\n";

/// Bounded per-pass wall-clock budget in seconds (`1..=3_600`), aliasing [`CliTimeoutSecs`].
pub type WatchPassBudgetSecs = CliTimeoutSecs;

const _: () = assert!(MAX_SIGNAL_SUMMARY_BYTES == symbiote_babl::MAX_SIGNAL_SUMMARY_BYTES);

verin::verus! {
    /// Default Git ref watched by `sym watch` (`"main"`).
    pub const DEFAULT_WATCH_REF: &str = "main";

    /// Default repository path watched by `sym watch` (`"."`).
    pub const DEFAULT_WATCH_REPO: &str = ".";

    /// Default poll interval in milliseconds between watch cycles (`2_000`).
    pub const DEFAULT_WATCH_POLL_MS: u16 = 2_000;

    /// Default per-pass wall-clock budget in seconds (`300`).
    pub const DEFAULT_WATCH_PASS_BUDGET_SECS: u16 = 300;

    /// Default timeout in seconds for common Git directory discovery (`30`).
    pub const DEFAULT_GIT_DISCOVERY_TIMEOUT_SECS: u16 = 30;

    /// Maximum per-pass wall-clock budget in seconds (`3_600`).
    pub const MAX_WATCH_PASS_BUDGET_SECS: u16 = 3_600;

    /// Default bounded DST seed count executed per commit (`25`).
    pub const DEFAULT_WATCH_DST_SEEDS: u32 = 25;

    /// Default initial verification pass budget per commit (`2`: static verify and bounded DST).
    pub const DEFAULT_WATCH_MAX_PASSES: u8 = 2;

    /// Maximum initial verification pass budget per commit (`4`: verify, DST, coverage probe, mutants probe).
    pub const MAX_WATCH_PASSES: u8 = 4;

    /// Maximum bounded poll cycles (`100_000`).
    pub const MAX_WATCH_CYCLES: u32 = 100_000;

    /// Maximum DST seed-window cadence for periodic coverage and mutation probes (`10_000`).
    pub const MAX_WATCH_PROBE_CADENCE: u16 = 10_000;

    /// Maximum per-cycle wall-clock exploration budget in milliseconds (`86_400_000`, 24 hours).
    pub const MAX_WATCH_WINDOW_BUDGET_MS: u32 = 86_400_000;

    /// Maximum persisted starting seed cursor per commit (`1_000_000_000`).
    pub const MAX_SEED_CURSOR: u64 = 1_000_000_000;

    /// Dedicated `EventLog` producer identifier for local `sym watch` signals (`7`).
    pub const WATCH_PRODUCER_ID: u16 = 7;

    /// Maximum byte length of one persisted `sym watch` pass output artifact (`256 KiB`).
    pub const MAX_WATCH_PASS_OUTPUT_BYTES: usize = 256 * 1024;

    /// Maximum distinct `DST-FAILURE` diagnostics parsed from one failed sweep (`64`).
    pub const MAX_PARSED_DST_FAILURES: usize = 64;

    /// Maximum byte length of one formatted `SignalSummary` emitted by `sym watch` (`512`).
    pub const MAX_SIGNAL_SUMMARY_BYTES: usize = 512;

    /// Maximum consecutive `HarnessFailed` attempts permitted on one commit's
    /// seed window before `sym watch` stops retrying that commit until a newer
    /// commit arrives (`3`).
    pub const MAX_CONSECUTIVE_HARNESS_FAILURES: u8 = 3;

    /// Compute bounded `(head_budget, tail_budget)` byte budgets around a truncation
    /// marker of `marker_len` bytes inside `max_bytes`, returning `None` when
    /// `max_bytes <= marker_len`. Prioritizes the tail so trailing `DST-FAILURE`
    /// lines survive verbose build logs.
    #[inline]
    #[must_use]
    pub const fn bounded_output_split_budgets(
        max_bytes: usize,
        marker_len: usize,
    ) -> (out: Option<(usize, usize)>)
        ensures
            (max_bytes <= marker_len) <==> out is None,
            out matches Some((head, tail)) ==> (
                head + marker_len + tail == max_bytes
                && tail >= head
            ),
    {
        if max_bytes <= marker_len {
            return None;
        }
        let avail = max_bytes - marker_len;
        let head = avail / 4;
        let tail = avail - head;
        Some((head, tail))
    }

    /// Formal proof that every `sym watch` default constant lies strictly within
    /// its corresponding `verin` domain bound and that `MAX_SEED_CURSOR + 100_000`
    /// never overflows `u64`.
    pub(crate) proof fn lemma_watch_defaults_in_bounds()
        ensures
            1 <= DEFAULT_WATCH_POLL_MS && DEFAULT_WATCH_POLL_MS <= 60_000,
            1 <= DEFAULT_WATCH_PASS_BUDGET_SECS
                && DEFAULT_WATCH_PASS_BUDGET_SECS <= MAX_WATCH_PASS_BUDGET_SECS,
            1 <= DEFAULT_GIT_DISCOVERY_TIMEOUT_SECS
                && DEFAULT_GIT_DISCOVERY_TIMEOUT_SECS <= MAX_WATCH_PASS_BUDGET_SECS,
            1 <= DEFAULT_WATCH_DST_SEEDS && DEFAULT_WATCH_DST_SEEDS <= 100_000,
            1 <= DEFAULT_WATCH_MAX_PASSES && DEFAULT_WATCH_MAX_PASSES <= MAX_WATCH_PASSES,
            1 <= MAX_WATCH_CYCLES && MAX_WATCH_CYCLES <= 100_000,
            1 <= MAX_WATCH_PROBE_CADENCE && MAX_WATCH_PROBE_CADENCE <= 10_000,
            1 <= MAX_WATCH_WINDOW_BUDGET_MS && MAX_WATCH_WINDOW_BUDGET_MS <= 86_400_000,
            1 <= WATCH_PRODUCER_ID && WATCH_PRODUCER_ID <= 65_535,
            1 <= MAX_WATCH_PASS_OUTPUT_BYTES && MAX_WATCH_PASS_OUTPUT_BYTES <= 262_144,
            1 <= MAX_PARSED_DST_FAILURES && MAX_PARSED_DST_FAILURES <= 64,
            1 <= MAX_SIGNAL_SUMMARY_BYTES && MAX_SIGNAL_SUMMARY_BYTES <= 512,
            1 <= MAX_CONSECUTIVE_HARNESS_FAILURES && MAX_CONSECUTIVE_HARNESS_FAILURES <= 10,
            MAX_SEED_CURSOR + 100_000 <= u64::MAX,
    {
    }

    /// Result of bounded round-robin selection across per-track printed failure counts.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct RoundRobinSelection {
        /// Ordered `(track_index, failure_index_within_track)` picks selected round-robin.
        pub picks: Vec<(usize, usize)>,
        /// Number of failures selected from each track (`taken_per_track.len() == track_counts.len()`).
        pub taken_per_track: Vec<usize>,
        /// Total printed failures across all tracks (saturated at `usize::MAX`).
        pub total_printed: usize,
        /// Printed failures omitted beyond the selection limit (`total_printed - picks.len()`).
        pub omitted_count: usize,
    }

    /// Exact natural-number sum of the first `n` elements of `counts`.
    pub open spec fn spec_sum_counts(counts: Seq<usize>, n: int) -> nat
        decreases n,
    {
        if n <= 0 {
            0
        } else {
            spec_sum_counts(counts, n - 1) + counts[n - 1] as nat
        }
    }

    /// Saturated `usize` sum of the first `n` elements of `counts`.
    pub open spec fn spec_saturated_sum_counts(counts: Seq<usize>, n: int) -> usize {
        let total = spec_sum_counts(counts, n);
        if total <= usize::MAX as nat {
            total as usize
        } else {
            usize::MAX
        }
    }

    /// Number of failures selected from a track with `count` printed failures after
    /// `full_rounds` completed rounds plus an optional visit in round `full_rounds`.
    pub open spec fn spec_round_robin_taken_at(
        count: usize,
        full_rounds: nat,
        visited_in_partial: bool,
    ) -> nat {
        let rounds = if visited_in_partial { full_rounds + 1 } else { full_rounds };
        if (count as nat) < rounds {
            count as nat
        } else {
            rounds
        }
    }

    /// Exact count of picks emitted across tracks `0..n` after `full_rounds` completed
    /// rounds plus tracks `0..partial_cursor` in round `full_rounds`.
    pub open spec fn spec_round_robin_prefix_sum(
        counts: Seq<usize>,
        full_rounds: nat,
        partial_cursor: int,
        n: int,
    ) -> nat
        decreases n,
    {
        if n <= 0 {
            0
        } else {
            spec_round_robin_prefix_sum(counts, full_rounds, partial_cursor, n - 1)
                + spec_round_robin_taken_at(
                    counts[n - 1],
                    full_rounds,
                    (n - 1) < partial_cursor,
                )
        }
    }

    proof fn lemma_round_robin_prefix_sum_zero(counts: Seq<usize>, n: int)
        requires
            0 <= n <= counts.len(),
        ensures
            spec_round_robin_prefix_sum(counts, 0, 0, n) == 0,
        decreases n,
    {
        if n > 0 {
            lemma_round_robin_prefix_sum_zero(counts, n - 1);
        }
    }

    proof fn lemma_round_robin_prefix_sum_cursor_ge_n(
        counts: Seq<usize>,
        full_rounds: nat,
        c1: int,
        c2: int,
        n: int,
    )
        requires
            0 <= n <= counts.len(),
            n <= c1,
            n <= c2,
        ensures
            spec_round_robin_prefix_sum(counts, full_rounds, c1, n)
                == spec_round_robin_prefix_sum(counts, full_rounds, c2, n),
        decreases n,
    {
        if n > 0 {
            lemma_round_robin_prefix_sum_cursor_ge_n(counts, full_rounds, c1, c2, n - 1);
        }
    }

    proof fn lemma_round_robin_prefix_sum_advance_cursor(
        counts: Seq<usize>,
        full_rounds: nat,
        t: int,
        n: int,
    )
        requires
            0 <= t < n <= counts.len(),
        ensures
            spec_round_robin_prefix_sum(counts, full_rounds, t + 1, n)
                == spec_round_robin_prefix_sum(counts, full_rounds, t, n)
                    + if full_rounds < counts[t] as nat { 1nat } else { 0nat },
        decreases n,
    {
        if n > t + 1 {
            lemma_round_robin_prefix_sum_advance_cursor(counts, full_rounds, t, n - 1);
        } else {
            lemma_round_robin_prefix_sum_cursor_ge_n(counts, full_rounds, t + 1, t, t);
        }
    }

    proof fn lemma_round_robin_prefix_sum_roll_round(
        counts: Seq<usize>,
        full_rounds: nat,
        n: int,
    )
        requires
            0 <= n <= counts.len(),
        ensures
            spec_round_robin_prefix_sum(counts, full_rounds, n, n)
                == spec_round_robin_prefix_sum(counts, full_rounds + 1, 0, n),
        decreases n,
    {
        if n > 0 {
            lemma_round_robin_prefix_sum_cursor_ge_n(counts, full_rounds, n, n - 1, n - 1);
            lemma_round_robin_prefix_sum_roll_round(counts, full_rounds, n - 1);
        }
    }

    proof fn lemma_sum_counts_ext_prefix(a: Seq<usize>, b: Seq<usize>, n: int)
        requires
            0 <= n <= a.len(),
            n <= b.len(),
            forall|i: int| 0 <= i < n ==> (#[trigger] a[i]) == (#[trigger] b[i]),
        ensures
            spec_sum_counts(a, n) == spec_sum_counts(b, n),
        decreases n,
    {
        if n > 0 {
            lemma_sum_counts_ext_prefix(a, b, n - 1);
        }
    }

    proof fn lemma_round_robin_prefix_sum_le_total(
        counts: Seq<usize>,
        full_rounds: nat,
        partial_cursor: int,
        n: int,
    )
        requires
            0 <= n <= counts.len(),
        ensures
            spec_round_robin_prefix_sum(counts, full_rounds, partial_cursor, n)
                <= spec_sum_counts(counts, n),
        decreases n,
    {
        if n > 0 {
            lemma_round_robin_prefix_sum_le_total(counts, full_rounds, partial_cursor, n - 1);
        }
    }

    proof fn lemma_round_robin_prefix_sum_strict_progress(
        counts: Seq<usize>,
        full_rounds: nat,
        n: int,
    )
        requires
            0 <= n <= counts.len(),
            spec_round_robin_prefix_sum(counts, full_rounds, 0, n)
                < spec_sum_counts(counts, n),
        ensures
            spec_round_robin_prefix_sum(counts, full_rounds + 1, 0, n)
                > spec_round_robin_prefix_sum(counts, full_rounds, 0, n),
        decreases n,
    {
        if n > 0 {
            lemma_round_robin_prefix_sum_le_total(counts, full_rounds, 0, n - 1);
            if spec_round_robin_prefix_sum(counts, full_rounds, 0, n - 1)
                < spec_sum_counts(counts, n - 1)
            {
                lemma_round_robin_prefix_sum_strict_progress(counts, full_rounds, n - 1);
            } else {
                // Element `n - 1` must be strictly below `counts[n - 1]`.
                lemma_round_robin_prefix_sum_monotone_rounds(counts, full_rounds, n - 1);
            }
        }
    }

    proof fn lemma_round_robin_prefix_sum_monotone_rounds(
        counts: Seq<usize>,
        full_rounds: nat,
        n: int,
    )
        requires
            0 <= n <= counts.len(),
        ensures
            spec_round_robin_prefix_sum(counts, full_rounds + 1, 0, n)
                >= spec_round_robin_prefix_sum(counts, full_rounds, 0, n),
        decreases n,
    {
        if n > 0 {
            lemma_round_robin_prefix_sum_monotone_rounds(counts, full_rounds, n - 1);
        }
    }

    proof fn lemma_sum_counts_le_and_eq_iff(a: Seq<usize>, b: Seq<usize>, n: int)
        requires
            0 <= n <= a.len(),
            n <= b.len(),
            forall|k: int| 0 <= k < n ==> (#[trigger] a[k]) <= (#[trigger] b[k]),
        ensures
            spec_sum_counts(a, n) <= spec_sum_counts(b, n),
            spec_sum_counts(a, n) == spec_sum_counts(b, n)
                <==> (forall|k: int| 0 <= k < n ==> (#[trigger] a[k]) == (#[trigger] b[k])),
        decreases n,
    {
        if n > 0 {
            lemma_sum_counts_le_and_eq_iff(a, b, n - 1);
        }
    }

    proof fn lemma_sum_counts_bounded_by_prefix(taken: Seq<usize>, cutoff: int, n: int)
        requires
            0 <= cutoff <= n <= taken.len(),
            forall|k: int| 0 <= k < cutoff ==> (#[trigger] taken[k]) <= 1,
            forall|k: int| cutoff <= k < n ==> (#[trigger] taken[k]) == 0,
        ensures
            spec_sum_counts(taken, n) <= cutoff as nat,
        decreases n,
    {
        if n > 0 {
            if n <= cutoff {
                lemma_sum_counts_bounded_by_prefix(taken, n - 1, n - 1);
            } else {
                lemma_sum_counts_bounded_by_prefix(taken, cutoff, n - 1);
            }
        }
    }

    /// Formal proof that round-robin selection gives every failing track at least
    /// one witness whenever every track count is positive and `track_counts.len() <= limit`.
    pub(crate) proof fn lemma_round_robin_gives_every_failing_track_a_witness(
        counts: Seq<usize>,
        taken: Seq<usize>,
        limit: usize,
    )
        requires
            taken.len() == counts.len(),
            counts.len() <= limit as int,
            forall|k: int| 0 <= k < counts.len() ==> (#[trigger] counts[k]) >= 1,
            forall|k: int| 0 <= k < counts.len() ==> (#[trigger] taken[k]) <= counts[k],
            spec_sum_counts(taken, taken.len() as int) == {
                let total = spec_saturated_sum_counts(counts, counts.len() as int);
                if total <= limit { total as nat } else { limit as nat }
            },
            forall|a: int, b: int|
                0 <= a < counts.len()
                    && 0 <= b < counts.len()
                    && (#[trigger] taken[a]) < counts[a]
                ==> (#[trigger] taken[b]) <= taken[a] + if b < a { 1int } else { 0int },
        ensures
            forall|k: int| 0 <= k < counts.len() ==> (#[trigger] taken[k]) >= 1,
    {
        assert forall|a: int| 0 <= a < counts.len() implies (#[trigger] taken[a]) >= 1 by {
            if taken[a] == 0 {
                assert(taken[a] < counts[a]);
                assert forall|b: int| 0 <= b < a implies (#[trigger] taken[b]) <= 1 by {
                    assert(taken[b] <= taken[a] + 1int);
                }
                assert forall|b: int| a <= b < counts.len() implies (#[trigger] taken[b]) == 0 by {
                    assert(taken[b] <= taken[a] + 0int);
                }
                lemma_sum_counts_bounded_by_prefix(taken, a, counts.len() as int);
                lemma_sum_counts_le_and_eq_iff(taken, counts, counts.len() as int);
                assert(spec_sum_counts(taken, counts.len() as int) <= a as nat);
                assert(spec_sum_counts(taken, counts.len() as int) < limit as nat);
                assert(spec_sum_counts(taken, counts.len() as int) < spec_sum_counts(counts, counts.len() as int));
            }
        }
    }

    /// Formal proof that when the exact total printed failures fits in `usize`,
    /// `omitted_count > 0` holds iff at least one track had a printed failure omitted.
    pub(crate) proof fn lemma_round_robin_omitted_iff_some_track_omitted(
        counts: Seq<usize>,
        taken: Seq<usize>,
        omitted_count: usize,
    )
        requires
            taken.len() == counts.len(),
            spec_sum_counts(counts, counts.len() as int) <= usize::MAX as nat,
            forall|k: int| 0 <= k < counts.len() ==> (#[trigger] taken[k]) <= counts[k],
            omitted_count as nat + spec_sum_counts(taken, taken.len() as int)
                == spec_sum_counts(counts, counts.len() as int),
        ensures
            (omitted_count > 0)
                <==> (exists|k: int| 0 <= k < counts.len() && (#[trigger] taken[k]) < counts[k]),
    {
        lemma_sum_counts_le_and_eq_iff(taken, counts, counts.len() as int);
    }

    /// Verus-verified round-robin selection over per-track printed failure counts
    /// bounded by `limit`.
    #[expect(
        clippy::too_many_lines,
        reason = "Verus proof blocks and specification clauses expand the source line span"
    )]
    pub(crate) fn plan_round_robin_selection_verified(
        track_counts: &[usize],
        limit: usize,
    ) -> (out: RoundRobinSelection)
        ensures
            out.total_printed == spec_saturated_sum_counts(track_counts@, track_counts@.len() as int),
            out.picks@.len() <= limit,
            out.picks@.len() == if out.total_printed <= limit {
                out.total_printed
            } else {
                limit
            },
            out.omitted_count == out.total_printed - out.picks@.len(),
            (out.omitted_count > 0) <==> (out.total_printed > limit),
            out.taken_per_track@.len() == track_counts@.len(),
            spec_sum_counts(out.taken_per_track@, out.taken_per_track@.len() as int)
                == out.picks@.len() as nat,
            forall|k: int|
                0 <= k < track_counts@.len()
                ==> (#[trigger] out.taken_per_track@[k]) <= track_counts@[k],
            forall|p: int|
                0 <= p < out.picks@.len()
                ==> {
                    let (ti, fi) = #[trigger] out.picks@[p];
                    ti < track_counts@.len() && fi < out.taken_per_track@[ti as int]
                },
            forall|a: int, b: int|
                0 <= a < track_counts@.len()
                    && 0 <= b < track_counts@.len()
                    && (#[trigger] out.taken_per_track@[a]) < track_counts@[a]
                ==> (#[trigger] out.taken_per_track@[b])
                    <= out.taken_per_track@[a] + if b < a { 1int } else { 0int },
    {
        let mut total_printed: usize = 0;
        let mut idx: usize = 0;
        while idx < track_counts.len()
            invariant
                idx <= track_counts@.len(),
                total_printed == spec_saturated_sum_counts(track_counts@, idx as int),
            decreases track_counts@.len() - idx,
        {
            let c = track_counts[idx];
            if c > usize::MAX - total_printed {
                total_printed = usize::MAX;
            } else {
                total_printed += c;
            }
            idx += 1;
        }

        let target = if total_printed <= limit { total_printed } else { limit };
        let mut picks: Vec<(usize, usize)> = Vec::with_capacity(target);
        let mut full_rounds: usize = 0;
        let mut partial_cursor: usize = 0;

        #[cfg(verus_keep_ghost)]
        proof {
            lemma_round_robin_prefix_sum_zero(track_counts@, track_counts@.len() as int);
        }

        while picks.len() < target
            invariant
                total_printed
                    == spec_saturated_sum_counts(track_counts@, track_counts@.len() as int),
                target == if total_printed <= limit { total_printed } else { limit },
                target as nat <= spec_sum_counts(track_counts@, track_counts@.len() as int),
                picks@.len() <= target,
                partial_cursor <= track_counts@.len(),
                picks@.len() < target ==> partial_cursor == 0,
                partial_cursor > 0 ==> full_rounds < target,
                full_rounds <= picks@.len(),
                picks@.len() as nat
                    == spec_round_robin_prefix_sum(
                        track_counts@,
                        full_rounds as nat,
                        partial_cursor as int,
                        track_counts@.len() as int,
                    ),
                forall|p: int|
                    0 <= p < picks@.len()
                    ==> {
                        let (ti, fi) = #[trigger] picks@[p];
                        ti < track_counts@.len()
                            && (fi as nat)
                                < spec_round_robin_taken_at(
                                    track_counts@[ti as int],
                                    full_rounds as nat,
                                    (ti as int) < (partial_cursor as int),
                                )
                    },
            decreases target - picks@.len(),
        {
            let mut t: usize = 0;
            while t < track_counts.len() && picks.len() < target
                invariant
                    t <= track_counts@.len(),
                    total_printed
                        == spec_saturated_sum_counts(track_counts@, track_counts@.len() as int),
                    target == if total_printed <= limit { total_printed } else { limit },
                    target as nat <= spec_sum_counts(track_counts@, track_counts@.len() as int),
                    picks@.len() <= target,
                    full_rounds < target,
                    picks@.len() as nat
                        == spec_round_robin_prefix_sum(
                            track_counts@,
                            full_rounds as nat,
                            t as int,
                            track_counts@.len() as int,
                        ),
                    forall|p: int|
                        0 <= p < picks@.len()
                        ==> {
                            let (ti, fi) = #[trigger] picks@[p];
                            ti < track_counts@.len()
                                && (fi as nat)
                                    < spec_round_robin_taken_at(
                                        track_counts@[ti as int],
                                        full_rounds as nat,
                                        (ti as int) < (t as int),
                                    )
                        },
                decreases track_counts@.len() - t,
            {
                let count = track_counts[t];
                #[cfg(verus_keep_ghost)]
                proof {
                    lemma_round_robin_prefix_sum_advance_cursor(
                        track_counts@,
                        full_rounds as nat,
                        t as int,
                        track_counts@.len() as int,
                    );
                }
                if full_rounds < count {
                    picks.push((t, full_rounds));
                }
                t += 1;
            }
            if picks.len() == target {
                partial_cursor = t;
            } else {
                #[cfg(verus_keep_ghost)]
                proof {
                    lemma_round_robin_prefix_sum_roll_round(
                        track_counts@,
                        full_rounds as nat,
                        track_counts@.len() as int,
                    );
                    lemma_round_robin_prefix_sum_strict_progress(
                        track_counts@,
                        full_rounds as nat,
                        track_counts@.len() as int,
                    );
                }
                full_rounds += 1;
            }
        }

        let mut taken_per_track: Vec<usize> = Vec::with_capacity(track_counts.len());
        let mut k: usize = 0;
        while k < track_counts.len()
            invariant
                k <= track_counts@.len(),
                partial_cursor <= track_counts@.len(),
                partial_cursor > 0 ==> full_rounds < target,
                taken_per_track@.len() == k,
                spec_sum_counts(taken_per_track@, k as int)
                    == spec_round_robin_prefix_sum(
                        track_counts@,
                        full_rounds as nat,
                        partial_cursor as int,
                        k as int,
                    ),
                forall|j: int|
                    0 <= j < k
                    ==> (#[trigger] taken_per_track@[j]) as nat
                        == spec_round_robin_taken_at(
                            track_counts@[j],
                            full_rounds as nat,
                            j < partial_cursor as int,
                        ),
            decreases track_counts@.len() - k,
        {
            let rounds_for_k = if k < partial_cursor { full_rounds + 1 } else { full_rounds };
            let count = track_counts[k];
            let taken = if count < rounds_for_k { count } else { rounds_for_k };
            #[cfg(verus_keep_ghost)]
            let ghost prev_taken = taken_per_track@;
            taken_per_track.push(taken);
            #[cfg(verus_keep_ghost)]
            proof {
                lemma_sum_counts_ext_prefix(prev_taken, taken_per_track@, k as int);
            }
            k += 1;
        }

        let omitted_count = total_printed - picks.len();
        RoundRobinSelection { picks, taken_per_track, total_printed, omitted_count }
    }
}

/// Compute a Verus-verified bounded round-robin selection over per-track printed
/// failure counts under `limit`.
#[inline]
#[must_use]
pub fn plan_round_robin_selection(track_counts: &[usize], limit: usize) -> RoundRobinSelection {
    plan_round_robin_selection_verified(track_counts, limit)
}

/// Typed error returned when a Git ref name violates safety checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, thiserror::Error)]
#[error("git ref must not start with `-`, start or end with `/`, or contain `..` or `//`")]
pub struct SafeGitRefError;

/// Pure `verin` predicate rejecting option-injection (`-`) and traversal (`..`) Git refs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SafeGitRef;

impl verin::Predicate<str> for SafeGitRef {
    type Error = SafeGitRefError;

    fn check(value: &str) -> Result<(), Self::Error> {
        if value.starts_with('-')
            || value.starts_with('/')
            || value.ends_with('/')
            || value.contains("..")
            || value.contains("//")
        {
            Err(SafeGitRefError)
        } else {
            Ok(())
        }
    }
}

/// Validated safe local Git ref name (`1..=256` ASCII ref bytes, no leading `-` or `..`).
#[verin::domain(
    normalize(trim_ascii),
    bytes(1..=256),
    each_char(ascii_alphanumeric | '/' | '-' | '_' | '.'),
    predicate(SafeGitRef),
    error_copy
)]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GitRefName(String);

/// Role for [`WatchRepoPath`].
pub enum WatchRepo {}

/// Validated non-empty path to the watched local Git repository (`1..=4096` safe single-line UTF-8 bytes).
pub type WatchRepoPath = PathText<WatchRepo, 4096>;

/// Role for [`WatchScratchDir`].
pub enum WatchScratch {}

/// Validated non-empty path to the scratch directory holding detached worktrees (`1..=4096` safe single-line UTF-8 bytes).
pub type WatchScratchDir = PathText<WatchScratch, 4096>;

/// Role for [`CommonGitDir`].
pub enum CommonGitDirectory {}

/// Validated non-empty path to the watched repository's durable common Git directory (`1..=4096` safe single-line UTF-8 bytes).
///
/// Resolved strictly via `git rev-parse --git-common-dir` against a [`WatchRepoPath`],
/// making temporary scratch directories unrepresentable as the default signal-log anchor.
pub type CommonGitDir = PathText<CommonGitDirectory, 4096>;

/// Derive the durable default `babl-f` signal log path under this common Git directory.
///
/// # Errors
///
/// Returns [`RunnerError::InvalidConfig`] if the resulting path violates [`SignalLogPath`] bounds.
pub fn default_signal_log_path(common: &CommonGitDir) -> Result<SignalLogPath, RunnerError> {
    let default_path =
        Path::new(common.as_str()).join(WATCH_SIGNAL_LOG_DIR_NAME).join(WATCH_SIGNAL_LOG_FILE_NAME);
    parse_signal_log_path(default_path.to_string_lossy().into_owned())
}

/// Compute a deterministic, filesystem-safe SHA-256 directory key for this
/// common Git directory, canonicalizing on-disk paths when present so main
/// checkouts and linked worktrees of the same repository share one key
/// while distinct repositories stay isolated.
#[must_use]
pub fn scratch_dir_key(common: &CommonGitDir) -> String {
    let path = Path::new(common.as_str());
    let canonical = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let normalized = canonical.to_string_lossy();
    symbiote_kernel::sha256_hex(normalized.as_bytes())
}

/// Derive a per-repository default scratch directory under `temp_root/<root_dir>/<key>`.
///
/// # Errors
///
/// Returns [`RunnerError::InvalidConfig`] if the resulting path violates [`WatchScratchDir`] bounds.
pub fn default_scratch_dir_under(
    common: &CommonGitDir,
    temp_root: &Path,
    root_dir: &str,
) -> Result<WatchScratchDir, RunnerError> {
    let default_path = temp_root.join(root_dir).join(scratch_dir_key(common));
    parse_watch_scratch_dir(default_path.to_string_lossy().into_owned())
}

/// Derive the per-repository default `sym watch` scratch directory under `temp_root`.
///
/// # Errors
///
/// Returns [`RunnerError::InvalidConfig`] if the resulting path violates [`WatchScratchDir`] bounds.
pub fn default_watch_scratch_dir(
    common: &CommonGitDir,
    temp_root: &Path,
) -> Result<WatchScratchDir, RunnerError> {
    default_scratch_dir_under(common, temp_root, WATCH_SCRATCH_ROOT_DIR_NAME)
}

/// Map a non-blocking exclusive scratch-lock failure into
/// [`RunnerError::ScratchDirLocked`] on lock contention (`WouldBlock`) or
/// [`RunnerError::Io`] on underlying OS locking errors.
#[must_use]
pub fn map_watch_scratch_lock_error(scratch_dir: &str, err: fs::TryLockError) -> RunnerError {
    match err {
        fs::TryLockError::WouldBlock => {
            RunnerError::ScratchDirLocked { scratch_dir: scratch_dir.to_owned() }
        }
        fs::TryLockError::Error(io_err) => RunnerError::Io {
            operation: "lock watch scratch directory",
            detail: io_err.to_string(),
        },
    }
}

/// Exclusively locked `sym watch` scratch directory capability.
///
/// Holds an OS exclusive file lock ([`WATCH_SCRATCH_LOCK_FILE_NAME`]) inside
/// the resolved scratch directory for the full lifetime of a `sym watch` run.
/// Dropping this capability releases the OS lock automatically (including on
/// process exit or kill) without unlinking the lock file, avoiding POSIX
/// unlink-and-recreate lock races. Requiring `&LockedWatchScratchDir` for
/// startup cleanup prevents unguarded deletion of another watcher's scratch
/// worktrees.
#[derive(Debug)]
pub struct LockedWatchScratchDir {
    dir: WatchScratchDir,
    lock: ExclusiveFileGuard,
}

impl LockedWatchScratchDir {
    /// Create `dir` if needed and acquire the non-blocking exclusive scratch
    /// directory lock before any stale-worktree cleanup runs.
    ///
    /// # Errors
    ///
    /// Returns [`RunnerError::Io`] if directory creation, lock-file opening,
    /// or OS locking fails, or [`RunnerError::ScratchDirLocked`] if another
    /// active watcher already holds the exclusive lock on `dir`.
    pub fn acquire(dir: WatchScratchDir) -> Result<Self, RunnerError> {
        let scratch_path = Path::new(dir.as_str());
        create_dir_checked(scratch_path, "create watch scratch directory")?;
        let lock_path = scratch_path.join(WATCH_SCRATCH_LOCK_FILE_NAME);
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
            .map_err(|err| RunnerError::Io {
                operation: "open watch scratch lock",
                detail: err.to_string(),
            })?;
        let lock = ExclusiveFileGuard::try_lock(file)
            .map_err(|err| map_watch_scratch_lock_error(dir.as_str(), err))?;
        Ok(Self { dir, lock })
    }

    /// Return the locked scratch directory path.
    #[inline]
    #[must_use]
    pub fn path(&self) -> &Path {
        Path::new(self.dir.as_str())
    }

    /// Remove stale `symbiote-watch-wt-*` and `symbiote-watch-target-*` entries
    /// inside this exclusively locked scratch directory, returning the count of
    /// stale worktrees cleaned.
    #[must_use]
    pub fn cleanup_stale_worktrees(
        &self,
        runner: &mut dyn ProcessRunner,
        repo_path: &WatchRepoPath,
        timeout: CliTimeoutSecs,
    ) -> u32 {
        cleanup_stale_scratch_worktrees(runner, repo_path, self.path(), timeout)
    }

    /// Release the exclusive OS lock and return the underlying [`WatchScratchDir`].
    #[inline]
    #[must_use]
    pub fn into_scratch_dir(self) -> WatchScratchDir {
        let Self { dir, lock } = self;
        drop(lock);
        dir
    }
}

/// Role for [`SignalLogPath`].
pub enum SignalLogFile {}

/// Validated non-empty path to the append-only `babl-f` JSONL signal log (`1..=4096` safe single-line UTF-8 bytes).
pub type SignalLogPath = PathText<SignalLogFile, 4096>;

/// Bounded initial verification pass budget per commit (`1..=4`).
///
/// Backed by [`NonZeroU8`] so `0` is unrepresentable in layout and
/// `Option<WatchMaxPasses>` carries zero size overhead.
#[verin::domain(1..=4)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct WatchMaxPasses(NonZeroU8);

const _: () = assert!(core::mem::size_of::<Option<WatchMaxPasses>>() == core::mem::size_of::<u8>());

/// Bounded watch poll cycle limit (`1..=100_000`).
///
/// Backed by [`NonZeroU32`] so `0` is unrepresentable in layout and
/// `Option<WatchMaxCycles>` carries zero size overhead.
#[verin::domain(1..=100_000)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct WatchMaxCycles(NonZeroU32);

const _: () =
    assert!(core::mem::size_of::<Option<WatchMaxCycles>>() == core::mem::size_of::<u32>());

/// Bounded positive DST seed-window cadence (`1..=10_000`) for periodic probes.
///
/// Evaluated against the 1-based DST seed window scheduled in the current cycle
/// (`completed_windows.saturating_add(1)`, clamping `u32::MAX` to itself), so
/// retries of a harness-failed or timed-out sweep can repeat due probes without
/// advancing the seed cursor.
///
/// Backed by [`NonZeroU16`] so `0` is unrepresentable in layout and
/// `Option<WatchProbeCadence>` carries zero size overhead.
#[verin::domain(1..=10_000)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct WatchProbeCadence(NonZeroU16);

const _: () =
    assert!(core::mem::size_of::<Option<WatchProbeCadence>>() == core::mem::size_of::<u16>());

/// Bounded positive per-cycle wall-clock exploration budget in milliseconds (`1..=86_400_000`).
///
/// Backed by [`NonZeroU32`] so `0` is unrepresentable in layout and
/// `Option<WatchWindowBudgetMs>` carries zero size overhead.
#[verin::domain(1..=86_400_000)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct WatchWindowBudgetMs(NonZeroU32);

const _: () =
    assert!(core::mem::size_of::<Option<WatchWindowBudgetMs>>() == core::mem::size_of::<u32>());

/// Closed two-state exploration policy for `sym watch` on consecutive idle cycles.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum WatchExplorationMode {
    /// Evaluate each new commit once and sleep while the watched ref stays unchanged (v0 default).
    #[default]
    #[verin(wire = "single_pass")]
    SinglePass,
    /// Continuously hunt non-overlapping DST seed windows and periodic probes while idle.
    #[verin(wire = "continuous")]
    Continuous,
}

/// Closed four-variant classification of `sym watch` verification and exploration passes.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum WatchPassKind {
    /// Deterministic static repository verification (`cargo xtask verify`).
    #[verin(wire = "static_verify")]
    StaticVerify,
    /// Bounded Deterministic Simulation Testing sweep (`cargo xtask dst --profile bounded`).
    #[verin(wire = "dst_sweep")]
    DstSweep,
    /// Periodic DST-only production coverage plateau probe (`cargo xtask dst-cov`).
    #[verin(wire = "dst_cov_probe")]
    DstCovProbe,
    /// Periodic diff-scoped DST mutation oracle-strength check (`cargo xtask dst-mutants`).
    #[verin(wire = "dst_mutants_probe")]
    DstMutantsProbe,
}

/// Closed five-state outcome of one `sym watch` verification pass.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum WatchPassOutcome {
    /// Verification command exited with status `0`.
    #[verin(wire = "passed")]
    Passed,
    /// Every required oracle scope finished cleanly and reported at least one failure.
    #[verin(wire = "oracle_failed")]
    OracleFailed,
    /// Build error, failed start, missing or incomplete receipts, or non-oracle command failure.
    #[verin(wire = "harness_failed")]
    HarnessFailed,
    /// Verification command exceeded its configured [`WatchPassBudgetSecs`] or cycle window budget.
    #[verin(wire = "timed_out")]
    TimedOut,
    /// Pass was preempted before completion by a newer commit OID or interrupt.
    #[verin(wire = "preempted")]
    Preempted,
}

/// Closed two-state scope for `sym watch` `cargo xtask dst` invocations on a commit.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum WatchDstSweepScope {
    /// Execute the full `symbiote-sim` suite (all fixed tests plus all seed-window tracks)
    /// for a commit's initial uncompleted window.
    #[verin(wire = "full_suite")]
    FullSuite,
    /// Execute only the `SEED_WINDOW_TRACKS` tracks (`--seed-tracks-only`) after the
    /// commit has already completed at least one full window, still requiring a complete
    /// receipt from every seed-window track.
    #[verin(wire = "seed_tracks_only")]
    SeedTracksOnly,
}

/// Closed three-state transition decision for the single-slot commit build cache when
/// preparing to evaluate a target commit OID.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum WatchBuildCacheAction {
    /// Keep and reuse the existing pinned worktree and isolated Cargo target directory.
    #[verin(wire = "reuse")]
    Reuse,
    /// Pin a fresh detached worktree and isolated Cargo target directory when no slot is active.
    #[verin(wire = "pin_fresh")]
    PinFresh,
    /// Remove the active worktree and target directory for the prior commit before pinning the new one.
    #[verin(wire = "replace")]
    Replace,
}

/// Closed three-state termination reason for a `sym watch` run.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum WatchStopReason {
    /// Completed a single evaluation cycle under `--once`.
    #[verin(wire = "completed_once")]
    CompletedOnce,
    /// Reached the bounded `--max-cycles` limit.
    #[verin(wire = "max_cycles_reached")]
    MaxCyclesReached,
    /// Exited cleanly after cooperative interrupt (`SIGINT`/`SIGTERM`).
    #[verin(wire = "interrupted")]
    Interrupted,
}

/// Bounded format version discriminator for persisted `sym watch` JSONL signal
/// log records and `sym watch --json` reports (`1..=2`).
///
/// - `1` ([`Self::V1`]): legacy watch signal log format whose optional
///   `seed_window` object carried derived `workflow_seed`, `schedule_seed`,
///   and `fault_seed` fields (retained strictly for read compatibility).
/// - `2` ([`Self::CURRENT`]): current watch format whose optional `seed_window`
///   object records only `(start_seed, seed_count, next_seed)`.
///
/// Backed by [`NonZeroU8`] so `0` is unrepresentable in layout and
/// `Option<WatchLogFormatVersion>` carries zero size overhead.
#[verin::domain(1..=2)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct WatchLogFormatVersion(NonZeroU8);

const _: () =
    assert!(core::mem::size_of::<Option<WatchLogFormatVersion>>() == core::mem::size_of::<u8>());

impl WatchLogFormatVersion {
    /// Legacy watch signal log format (`1`), retained strictly for read compatibility.
    pub const V1: Self = Self::const_new::<1>();

    /// Current watch signal log and JSON report format (`2`) emitted on write.
    pub const CURRENT: Self = Self::const_new::<2>();

    /// Decode a raw numeric watch log `format_version` discriminator fail-closed.
    ///
    /// # Errors
    ///
    /// Returns [`WatchSignalLogDecodeError::UnsupportedFormatVersion`] when `raw` is not `1` or `2`.
    pub fn decode_wire(raw: u8) -> Result<Self, WatchSignalLogDecodeError> {
        Self::try_from_u8(raw)
            .ok_or(WatchSignalLogDecodeError::UnsupportedFormatVersion { found: raw })
    }
}

/// Fail-closed error returned when decoding a persisted `sym watch` JSONL signal log record.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum WatchSignalLogDecodeError {
    /// Wire `format_version` discriminator was neither `1` nor `2`.
    #[error("unsupported watch signal log format_version `{found}`; expected `1` or `2`")]
    UnsupportedFormatVersion {
        /// Unsupported numeric discriminator supplied on the wire.
        found: u8,
    },
    /// Wire `seed_window` object failed schema or invariant validation for its `format_version`.
    #[error("invalid watch signal log seed_window for format_version `{version}`: {detail}")]
    InvalidSeedWindow {
        /// Declared numeric format version (`1` or `2`).
        version: u8,
        /// Exact schema or invariant validation failure.
        detail: String,
    },
}

/// Validation error returned when decoding or constructing a [`SeedWindow`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, thiserror::Error)]
pub enum SeedWindowError {
    /// Starting seed exceeded [`MAX_SEED_CURSOR`].
    #[error("seed window start_seed {start_seed} exceeds maximum {MAX_SEED_CURSOR}")]
    StartOutOfBounds {
        /// Rejected starting seed.
        start_seed: u64,
    },
    /// Persisted `next_seed` did not equal `start_seed + seed_count`.
    #[error("seed window next_seed does not match start_seed + seed_count")]
    InconsistentNextSeed,
}

/// Validation error returned when decoding or constructing a [`DstCovReading`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, thiserror::Error)]
#[error("dst-cov covered_lines ({covered_lines}) exceeds total_lines ({total_lines})")]
pub struct DstCovReadingError {
    /// Covered production line count supplied.
    pub covered_lines: u64,
    /// Total production line count supplied.
    pub total_lines: u64,
}

verin::verus! {
    /// Closed cycle termination policy for `sym watch`.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
    pub enum WatchCycleLimit {
        /// Evaluate the current ref tip once and exit cleanly (`--once`).
        Once,
        /// Execute at most `N` poll cycles before exiting cleanly (`--max-cycles <N>`).
        Bounded(WatchMaxCycles),
        /// Poll continuously until cooperative interrupt (`SIGINT`/`SIGTERM`).
        UntilInterrupted,
    }

    /// Validated monotonic non-overlapping DST exploration seed window for one commit.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
    pub struct SeedWindow {
        start_seed: u64,
        seed_count: SeedCount,
    }

    /// Validated `cargo xtask dst-cov` total production line coverage reading (`covered <= total`).
    #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
    pub struct DstCovReading {
        covered_lines: u64,
        total_lines: u64,
    }

    impl WatchLogFormatVersion {
        /// Return the underlying positive format version number (`1` or `2`).
        #[inline]
        #[must_use]
        pub const fn as_u8(self) -> (out: u8)
            ensures
                out == self@,
                1 <= out && out <= 2,
        {
            self.as_inner().get()
        }

        /// Return `true` iff this discriminator denotes the legacy V1 watch log format (`1`).
        #[inline]
        #[must_use]
        pub const fn is_legacy_v1(self) -> (out: bool)
            ensures
                out <==> self@ == 1,
        {
            self.as_u8() == 1
        }

        /// Decode a raw `u8` wire discriminator into [`WatchLogFormatVersion`],
        /// returning `None` on `0` and every future version `>= 3`.
        #[inline]
        #[must_use]
        pub const fn try_from_u8(raw: u8) -> (out: Option<Self>)
            ensures
                (raw == 1 || raw == 2) <==> out is Some,
                out matches Some(v) ==> v@ == raw,
        {
            match raw {
                1 => Some(Self::const_new::<1>()),
                2 => Some(Self::const_new::<2>()),
                _ => None,
            }
        }
    }

    impl WatchMaxPasses {
        /// Return the underlying initial pass budget as `u8` (`1..=4`).
        #[inline]
        #[must_use]
        pub const fn as_u8(self) -> (out: u8)
            ensures
                out == self@,
                1 <= out && out <= MAX_WATCH_PASSES,
        {
            self.as_inner().get()
        }

        /// Return `true` iff the pass budget includes bounded DST sweep after static verify.
        #[inline]
        #[must_use]
        pub const fn includes_dst(self) -> (out: bool)
            ensures
                out <==> self@ >= 2,
        {
            self.as_u8() >= 2
        }

        /// Return `true` iff the pass budget includes `dst-cov` coverage plateau probing.
        #[inline]
        #[must_use]
        pub const fn includes_cov_probe(self) -> (out: bool)
            ensures
                out <==> self@ >= 3,
        {
            self.as_u8() >= 3
        }

        /// Return `true` iff the pass budget includes diff-scoped `dst-mutants` checking.
        #[inline]
        #[must_use]
        pub const fn includes_mutants_probe(self) -> (out: bool)
            ensures
                out <==> self@ == 4,
        {
            self.as_u8() == 4
        }
    }

    impl WatchMaxCycles {
        /// Return the underlying cycle ceiling as `u32` (`1..=100_000`).
        #[inline]
        #[must_use]
        pub const fn as_u32(self) -> (out: u32)
            ensures
                out == self@,
                1 <= out && out <= MAX_WATCH_CYCLES,
        {
            self.as_inner().get()
        }
    }

    impl WatchProbeCadence {
        /// Return the underlying probe cadence in DST seed windows (`1..=10_000`).
        #[inline]
        #[must_use]
        pub const fn as_u16(self) -> (out: u16)
            ensures
                out == self@,
                1 <= out && out <= MAX_WATCH_PROBE_CADENCE,
        {
            self.as_inner().get()
        }

        /// Return `true` iff a 1-based `window_index` triggers this periodic probe cadence.
        #[inline]
        #[must_use]
        #[expect(
            clippy::manual_is_multiple_of,
            reason = "Verus verifies integer remainder directly without std::u32::is_multiple_of spec"
        )]
        pub const fn triggers_on_window(self, window_index: u32) -> (out: bool)
            ensures
                out <==> (window_index > 0 && window_index % (self@ as u32) == 0),
        {
            window_index > 0 && window_index % (self.as_u16() as u32) == 0
        }
    }

    impl WatchWindowBudgetMs {
        /// Return the underlying cycle window budget in milliseconds as `u32` (`1..=86_400_000`).
        #[inline]
        #[must_use]
        pub const fn as_u32(self) -> (out: u32)
            ensures
                out == self@,
                1 <= out && out <= MAX_WATCH_WINDOW_BUDGET_MS,
        {
            self.as_inner().get()
        }

        /// Return the underlying cycle window budget in milliseconds widened to `u64`.
        #[inline]
        #[must_use]
        pub const fn as_u64(self) -> (out: u64)
            ensures
                out == self@,
                1 <= out && out <= MAX_WATCH_WINDOW_BUDGET_MS,
        {
            self.as_u32() as u64
        }

        /// Return remaining milliseconds in this cycle after `elapsed_ms` have elapsed.
        #[inline]
        #[must_use]
        #[expect(
            clippy::implicit_saturating_sub,
            reason = "Verus verifies explicit comparison and subtraction directly"
        )]
        pub const fn remaining_ms(self, elapsed_ms: u64) -> (out: u64)
            ensures
                elapsed_ms >= self@ ==> out == 0,
                elapsed_ms < self@ ==> out == (self@ as u64) - elapsed_ms,
        {
            let total = self.as_u64();
            if elapsed_ms >= total {
                0
            } else {
                total - elapsed_ms
            }
        }

        /// Compute the clamped millisecond budget for the next pass, or `None` when
        /// the cycle budget is already exhausted.
        #[inline]
        #[must_use]
        pub const fn effective_pass_budget_ms(
            self,
            elapsed_ms: u64,
            pass_budget: WatchPassBudgetSecs,
        ) -> (out: Option<u64>)
            ensures
                elapsed_ms >= self@ ==> out is None,
                elapsed_ms < self@ ==> match out {
                    Some(ms) => 1 <= ms
                        && ms <= (self@ as u64) - elapsed_ms
                        && ms <= (pass_budget@ as u64) * 1_000,
                    None => false,
                },
        {
            let rem = self.remaining_ms(elapsed_ms);
            if rem == 0 {
                return None;
            }
            let pass_ms = pass_budget.as_millis();
            if rem < pass_ms {
                Some(rem)
            } else {
                Some(pass_ms)
            }
        }
    }

    impl WatchExplorationMode {
        /// Return `true` iff continuous idle exploration is enabled.
        #[inline]
        #[must_use]
        pub const fn is_continuous(self) -> (out: bool)
            ensures
                out <==> self == Self::Continuous,
        {
            matches!(self, Self::Continuous)
        }
    }

    impl WatchDstSweepScope {
        /// Choose the `cargo xtask dst` scope for a commit given how many seed windows
        /// have already completed on that commit.
        #[inline]
        #[must_use]
        pub const fn for_completed_windows(completed_windows: u32) -> (out: Self)
            ensures
                (completed_windows == 0) <==> (out == Self::FullSuite),
                (completed_windows > 0) <==> (out == Self::SeedTracksOnly),
        {
            if completed_windows == 0 {
                Self::FullSuite
            } else {
                Self::SeedTracksOnly
            }
        }

        /// Return `true` iff `--seed-tracks-only` must be passed to `cargo xtask dst`.
        #[inline]
        #[must_use]
        pub const fn uses_seed_tracks_only_flag(self) -> (out: bool)
            ensures
                out <==> (self == Self::SeedTracksOnly),
        {
            matches!(self, Self::SeedTracksOnly)
        }
    }

    /// Decide how the single-slot commit build cache transitions given whether an active
    /// worktree exists and matches the target commit (`None` = no active slot,
    /// `Some(true)` = active slot matches target commit, `Some(false)` = active slot is
    /// pinned to a different commit).
    #[inline]
    #[must_use]
    pub const fn plan_build_cache_action(
        active_matches_commit: Option<bool>,
    ) -> (out: WatchBuildCacheAction)
        ensures
            active_matches_commit is None <==> out == WatchBuildCacheAction::PinFresh,
            active_matches_commit == Some(true) <==> out == WatchBuildCacheAction::Reuse,
            active_matches_commit == Some(false) <==> out == WatchBuildCacheAction::Replace,
    {
        match active_matches_commit {
            None => WatchBuildCacheAction::PinFresh,
            Some(true) => WatchBuildCacheAction::Reuse,
            Some(false) => WatchBuildCacheAction::Replace,
        }
    }

    impl SeedWindow {
        #[verifier::type_invariant]
        closed spec fn inv(self) -> bool {
            self.start_seed <= MAX_SEED_CURSOR
        }

        /// Ghost specification accessor for the inclusive starting seed.
        pub closed spec fn spec_start_seed(self) -> u64 {
            self.start_seed
        }

        /// Ghost specification accessor for the bounded seed count.
        pub closed spec fn spec_seed_count(self) -> SeedCount {
            self.seed_count
        }

        /// Construct a validated [`SeedWindow`] if `start_seed <= MAX_SEED_CURSOR`.
        #[inline]
        #[must_use]
        pub const fn try_new(start_seed: u64, seed_count: SeedCount) -> (out: Option<Self>)
            ensures
                (start_seed <= MAX_SEED_CURSOR) <==> out is Some,
                out matches Some(w) ==> (w.spec_start_seed() == start_seed
                    && w.spec_seed_count() == seed_count),
        {
            if start_seed <= MAX_SEED_CURSOR {
                Some(Self { start_seed, seed_count })
            } else {
                None
            }
        }

        /// Return the inclusive starting seed (`0..=MAX_SEED_CURSOR`).
        #[inline]
        #[must_use]
        pub const fn start_seed(self) -> (out: u64)
            ensures
                out == self.spec_start_seed(),
                out <= MAX_SEED_CURSOR,
        {
            #[cfg(verus_keep_ghost)]
            proof {
                vstd::prelude::use_type_invariant(self);
            }
            self.start_seed
        }

        /// Return the bounded seed count (`1..=100_000`).
        #[inline]
        #[must_use]
        pub const fn seed_count(self) -> (out: SeedCount)
            ensures
                out == self.spec_seed_count(),
                1 <= out@ && out@ <= 100_000,
        {
            let _ = self.seed_count.as_u32();
            self.seed_count
        }

        /// Return the exclusive end seed (`start_seed + seed_count`), persisted as the next cursor.
        #[inline]
        #[must_use]
        pub const fn next_seed(self) -> (out: u64)
            ensures
                out == self.spec_start_seed() + self.spec_seed_count()@ as u64,
                out > self.spec_start_seed(),
        {
            self.start_seed() + self.seed_count.as_u64()
        }
    }

    /// Formal proof that consecutive seed windows (`w1.next_seed <= w2.start_seed`)
    /// cover strictly disjoint `[start_seed, start_seed + seed_count)` seed intervals.
    pub(crate) proof fn lemma_consecutive_seed_windows_disjoint(
        w1: SeedWindow,
        w2: SeedWindow,
        i: u64,
        j: u64,
    )
        requires
            w1.spec_start_seed() <= MAX_SEED_CURSOR,
            w2.spec_start_seed() <= MAX_SEED_CURSOR,
            w1.spec_start_seed() + (w1.spec_seed_count()@ as u64) <= w2.spec_start_seed(),
            i < (w1.spec_seed_count()@ as u64),
            j < (w2.spec_seed_count()@ as u64),
        ensures
            w1.spec_start_seed() + i < w2.spec_start_seed() + j,
    {
    }

    /// Verified final-signal window selector: attaches `persisted_window` strictly to the
    /// final signal (`sig_idx + 1 == signal_count`) of a pass so no strict prefix of emitted
    /// signals can advance a commit's durable seed cursor before every failure witness commits.
    #[inline]
    #[must_use]
    pub(crate) const fn seed_window_for_pass_signal_verified(
        sig_idx: usize,
        signal_count: usize,
        persisted_window: Option<SeedWindow>,
    ) -> (out: Option<SeedWindow>)
        ensures
            (signal_count > 0 && sig_idx + 1 == signal_count) ==> out == persisted_window,
            !(signal_count > 0 && sig_idx + 1 == signal_count) ==> out is None,
    {
        if signal_count > 0 && sig_idx == signal_count - 1 {
            persisted_window
        } else {
            None
        }
    }

    /// Formal proof that for any non-empty pass signal batch of length `signal_count`
    /// and any strict prefix length `prefix_len < signal_count`, no signal index in
    /// `0..prefix_len` satisfies the final-signal persistence condition, whereas the
    /// final index `signal_count - 1` does.
    pub(crate) proof fn lemma_strict_prefix_never_persists_seed_window(
        signal_count: usize,
        prefix_len: usize,
        sig_idx: usize,
    )
        requires
            signal_count > 0,
            prefix_len < signal_count,
            sig_idx < prefix_len,
        ensures
            !(signal_count > 0 && sig_idx + 1 == signal_count),
            signal_count > 0 && ((signal_count - 1) as usize) + 1 == signal_count,
    {
    }

    impl DstCovReading {
        #[verifier::type_invariant]
        closed spec fn inv(self) -> bool {
            self.covered_lines <= self.total_lines
        }

        /// Ghost specification accessor for covered production lines.
        pub closed spec fn spec_covered_lines(self) -> u64 {
            self.covered_lines
        }

        /// Ghost specification accessor for total production lines.
        pub closed spec fn spec_total_lines(self) -> u64 {
            self.total_lines
        }

        /// Construct a validated [`DstCovReading`] enforcing `covered_lines <= total_lines`.
        #[inline]
        #[must_use]
        pub const fn try_new(covered_lines: u64, total_lines: u64) -> (out: Option<Self>)
            ensures
                (covered_lines <= total_lines) <==> out is Some,
                out matches Some(r) ==> (r.spec_covered_lines() == covered_lines
                    && r.spec_total_lines() == total_lines),
        {
            if covered_lines <= total_lines {
                Some(Self { covered_lines, total_lines })
            } else {
                None
            }
        }

        /// Return the covered production line count.
        #[inline]
        #[must_use]
        pub const fn covered_lines(self) -> (out: u64)
            ensures
                out == self.spec_covered_lines(),
                out <= self.spec_total_lines(),
        {
            #[cfg(verus_keep_ghost)]
            proof {
                vstd::prelude::use_type_invariant(self);
            }
            self.covered_lines
        }

        /// Return the total production line count.
        #[inline]
        #[must_use]
        pub const fn total_lines(self) -> (out: u64)
            ensures
                out == self.spec_total_lines(),
                self.spec_covered_lines() <= out,
        {
            #[cfg(verus_keep_ghost)]
            proof {
                vstd::prelude::use_type_invariant(self);
            }
            self.total_lines
        }

        /// Return the uncovered production line count (`total_lines - covered_lines`).
        #[inline]
        #[must_use]
        pub const fn uncovered_lines(self) -> (out: u64)
            ensures
                out == self.spec_total_lines() - self.spec_covered_lines(),
        {
            self.total_lines() - self.covered_lines()
        }

        /// Return `true` iff `self` stagnated on uncovered lines compared to `previous`.
        #[inline]
        #[must_use]
        pub const fn is_plateau_after(self, previous: Self) -> (out: bool)
            ensures
                out <==> (self.spec_covered_lines() < self.spec_total_lines()
                    && self.spec_covered_lines() <= previous.spec_covered_lines()),
        {
            self.uncovered_lines() > 0 && self.covered_lines() <= previous.covered_lines()
        }
    }

    impl WatchPassKind {
        /// Map this verification pass to its authorized [`SignalSource`].
        #[inline]
        #[must_use]
        pub const fn signal_source(self) -> (out: SignalSource)
            ensures
                self == Self::StaticVerify <==> out == SignalSource::StaticVerify,
                self == Self::DstSweep <==> out == SignalSource::DstSweep,
                self == Self::DstCovProbe <==> out == SignalSource::DstCov,
                self == Self::DstMutantsProbe <==> out == SignalSource::DstMutants,
                out.spec_is_automated(),
        {
            match self {
                Self::StaticVerify => SignalSource::StaticVerify,
                Self::DstSweep => SignalSource::DstSweep,
                Self::DstCovProbe => SignalSource::DstCov,
                Self::DstMutantsProbe => SignalSource::DstMutants,
            }
        }

        /// Map this verification pass to its governing [`WorkStratum`].
        #[inline]
        #[must_use]
        pub const fn work_stratum(self) -> (out: WorkStratum)
            ensures
                self == Self::StaticVerify <==> out == WorkStratum::L3,
                self != Self::StaticVerify <==> out == WorkStratum::L2,
        {
            match self {
                Self::StaticVerify => WorkStratum::L3,
                Self::DstSweep | Self::DstCovProbe | Self::DstMutantsProbe => WorkStratum::L2,
            }
        }

        /// Map this verification pass to its target [`PreventionLayer`].
        #[inline]
        #[must_use]
        pub const fn prevention_layer(self) -> (out: PreventionLayer)
            ensures
                self == Self::StaticVerify <==> out == PreventionLayer::DeterministicTool,
                self != Self::StaticVerify <==> out == PreventionLayer::Evaluation,
        {
            match self {
                Self::StaticVerify => PreventionLayer::DeterministicTool,
                Self::DstSweep | Self::DstCovProbe | Self::DstMutantsProbe => {
                    PreventionLayer::Evaluation
                }
            }
        }

        /// Verify that every [`WatchPassKind`] is authorized to emit [`ClaimStatus::Observed`].
        #[inline]
        #[must_use]
        pub const fn authorizes_observed(self) -> (out: bool)
            ensures
                out,
        {
            self.signal_source().allows_status(ClaimStatus::Observed)
        }
    }

    impl WatchPassOutcome {
        /// Ghost specification predicate for whether this outcome advances a commit seed cursor.
        pub open spec fn spec_advances_seed_cursor(self) -> bool {
            self == Self::Passed || self == Self::OracleFailed
        }

        /// Ghost specification predicate for whether this outcome represents a failure
        /// (`OracleFailed` or `HarnessFailed`) that persists bounded pass output artifacts.
        pub open spec fn spec_is_failure(self) -> bool {
            self == Self::OracleFailed || self == Self::HarnessFailed
        }

        /// Return `true` iff this outcome emits a [`ClaimStatus::Observed`] `SignalEvent`.
        #[inline]
        #[must_use]
        pub const fn emits_signal(self) -> (out: bool)
            ensures
                out <==> self != Self::Preempted,
        {
            !matches!(self, Self::Preempted)
        }

        /// Return `true` iff this pass exited cleanly with status `0`.
        #[inline]
        #[must_use]
        pub const fn is_passed(self) -> (out: bool)
            ensures
                out <==> self == Self::Passed,
        {
            matches!(self, Self::Passed)
        }

        /// Return `true` iff this outcome is either [`Self::OracleFailed`] or
        /// [`Self::HarnessFailed`].
        #[inline]
        #[must_use]
        pub const fn is_failure(self) -> (out: bool)
            ensures
                out <==> self.spec_is_failure(),
                out <==> (self == Self::OracleFailed || self == Self::HarnessFailed),
        {
            matches!(self, Self::OracleFailed | Self::HarnessFailed)
        }

        /// Return `true` iff a completed `DstSweep` outcome advances the commit seed cursor.
        ///
        /// Only [`Self::Passed`] and [`Self::OracleFailed`] prove that every required
        /// simulation track finished the requested window; [`Self::HarnessFailed`],
        /// [`Self::TimedOut`], and [`Self::Preempted`] never advance the cursor.
        #[inline]
        #[must_use]
        pub const fn advances_seed_cursor(self) -> (out: bool)
            ensures
                out <==> self.spec_advances_seed_cursor(),
                out <==> (self == Self::Passed || self == Self::OracleFailed),
                self == Self::HarnessFailed ==> !out,
                self == Self::TimedOut ==> !out,
                self == Self::Preempted ==> !out,
        {
            matches!(self, Self::Passed | Self::OracleFailed)
        }
    }

    /// Return `true` iff a commit window with `consecutive_harness_failures`
    /// consecutive [`WatchPassOutcome::HarnessFailed`] attempts may still be retried.
    #[inline]
    #[must_use]
    pub const fn allows_harness_retry(consecutive_harness_failures: u8) -> (out: bool)
        ensures
            out <==> consecutive_harness_failures < MAX_CONSECUTIVE_HARNESS_FAILURES,
    {
        consecutive_harness_failures < MAX_CONSECUTIVE_HARNESS_FAILURES
    }

    /// Update a commit window's consecutive harness-failure counter after one
    /// `DstSweep` pass finishes with `outcome`.
    #[inline]
    #[must_use]
    pub const fn next_harness_failure_streak(
        current: u8,
        outcome: WatchPassOutcome,
    ) -> (out: u8)
        ensures
            outcome.spec_advances_seed_cursor() ==> out == 0,
            outcome == WatchPassOutcome::HarnessFailed ==> (
                (current < MAX_CONSECUTIVE_HARNESS_FAILURES ==> out == current + 1)
                && (current >= MAX_CONSECUTIVE_HARNESS_FAILURES
                    ==> out == MAX_CONSECUTIVE_HARNESS_FAILURES)
            ),
            (!outcome.spec_advances_seed_cursor() && outcome != WatchPassOutcome::HarnessFailed)
                ==> out == current,
    {
        match outcome {
            WatchPassOutcome::Passed | WatchPassOutcome::OracleFailed => 0,
            WatchPassOutcome::HarnessFailed => {
                if current < MAX_CONSECUTIVE_HARNESS_FAILURES {
                    current + 1
                } else {
                    MAX_CONSECUTIVE_HARNESS_FAILURES
                }
            }
            WatchPassOutcome::TimedOut | WatchPassOutcome::Preempted => current,
        }
    }

    impl WatchCycleLimit {
        /// Decide whether the watch loop must halt after `completed_cycles`
        /// given cooperative `interrupted` state.
        #[inline]
        #[must_use]
        pub const fn stop_reason_after_cycle(
            self,
            completed_cycles: u32,
            interrupted: bool,
        ) -> (out: Option<WatchStopReason>)
            ensures
                interrupted ==> out == Some(WatchStopReason::Interrupted),
                (!interrupted && self == Self::Once && completed_cycles >= 1)
                    ==> out == Some(WatchStopReason::CompletedOnce),
                (!interrupted && self == Self::Once && completed_cycles == 0)
                    ==> out.is_none(),
                (!interrupted && self == Self::UntilInterrupted)
                    ==> out.is_none(),
                match self {
                    Self::Bounded(limit) if !interrupted => {
                        (completed_cycles >= limit@
                            ==> out == Some(WatchStopReason::MaxCyclesReached))
                            && (completed_cycles < limit@ ==> out.is_none())
                    }
                    _ => true,
                },
        {
            if interrupted {
                return Some(WatchStopReason::Interrupted);
            }
            match self {
                Self::Once => {
                    if completed_cycles >= 1 {
                        Some(WatchStopReason::CompletedOnce)
                    } else {
                        None
                    }
                }
                Self::Bounded(limit) => {
                    if completed_cycles >= limit.as_u32() {
                        Some(WatchStopReason::MaxCyclesReached)
                    } else {
                        None
                    }
                }
                Self::UntilInterrupted => None,
            }
        }
    }
    /// Pure decision inputs for [`plan_cycle_passes_verified`].
    pub(crate) struct CyclePassPlanInput {
        pub(crate) exploration_mode: WatchExplorationMode,
        pub(crate) max_passes: WatchMaxPasses,
        pub(crate) dst_seeds: SeedCount,
        pub(crate) cov_probe_every: Option<WatchProbeCadence>,
        pub(crate) mutants_probe_every: Option<WatchProbeCadence>,
        pub(crate) static_verified: bool,
        pub(crate) next_seed: u64,
        pub(crate) completed_windows: u32,
        pub(crate) consecutive_harness_failures: u8,
    }

    /// Quantifier-free specification predicate for whether `passes` contains `target`.
    pub open spec fn spec_passes_contain(
        passes: Seq<WatchPassKind>,
        target: WatchPassKind,
    ) -> bool
        decreases passes.len(),
    {
        if passes.len() == 0 {
            false
        } else {
            passes.last() == target || spec_passes_contain(passes.drop_last(), target)
        }
    }

    proof fn lemma_push_pass_membership(
        passes: Seq<WatchPassKind>,
        pushed: WatchPassKind,
    )
        ensures
            spec_passes_contain(passes.push(pushed), WatchPassKind::StaticVerify)
                <==> (pushed == WatchPassKind::StaticVerify
                    || spec_passes_contain(passes, WatchPassKind::StaticVerify)),
            spec_passes_contain(passes.push(pushed), WatchPassKind::DstSweep)
                <==> (pushed == WatchPassKind::DstSweep
                    || spec_passes_contain(passes, WatchPassKind::DstSweep)),
            spec_passes_contain(passes.push(pushed), WatchPassKind::DstCovProbe)
                <==> (pushed == WatchPassKind::DstCovProbe
                    || spec_passes_contain(passes, WatchPassKind::DstCovProbe)),
            spec_passes_contain(passes.push(pushed), WatchPassKind::DstMutantsProbe)
                <==> (pushed == WatchPassKind::DstMutantsProbe
                    || spec_passes_contain(passes, WatchPassKind::DstMutantsProbe)),
    {
        let next = passes.push(pushed);
        assert(next.last() == pushed);
        assert(next.drop_last() == passes);
    }

    /// Exact specification predicate for whether one watch cycle meets pass-budget and
    /// seed-cursor eligibility to schedule a bounded DST sweep, prior to the
    /// consecutive-harness-failure halt gate in `spec_cycle_passes`.
    pub open spec fn spec_cycle_has_dst_pass(
        max_passes: WatchMaxPasses,
        next_seed: u64,
    ) -> bool {
        max_passes@ >= 2 && next_seed <= MAX_SEED_CURSOR
    }

    /// Exact specification predicate for whether one watch cycle schedules a coverage or
    /// mutation probe under an optional periodic cadence.
    pub open spec fn spec_cycle_probe_scheduled(
        is_initial: bool,
        has_dst: bool,
        initial_budget_includes_probe: bool,
        cadence: Option<WatchProbeCadence>,
        window_idx: u32,
    ) -> bool {
        match cadence {
            Some(c) => has_dst && window_idx > 0 && window_idx % (c@ as u32) == 0,
            None => is_initial && initial_budget_includes_probe,
        }
    }

    /// Exact ordered pass sequence scheduled for one watch cycle.
    pub(crate) open spec fn spec_cycle_passes(input: &CyclePassPlanInput) -> Seq<WatchPassKind> {
        if input.consecutive_harness_failures >= MAX_CONSECUTIVE_HARNESS_FAILURES {
            Seq::empty()
        } else {
            let is_initial =
                input.exploration_mode != WatchExplorationMode::Continuous
                    || !input.static_verified;
            let has_dst = spec_cycle_has_dst_pass(input.max_passes, input.next_seed);
            let window_idx = if input.completed_windows == u32::MAX {
                u32::MAX
            } else {
                (input.completed_windows + 1) as u32
            };
            let run_cov = spec_cycle_probe_scheduled(
                is_initial,
                has_dst,
                input.max_passes@ >= 3,
                input.cov_probe_every,
                window_idx,
            );
            let run_mutants = spec_cycle_probe_scheduled(
                is_initial,
                has_dst,
                input.max_passes@ == 4,
                input.mutants_probe_every,
                window_idx,
            );
            let s0: Seq<WatchPassKind> = Seq::empty();
            let s1 = if is_initial { s0.push(WatchPassKind::StaticVerify) } else { s0 };
            let s2 = if has_dst { s1.push(WatchPassKind::DstSweep) } else { s1 };
            let s3 = if run_cov { s2.push(WatchPassKind::DstCovProbe) } else { s2 };
            if run_mutants { s3.push(WatchPassKind::DstMutantsProbe) } else { s3 }
        }
    }

    /// Formal proof derived from [`spec_cycle_passes`] that periodic probes never trigger
    /// unless a bounded DST pass is also scheduled in the cycle (whether because
    /// `max_passes == 1` or because `next_seed > MAX_SEED_CURSOR`).
    pub(crate) proof fn lemma_periodic_probes_require_dst_pass(input: &CyclePassPlanInput)
        ensures
            spec_cycle_passes(input).len() <= 4,
            input.consecutive_harness_failures >= MAX_CONSECUTIVE_HARNESS_FAILURES
                ==> spec_cycle_passes(input).len() == 0,
            input.cov_probe_every is Some
                && spec_passes_contain(spec_cycle_passes(input), WatchPassKind::DstCovProbe)
                ==> spec_passes_contain(spec_cycle_passes(input), WatchPassKind::DstSweep),
            input.mutants_probe_every is Some
                && spec_passes_contain(spec_cycle_passes(input), WatchPassKind::DstMutantsProbe)
                ==> spec_passes_contain(spec_cycle_passes(input), WatchPassKind::DstSweep),
            input.max_passes@ == 1 ==> (
                !spec_passes_contain(spec_cycle_passes(input), WatchPassKind::DstSweep)
                    && !spec_passes_contain(spec_cycle_passes(input), WatchPassKind::DstCovProbe)
                    && !spec_passes_contain(
                        spec_cycle_passes(input),
                        WatchPassKind::DstMutantsProbe,
                    )
            ),
            input.next_seed > MAX_SEED_CURSOR ==> (
                !spec_passes_contain(spec_cycle_passes(input), WatchPassKind::DstSweep)
                    && (input.cov_probe_every is Some
                        ==> !spec_passes_contain(
                            spec_cycle_passes(input),
                            WatchPassKind::DstCovProbe,
                        ))
                    && (input.mutants_probe_every is Some
                        ==> !spec_passes_contain(
                            spec_cycle_passes(input),
                            WatchPassKind::DstMutantsProbe,
                        ))
            ),
    {
        if input.consecutive_harness_failures < MAX_CONSECUTIVE_HARNESS_FAILURES {
            let is_initial =
                input.exploration_mode != WatchExplorationMode::Continuous
                    || !input.static_verified;
            let has_dst = spec_cycle_has_dst_pass(input.max_passes, input.next_seed);
            let window_idx = if input.completed_windows == u32::MAX {
                u32::MAX
            } else {
                (input.completed_windows + 1) as u32
            };
            let run_cov = spec_cycle_probe_scheduled(
                is_initial,
                has_dst,
                input.max_passes@ >= 3,
                input.cov_probe_every,
                window_idx,
            );
            let run_mutants = spec_cycle_probe_scheduled(
                is_initial,
                has_dst,
                input.max_passes@ == 4,
                input.mutants_probe_every,
                window_idx,
            );
            let s0: Seq<WatchPassKind> = Seq::empty();
            let s1 = if is_initial {
                lemma_push_pass_membership(s0, WatchPassKind::StaticVerify);
                s0.push(WatchPassKind::StaticVerify)
            } else {
                s0
            };
            let s2 = if has_dst {
                lemma_push_pass_membership(s1, WatchPassKind::DstSweep);
                s1.push(WatchPassKind::DstSweep)
            } else {
                s1
            };
            let s3 = if run_cov {
                lemma_push_pass_membership(s2, WatchPassKind::DstCovProbe);
                s2.push(WatchPassKind::DstCovProbe)
            } else {
                s2
            };
            if run_mutants {
                lemma_push_pass_membership(s3, WatchPassKind::DstMutantsProbe);
            }
        }
    }

    /// Verus-verified pass planner backing [`plan_cycle_passes`].
    fn plan_cycle_passes_verified(input: &CyclePassPlanInput) -> (out: Vec<WatchPassKind>)
        ensures
            out@ == spec_cycle_passes(input),
            out@.len() <= 4,
            input.consecutive_harness_failures >= MAX_CONSECUTIVE_HARNESS_FAILURES
                ==> out@.len() == 0,
            input.cov_probe_every is Some
                && spec_passes_contain(out@, WatchPassKind::DstCovProbe)
                ==> spec_passes_contain(out@, WatchPassKind::DstSweep),
            input.mutants_probe_every is Some
                && spec_passes_contain(out@, WatchPassKind::DstMutantsProbe)
                ==> spec_passes_contain(out@, WatchPassKind::DstSweep),
            input.max_passes@ == 1 ==> (
                !spec_passes_contain(out@, WatchPassKind::DstSweep)
                    && !spec_passes_contain(out@, WatchPassKind::DstCovProbe)
                    && !spec_passes_contain(out@, WatchPassKind::DstMutantsProbe)
            ),
            input.next_seed > MAX_SEED_CURSOR ==> (
                !spec_passes_contain(out@, WatchPassKind::DstSweep)
                    && (input.cov_probe_every is Some
                        ==> !spec_passes_contain(out@, WatchPassKind::DstCovProbe))
                    && (input.mutants_probe_every is Some
                        ==> !spec_passes_contain(out@, WatchPassKind::DstMutantsProbe))
            ),
    {
        if !allows_harness_retry(input.consecutive_harness_failures) {
            let empty: Vec<WatchPassKind> = Vec::new();
            #[cfg(verus_keep_ghost)]
            proof {
                lemma_periodic_probes_require_dst_pass(input);
                assert(empty@ =~= spec_cycle_passes(input));
            }
            return empty;
        }
        let mut planned: Vec<WatchPassKind> = Vec::with_capacity(4);
        let window_idx = if input.completed_windows == u32::MAX {
            u32::MAX
        } else {
            input.completed_windows + 1
        };
        let is_initial = !input.exploration_mode.is_continuous() || !input.static_verified;
        let has_dst = input.max_passes.includes_dst()
            && SeedWindow::try_new(input.next_seed, input.dst_seeds).is_some();

        if is_initial {
            planned.push(WatchPassKind::StaticVerify);
        }
        if has_dst {
            planned.push(WatchPassKind::DstSweep);
        }

        let run_cov = match input.cov_probe_every {
            Some(cadence) => has_dst && cadence.triggers_on_window(window_idx),
            None => is_initial && input.max_passes.includes_cov_probe(),
        };
        if run_cov {
            planned.push(WatchPassKind::DstCovProbe);
        }

        let run_mutants = match input.mutants_probe_every {
            Some(cadence) => has_dst && cadence.triggers_on_window(window_idx),
            None => is_initial && input.max_passes.includes_mutants_probe(),
        };
        if run_mutants {
            planned.push(WatchPassKind::DstMutantsProbe);
        }

        #[cfg(verus_keep_ghost)]
        proof {
            lemma_periodic_probes_require_dst_pass(input);
            assert(planned@ =~= spec_cycle_passes(input));
        }

        planned
    }
}

impl Default for WatchCycleLimit {
    #[inline]
    fn default() -> Self {
        Self::UntilInterrupted
    }
}

/// Attach `persisted_window` strictly to the final signal (`sig_idx + 1 == signal_count`)
/// of a pass so no strict prefix of emitted signals can advance a commit's durable seed
/// cursor before every failure witness of the sweep is persisted.
///
/// If `sym watch` is killed, loses power, or encounters a failed append before the final
/// signal commits, [`rehydrate_commit_states`] leaves the window uncompleted so the next run
/// re-executes it; any already-flushed earlier failure witnesses may be logged again as
/// harmless duplicate witnesses while no remaining failure is lost.
#[inline]
#[must_use]
pub const fn seed_window_for_pass_signal(
    sig_idx: usize,
    signal_count: usize,
    persisted_window: Option<SeedWindow>,
) -> Option<SeedWindow> {
    seed_window_for_pass_signal_verified(sig_idx, signal_count, persisted_window)
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SeedWindowWireDto {
    start_seed: u64,
    seed_count: SeedCount,
    next_seed: u64,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV1SeedWindowWireDto {
    start_seed: u64,
    seed_count: SeedCount,
    #[serde(rename = "workflow_seed")]
    _workflow_seed: u64,
    #[serde(rename = "schedule_seed")]
    _schedule_seed: u64,
    #[serde(rename = "fault_seed")]
    _fault_seed: u64,
    next_seed: u64,
}

impl From<SeedWindow> for SeedWindowWireDto {
    fn from(window: SeedWindow) -> Self {
        Self {
            start_seed: window.start_seed(),
            seed_count: window.seed_count(),
            next_seed: window.next_seed(),
        }
    }
}

impl TryFrom<SeedWindowWireDto> for SeedWindow {
    type Error = SeedWindowError;

    fn try_from(dto: SeedWindowWireDto) -> Result<Self, Self::Error> {
        let Some(window) = Self::try_new(dto.start_seed, dto.seed_count) else {
            return Err(SeedWindowError::StartOutOfBounds { start_seed: dto.start_seed });
        };
        if dto.next_seed != window.next_seed() {
            return Err(SeedWindowError::InconsistentNextSeed);
        }
        Ok(window)
    }
}

impl serde::Serialize for SeedWindow {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        SeedWindowWireDto::from(*self).serialize(serializer)
    }
}

impl<'de> serde::Deserialize<'de> for SeedWindow {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let dto = SeedWindowWireDto::deserialize(deserializer)?;
        Self::try_from(dto).map_err(serde::de::Error::custom)
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct DstCovReadingWireDto {
    covered_lines: u64,
    total_lines: u64,
}

impl TryFrom<DstCovReadingWireDto> for DstCovReading {
    type Error = DstCovReadingError;

    fn try_from(dto: DstCovReadingWireDto) -> Result<Self, Self::Error> {
        Self::try_new(dto.covered_lines, dto.total_lines).ok_or(DstCovReadingError {
            covered_lines: dto.covered_lines,
            total_lines: dto.total_lines,
        })
    }
}

impl serde::Serialize for DstCovReading {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        DstCovReadingWireDto {
            covered_lines: self.covered_lines(),
            total_lines: self.total_lines(),
        }
        .serialize(serializer)
    }
}

impl<'de> serde::Deserialize<'de> for DstCovReading {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let dto = DstCovReadingWireDto::deserialize(deserializer)?;
        Self::try_from(dto).map_err(serde::de::Error::custom)
    }
}

/// Validated options for the `sym watch` subcommand.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchOptions {
    /// Local Git ref watched for new commit OIDs (default `"main"`).
    pub git_ref: GitRefName,
    /// Path to the local Git repository to watch (default `"."`).
    pub repo_path: WatchRepoPath,
    /// Optional scratch root for detached worktrees and isolated `CARGO_TARGET_DIR`s.
    pub scratch_dir: Option<WatchScratchDir>,
    /// Optional path to the append-only `babl-f` JSONL signal log.
    pub signal_log_path: Option<SignalLogPath>,
    /// Poll interval in milliseconds between idle checks (`1..=60_000`).
    pub poll_ms: PollIntervalMs,
    /// Wall-clock budget in seconds per verification pass (`1..=3_600`).
    pub pass_budget_secs: WatchPassBudgetSecs,
    /// Bounded DST seed count passed to `cargo xtask dst --profile bounded --seeds <N>`.
    pub dst_seeds: SeedCount,
    /// Initial verification pass budget per commit (`1..=4`). Periodic probes can exceed
    /// this budget when `max_passes >= 2` and a DST pass is scheduled, and each configured
    /// periodic cadence (`cov_probe_every` or `mutants_probe_every`) replaces its
    /// corresponding initial budget selection independently.
    pub max_passes: WatchMaxPasses,
    /// Cycle stop policy (`Once`, `Bounded`, or `UntilInterrupted`).
    pub cycle_limit: WatchCycleLimit,
    /// Idle exploration policy (`SinglePass` v0 default or `Continuous`).
    pub exploration_mode: WatchExplorationMode,
    /// Optional periodic `dst-cov` plateau probe cadence in DST seed windows, counting the
    /// window scheduled in this cycle (`completed_windows.saturating_add(1)`, clamping
    /// `u32::MAX` to itself). Runs only in cycles that schedule a DST pass, and retries of
    /// a harness-failed or timed-out sweep can repeat due probes without advancing the
    /// cursor.
    pub cov_probe_every: Option<WatchProbeCadence>,
    /// Optional periodic diff-scoped `dst-mutants` probe cadence in DST seed windows,
    /// counting the window scheduled in this cycle (`completed_windows.saturating_add(1)`,
    /// clamping `u32::MAX` to itself). Runs only in cycles that schedule a DST pass, and
    /// retries of a harness-failed or timed-out sweep can repeat due probes without
    /// advancing the cursor.
    pub mutants_probe_every: Option<WatchProbeCadence>,
    /// Optional total per-cycle wall-clock/compute budget in milliseconds.
    pub max_window_budget_ms: Option<WatchWindowBudgetMs>,
    /// Output formatting mode (`Text` or `Json`).
    pub format: OutputFormat,
}

/// One versioned append-only line persisted in the local `babl-f` JSONL signal log.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
#[serde(try_from = "SignalLogRecordWireDto")]
pub struct SignalLogRecord {
    /// Explicit wire format discriminator (`WatchLogFormatVersion::V1` on legacy read,
    /// `WatchLogFormatVersion::CURRENT` (`2`) on newly emitted records).
    pub format_version: WatchLogFormatVersion,
    /// Causal [`EventId`] admitting `event` into [`SignalLog`].
    pub event_id: EventId,
    /// Validated `symbiote-babl` [`SignalEvent`] payload (`format_version: 1`).
    pub event: SignalEvent,
    /// Optional persisted DST seed window advancing this commit's exploration cursor.
    pub seed_window: Option<SeedWindow>,
    /// Optional persisted `dst-cov` production line coverage reading for plateau detection.
    pub coverage_reading: Option<DstCovReading>,
}

#[derive(serde::Serialize)]
struct SignalLogRecordWireOut<'a> {
    format_version: WatchLogFormatVersion,
    event_id: EventId,
    event: &'a SignalEvent,
    #[serde(skip_serializing_if = "Option::is_none")]
    seed_window: Option<SeedWindow>,
    #[serde(skip_serializing_if = "Option::is_none")]
    coverage_reading: Option<DstCovReading>,
}

impl serde::Serialize for SignalLogRecord {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        SignalLogRecordWireOut {
            format_version: WatchLogFormatVersion::CURRENT,
            event_id: self.event_id,
            event: &self.event,
            seed_window: self.seed_window,
            coverage_reading: self.coverage_reading,
        }
        .serialize(serializer)
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SignalLogRecordWireDto {
    format_version: u8,
    event_id: EventId,
    event: SignalEvent,
    #[serde(default)]
    seed_window: Option<serde_json::Value>,
    #[serde(default)]
    coverage_reading: Option<DstCovReading>,
}

fn decode_seed_window_for_version(
    format_version: WatchLogFormatVersion,
    raw: serde_json::Value,
) -> Result<SeedWindow, WatchSignalLogDecodeError> {
    if format_version.is_legacy_v1() {
        let legacy: LegacyV1SeedWindowWireDto = serde_json::from_value(raw).map_err(|err| {
            WatchSignalLogDecodeError::InvalidSeedWindow {
                version: format_version.as_u8(),
                detail: err.to_string(),
            }
        })?;
        SeedWindow::try_from(SeedWindowWireDto {
            start_seed: legacy.start_seed,
            seed_count: legacy.seed_count,
            next_seed: legacy.next_seed,
        })
        .map_err(|err| WatchSignalLogDecodeError::InvalidSeedWindow {
            version: format_version.as_u8(),
            detail: err.to_string(),
        })
    } else {
        serde_json::from_value(raw).map_err(|err| WatchSignalLogDecodeError::InvalidSeedWindow {
            version: format_version.as_u8(),
            detail: err.to_string(),
        })
    }
}

impl TryFrom<SignalLogRecordWireDto> for SignalLogRecord {
    type Error = WatchSignalLogDecodeError;

    fn try_from(dto: SignalLogRecordWireDto) -> Result<Self, Self::Error> {
        let format_version = WatchLogFormatVersion::decode_wire(dto.format_version)?;
        let seed_window = match dto.seed_window {
            Some(raw) => Some(decode_seed_window_for_version(format_version, raw)?),
            None => None,
        };
        Ok(Self {
            format_version,
            event_id: dto.event_id,
            event: dto.event,
            seed_window,
            coverage_reading: dto.coverage_reading,
        })
    }
}

/// Observable execution outcome of one verification pass during `sym watch`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchPassRecord {
    /// Exact immutable Git commit OID evaluated by this pass.
    pub commit_oid: GitOid,
    /// Verification pass kind (`StaticVerify`, `DstSweep`, `DstCovProbe`, or `DstMutantsProbe`).
    pub pass: WatchPassKind,
    /// Outcome of this verification pass (`Passed`, `OracleFailed`, `HarnessFailed`, `TimedOut`, or `Preempted`).
    pub outcome: WatchPassOutcome,
    /// Elapsed monotonic milliseconds measured through `ClockPort`.
    pub elapsed_ms: u64,
    /// Causal [`EventId`] emitted to the `babl-f` JSONL signal log, if any.
    pub event_id: Option<EventId>,
    /// Persisted DST seed window covered by this pass, if any.
    pub seed_window: Option<SeedWindow>,
}

/// Continuous exploration telemetry summary attached to [`WatchReport`] in continuous mode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchExplorationSummary {
    /// Active exploration policy (`Continuous`).
    pub mode: WatchExplorationMode,
    /// Total non-overlapping DST seed windows executed across all commits.
    pub seed_windows_executed: u32,
    /// Total uncovered coverage plateaus detected by periodic `dst-cov` probes.
    pub coverage_plateaus_detected: u32,
    /// Total surviving-mutant witnesses detected by diff-scoped `dst-mutants` probes.
    pub surviving_mutants_detected: u32,
}

/// Observable summary returned when `sym watch` exits cleanly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchReport {
    /// Watched local Git ref name.
    pub git_ref: GitRefName,
    /// Watched repository directory path.
    pub repo_path: WatchRepoPath,
    /// Resolved scratch root directory used for detached worktrees and isolated target dirs.
    pub scratch_dir: WatchScratchDir,
    /// Resolved append-only `babl-f` JSONL signal log path.
    pub signal_log_path: SignalLogPath,
    /// Reason why the watch loop exited.
    pub stop_reason: WatchStopReason,
    /// Total poll cycles executed.
    pub cycles_executed: u32,
    /// Total distinct commit evaluation runs started.
    pub commits_evaluated: u32,
    /// Total mid-cycle preemptions caused by a newer commit OID arriving on `git_ref`.
    pub preemptions: u32,
    /// Total `ClaimStatus::Observed` [`SignalEvent`] records appended to the JSONL signal log.
    pub signals_emitted: u32,
    /// Total scratch worktrees cleaned up across startup, preemption, and exit.
    pub cleaned_worktrees: u32,
    /// Most recent commit OID that completed all configured passes without preemption.
    pub last_completed_commit: Option<GitOid>,
    /// Ordered list of executed or preempted pass records.
    pub passes: Vec<WatchPassRecord>,
    /// Optional continuous exploration summary (populated when `--continuous` is active).
    pub exploration: Option<WatchExplorationSummary>,
}

/// Active detached scratch worktree and isolated Cargo target directory pair
/// owned for one pinned Git commit OID.
///
/// The zero-branch `Drop` implementation guarantees filesystem removal even on
/// unexpected unwinding; normal lifecycle exits call [`CommitBuildCache::clear`]
/// first so Git worktree metadata is pruned cleanly as well.
pub struct PinnedCommitWorktree {
    commit_oid: GitOid,
    worktree_path: PathBuf,
    worktree_dir: WorkingDir,
    target_path: PathBuf,
    target_dir: WorkingDir,
}

impl PinnedCommitWorktree {
    /// Path to the pinned scratch worktree directory on disk.
    #[must_use]
    pub fn worktree_path(&self) -> &Path {
        &self.worktree_path
    }

    /// Path to the isolated Cargo target directory paired with this worktree.
    #[must_use]
    pub fn target_path(&self) -> &Path {
        &self.target_path
    }
}

impl Drop for PinnedCommitWorktree {
    fn drop(&mut self) {
        drop(fs::remove_dir_all(&self.worktree_path));
        drop(fs::remove_dir_all(&self.target_path));
    }
}

/// Single-slot owner of at most one pinned scratch worktree and isolated Cargo
/// target directory keyed by immutable Git commit OID.
///
/// Enforces by construction that consecutive cycles on one commit reuse the
/// same worktree and build cache, while switching commits removes the prior
/// worktree and build cache before creating the replacement so at most one
/// active build exists on disk per watcher at any time.
pub struct CommitBuildCache {
    active: Option<PinnedCommitWorktree>,
}

impl CommitBuildCache {
    /// Construct an empty build cache holding no pinned worktree.
    #[must_use]
    pub fn empty() -> Self {
        Self { active: None }
    }

    /// Remove any active worktree and build cache, returning `true` when an entry was cleared.
    pub fn clear(
        &mut self,
        runner: &mut dyn ProcessRunner,
        repo_path: &WatchRepoPath,
        timeout: CliTimeoutSecs,
    ) -> bool {
        let Some(active) = self.active.take() else {
            return false;
        };
        cleanup_worktree_path(
            runner,
            repo_path,
            &active.worktree_path,
            &active.target_path,
            timeout,
        );
        true
    }

    /// Reuse, pin fresh, or replace the cached detached worktree for `commit_oid`.
    ///
    /// # Errors
    ///
    /// Returns [`RunnerError`] if pinning the detached worktree or creating its target directory fails.
    pub fn ensure_for_commit(
        &mut self,
        runner: &mut dyn ProcessRunner,
        repo_path: &WatchRepoPath,
        scratch_dir: &Path,
        commit_oid: &GitOid,
        temp_id: &dyn TempIdPort,
        timeout: CliTimeoutSecs,
    ) -> Result<(&PinnedCommitWorktree, bool), RunnerError> {
        let action = plan_build_cache_action(
            self.active.as_ref().map(|existing| existing.commit_oid == *commit_oid),
        );
        let cleaned_prior = match action {
            WatchBuildCacheAction::Reuse | WatchBuildCacheAction::PinFresh => false,
            WatchBuildCacheAction::Replace => self.clear(runner, repo_path, timeout),
        };
        let active = if let Some(ref existing) = self.active {
            existing
        } else {
            let pinned = pin_detached_worktree(
                runner,
                repo_path,
                scratch_dir,
                commit_oid,
                temp_id,
                timeout,
            )?;
            self.active.insert(pinned)
        };
        Ok((active, cleaned_prior))
    }
}

/// Rehydrated per-commit exploration cursor and probe state.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CommitExplorationState {
    /// Next starting DST seed cursor for this commit.
    pub next_seed: u64,
    /// Number of completed DST seed windows for this commit.
    pub completed_windows: u32,
    /// Number of consecutive harness failures observed without a finished receipt.
    pub consecutive_harness_failures: u8,
    /// Most recent parsed `dst-cov` line coverage reading.
    pub last_cov_reading: Option<DstCovReading>,
    /// Whether `StaticVerify` has already completed for this commit.
    pub static_verified: bool,
    /// Most recent causal [`EventId`] emitted by `sym watch` for this commit.
    pub last_event_id: Option<EventId>,
}

/// Outcome of running planned verification passes inside one pinned worktree.
struct CommitPassesOutcome {
    completed: bool,
    preempted_by: Option<GitOid>,
    emitted: u32,
    seed_windows_executed: u32,
    coverage_plateaus_detected: u32,
    surviving_mutants_detected: u32,
    records: Vec<WatchPassRecord>,
}

/// Parse a validated [`WorkingDir`] for `sym watch` subprocess execution.
///
/// # Errors
///
/// Returns [`RunnerError::InvalidConfig`] when `raw` violates [`WorkingDir`] bounds.
pub fn parse_watch_working_dir(raw: String) -> Result<WorkingDir, RunnerError> {
    WorkingDir::try_new(raw).map_err(|err| RunnerError::InvalidConfig {
        field: "watch_working_dir",
        detail: err.to_string(),
    })
}

/// Build a bounded [`CommandSpec`] for `sym watch` subprocess execution.
///
/// # Errors
///
/// Returns [`RunnerError::InvalidConfig`] if program, args, or working directory fail validation.
pub fn build_watch_command_spec(
    program: &str,
    args: Vec<String>,
    working_dir: Option<&str>,
) -> Result<CommandSpec, RunnerError> {
    let program = ProgramName::try_new(program.to_owned()).map_err(|err| {
        RunnerError::InvalidConfig { field: "watch_command", detail: err.to_string() }
    })?;
    let args = CommandArgs::try_new(args).map_err(|err| RunnerError::InvalidConfig {
        field: "watch_command_args",
        detail: err.to_string(),
    })?;
    let working_dir = match working_dir {
        Some(dir) => Some(parse_watch_working_dir(dir.to_owned())?),
        None => None,
    };
    Ok(CommandSpec { program, args, stdin: CommandStdin::empty(), working_dir })
}

/// Parse a validated [`SignalSummary`] for `sym watch` signals.
///
/// # Errors
///
/// Returns [`RunnerError::InvalidConfig`] when `raw` violates [`SignalSummary`] bounds.
pub fn parse_signal_summary(raw: String) -> Result<SignalSummary, RunnerError> {
    SignalSummary::try_new(raw).map_err(|err| RunnerError::InvalidConfig {
        field: "watch_signal_summary",
        detail: err.to_string(),
    })
}

/// Closed scope of a parsed `DST-FAILURE` diagnostic line emitted by `cargo xtask dst`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DstFailureScope {
    /// Failure isolated to one simulation seed with its standalone repeatability check outcome.
    SingleSeed {
        /// Failing simulation seed.
        seed: u64,
        /// Whether the failing seed reproduced when executed alone.
        repeats: bool,
    },
    /// Failure affecting a whole seed window such as a window-level fault floor.
    WholeWindow {
        /// Inclusive starting seed of the failing window.
        start_seed: u64,
        /// Number of seeds covered by the failing window (`>= 1`).
        seeds: NonZeroU32,
    },
}

/// Structured diagnostic metadata parsed from one `DST-FAILURE` line emitted by `cargo xtask dst`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct DstFailureWitness {
    /// Failing simulation track name (for example `power_loss` or `continuous_sweep`).
    pub track: String,
    /// Single-seed or whole-window failure scope.
    pub scope: DstFailureScope,
    /// Confluence trial count executed for the failing track (`>= 1`).
    pub trials: NonZeroU8,
    /// Exact replay command emitted by `cargo xtask dst`.
    pub replay: String,
    /// Error summary emitted after `error=` on the failure line.
    pub error: String,
}

impl DstFailureWitness {
    /// Return the primary seed (`seed` for single-seed failures, `start_seed` for whole-window failures).
    #[inline]
    #[must_use]
    pub const fn seed(&self) -> u64 {
        match self.scope {
            DstFailureScope::SingleSeed { seed, .. } => seed,
            DstFailureScope::WholeWindow { start_seed, .. } => start_seed,
        }
    }

    /// Format a single-line observation detail carrying track, seed scope, trials,
    /// optional SHA-256 artifact digest, replay command, and error text.
    #[must_use]
    pub fn format_summary_detail(&self, artifact_digest: Option<&ArtifactDigest>) -> String {
        let mut detail = match self.scope {
            DstFailureScope::SingleSeed { seed, repeats } => format!(
                "track={} seed={} trials={} repeats={}",
                self.track,
                seed,
                self.trials.get(),
                repeats,
            ),
            DstFailureScope::WholeWindow { start_seed, seeds } => format!(
                "track={} start_seed={} seeds={} trials={}",
                self.track,
                start_seed,
                seeds.get(),
                self.trials.get(),
            ),
        };
        if let Some(digest) = artifact_digest {
            let _ = write!(detail, " artifact={}", digest.as_str());
        }
        let _ = write!(detail, " replay=\"{}\" error={}", self.replay, self.error);
        detail
    }

    /// Convert this failure diagnostic into a [`ReproWitness::DstSeed`] linked to `scenario_tag`.
    #[must_use]
    pub fn to_repro_witness_with_tag(
        &self,
        scenario_tag: &str,
        artifact_digest: Option<ArtifactDigest>,
    ) -> Option<ReproWitness> {
        RequirementTag::parse(scenario_tag).ok().map(|scenario| ReproWitness::DstSeed {
            seed: self.seed(),
            scenario,
            artifact_digest,
        })
    }

    /// Convert this failure diagnostic into a [`ReproWitness::DstSeed`] linked to `@SIM-30`.
    #[must_use]
    pub fn to_repro_witness(
        &self,
        artifact_digest: Option<ArtifactDigest>,
    ) -> Option<ReproWitness> {
        self.to_repro_witness_with_tag(WATCH_DST_FAILURE_TAG, artifact_digest)
    }
}

/// Construct a validated [`CausalParents`] list for a `sym watch` signal.
///
/// # Errors
///
/// Returns [`RunnerError::InvalidConfig`] on duplicate or oversized parents.
pub fn build_causal_parents(ids: Vec<EventId>) -> Result<CausalParents, RunnerError> {
    CausalParents::try_new(ids).map_err(|err| RunnerError::InvalidConfig {
        field: "watch_causal_parents",
        detail: err.to_string(),
    })
}

/// Construct a validated [`LinkedTags`] list for a `sym watch` signal.
///
/// # Errors
///
/// Returns [`RunnerError::InvalidConfig`] on duplicate or oversized tags.
pub fn build_linked_tags(tags: Vec<RequirementTag>) -> Result<LinkedTags, RunnerError> {
    LinkedTags::try_new(tags).map_err(|err| RunnerError::InvalidConfig {
        field: "watch_linked_tags",
        detail: err.to_string(),
    })
}

/// Construct a validated [`SignalEvent`] from `params`.
///
/// # Errors
///
/// Returns [`RunnerError::InvalidConfig`] on domain invariant violations.
pub fn parse_signal_event_params(params: SignalEventParams) -> Result<SignalEvent, RunnerError> {
    SignalEvent::try_new(params).map_err(|err| RunnerError::InvalidConfig {
        field: "watch_signal_event",
        detail: err.to_string(),
    })
}

/// Allocate the next monotonic [`EventId`] for [`WATCH_PRODUCER_ID`].
///
/// # Errors
///
/// Returns [`RunnerError::InvalidConfig`] if sequence allocation fails.
pub fn next_watch_event_id(last_seq: u64) -> Result<EventId, RunnerError> {
    let next_seq = last_seq.saturating_add(1);
    EventId::try_new(WATCH_PRODUCER_ID, next_seq).map_err(|err| RunnerError::InvalidConfig {
        field: "watch_event_id",
        detail: err.to_string(),
    })
}

/// Exhaustively encode every [`ReproWitness`] variant and field into canonical
/// `symbiote-babl` wire JSON so adding a witness variant or field fails at compile time.
#[must_use]
pub fn encode_repro_witness_json(witness: &ReproWitness) -> serde_json::Value {
    match witness {
        ReproWitness::DstSeed { seed, scenario, artifact_digest } => {
            let mut obj = serde_json::Map::from_iter([
                ("witness_kind".to_owned(), serde_json::Value::from("dst_seed")),
                ("seed".to_owned(), serde_json::Value::from(*seed)),
                ("scenario".to_owned(), serde_json::Value::from(scenario.to_string())),
            ]);
            if let Some(digest) = artifact_digest {
                drop(obj.insert(
                    "artifact_digest".to_owned(),
                    serde_json::Value::from(digest.as_str()),
                ));
            }
            serde_json::Value::Object(obj)
        }
        ReproWitness::SurvivingMutant { mutant, target_crate, artifact_digest } => {
            let mut obj = serde_json::Map::from_iter([
                ("witness_kind".to_owned(), serde_json::Value::from("surviving_mutant")),
                ("mutant".to_owned(), serde_json::Value::from(mutant.as_str())),
                ("target_crate".to_owned(), serde_json::Value::from(target_crate.as_str())),
            ]);
            if let Some(digest) = artifact_digest {
                drop(obj.insert(
                    "artifact_digest".to_owned(),
                    serde_json::Value::from(digest.as_str()),
                ));
            }
            serde_json::Value::Object(obj)
        }
        ReproWitness::HistoricalBacktest {
            fix_commit,
            pre_fix_caught,
            post_fix_false_positives,
            detector_rule,
        } => json!({
            "witness_kind": "historical_backtest",
            "fix_commit": fix_commit.as_str(),
            "pre_fix_caught": *pre_fix_caught,
            "post_fix_false_positives": *post_fix_false_positives,
            "detector_rule": detector_rule.as_str(),
        }),
        ReproWitness::ArtifactEvidence { digest } => json!({
            "witness_kind": "artifact_evidence",
            "digest": digest.as_str(),
        }),
    }
}

/// Encode one `sym watch` observation record as a canonical JSONL line string.
#[must_use]
pub fn encode_observation_record_json(
    event_id: EventId,
    event: &SignalEvent,
    summary: &SignalSummary,
    target_layer: PreventionLayer,
    witness: Option<&ReproWitness>,
    seed_window: Option<SeedWindow>,
    coverage_reading: Option<DstCovReading>,
) -> String {
    let affected_crates: Vec<serde_json::Value> = event
        .affected_crates()
        .as_slice()
        .iter()
        .map(|crate_name| serde_json::Value::from(crate_name.as_str()))
        .collect();
    let linked_tags: Vec<serde_json::Value> = event
        .linked_tags()
        .as_slice()
        .iter()
        .map(|tag| serde_json::Value::from(tag.to_string()))
        .collect();
    let parents: Vec<serde_json::Value> = event
        .causal_parents()
        .as_slice()
        .iter()
        .map(|parent| json!({ "producer": *parent.producer(), "seq": *parent.seq() }))
        .collect();
    let mut body = serde_json::Map::from_iter([
        ("kind".to_owned(), serde_json::Value::from("observation")),
        ("summary".to_owned(), serde_json::Value::from(summary.as_str())),
        ("target_layer".to_owned(), serde_json::Value::from(target_layer.as_str())),
    ]);
    if let Some(repro) = witness {
        drop(body.insert("witness".to_owned(), encode_repro_witness_json(repro)));
    }
    let mut root = serde_json::Map::from_iter([
        (
            "format_version".to_owned(),
            serde_json::Value::from(WatchLogFormatVersion::CURRENT.as_u8()),
        ),
        (
            "event_id".to_owned(),
            json!({
                "producer": *event_id.producer(),
                "seq": *event_id.seq(),
            }),
        ),
        (
            "event".to_owned(),
            json!({
                "format_version": event.format_version().as_inner().get(),
                "source": event.source().as_str(),
                "stratum": event.stratum().as_str(),
                "status": event.status().as_str(),
                "commit_oid": event.commit_oid().as_str(),
                "affected_crates": affected_crates,
                "linked_tags": linked_tags,
                "causal_parents": parents,
                "body": serde_json::Value::Object(body),
            }),
        ),
    ]);
    if let Some(window) = seed_window {
        drop(root.insert(
            "seed_window".to_owned(),
            json!({
                "start_seed": window.start_seed(),
                "seed_count": window.seed_count().as_u32(),
                "next_seed": window.next_seed(),
            }),
        ));
    }
    if let Some(reading) = coverage_reading {
        drop(root.insert(
            "coverage_reading".to_owned(),
            json!({
                "covered_lines": reading.covered_lines(),
                "total_lines": reading.total_lines(),
            }),
        ));
    }
    serde_json::Value::Object(root).to_string()
}

/// Parse the total production line coverage summary (`TOTAL ... (lines: C/T)`)
/// emitted by `cargo xtask dst-cov`.
#[must_use]
pub fn parse_dst_cov_reading(stdout: &str) -> Option<DstCovReading> {
    for line in stdout.lines() {
        if !line.trim_ascii_start().starts_with("TOTAL") {
            continue;
        }
        let (_, after_prefix) = line.split_once("(lines: ")?;
        let (pair, _) = after_prefix.split_once(')')?;
        let (cov_raw, total_raw) = pair.split_once('/')?;
        let covered = cov_raw.trim_ascii().parse::<u64>().ok()?;
        let total = total_raw.trim_ascii().parse::<u64>().ok()?;
        return DstCovReading::try_new(covered, total);
    }
    None
}

/// Extract the owning [`CrateName`] from a surviving mutant descriptor, falling back to `fallback_crate`.
#[must_use]
pub fn extract_mutant_crate_name_with_fallback(
    descriptor: &str,
    fallback_crate: &str,
) -> Option<CrateName> {
    if let Some((_, tail)) =
        descriptor.split_once("crates/").or_else(|| descriptor.split_once("apps/"))
    {
        let raw = tail.split_once('/').map_or(tail, |(head, _)| head);
        if let Ok(parsed) = CrateName::try_new(raw.to_owned()) {
            return Some(parsed);
        }
    }
    CrateName::try_new(fallback_crate.to_owned()).ok()
}

/// Parse the first `MISSED` surviving mutant witness with an explicit fallback crate name.
#[must_use]
pub fn parse_surviving_mutant_witness_with_fallback(
    stdout: &str,
    stderr: &str,
    fallback_crate: &str,
    artifact_digest: Option<ArtifactDigest>,
) -> Option<ReproWitness> {
    for line in stdout.lines().chain(stderr.lines()) {
        let trimmed = line.trim_ascii();
        let Some(rest) = trimmed.strip_prefix("MISSED") else {
            continue;
        };
        let descriptor = rest.trim_ascii();
        if descriptor.is_empty() {
            continue;
        }
        let target_crate = extract_mutant_crate_name_with_fallback(descriptor, fallback_crate)?;
        let clean: String = descriptor.chars().filter(|ch| !ch.is_control()).take(256).collect();
        if let Ok(mutant) = MutantSpec::try_new(clean) {
            return Some(ReproWitness::SurvivingMutant { mutant, target_crate, artifact_digest });
        }
    }
    None
}

/// Parse the first surviving mutant line (`MISSED ...`) emitted by
/// `cargo xtask dst-mutants` into a validated [`ReproWitness::SurvivingMutant`].
#[must_use]
pub fn parse_surviving_mutant_witness(stdout: &str, stderr: &str) -> Option<ReproWitness> {
    parse_surviving_mutant_witness_with_fallback(stdout, stderr, "symbiote", None)
}

/// Parse one `DST-FAILURE` diagnostic line emitted by `cargo xtask dst`
/// (either single-seed `seed=<S> trials=<T> repeats=<BOOL>` or whole-window
/// `start_seed=<S> seeds=<N> trials=<T>`) into a structured [`DstFailureWitness`].
#[must_use]
pub fn parse_dst_failure_line(line: &str) -> Option<DstFailureWitness> {
    let rest = line.trim_ascii().strip_prefix("DST-FAILURE ")?;
    let (header, after_replay) = rest.split_once(" replay=\"")?;
    let (replay_raw, after_quote) = after_replay.split_once('"')?;
    let replay = replay_raw.trim_ascii();
    if replay.is_empty() || replay.chars().any(char::is_control) {
        return None;
    }
    let error_raw = after_quote.trim_ascii_start().strip_prefix("error=")?;
    let error: String =
        error_raw.chars().map(|ch| if ch.is_control() { ' ' } else { ch }).collect();
    let error = error.trim_ascii().to_owned();
    if error.is_empty() {
        return None;
    }

    let mut track: Option<&str> = None;
    let mut seed: Option<u64> = None;
    let mut start_seed: Option<u64> = None;
    let mut seeds: Option<NonZeroU32> = None;
    let mut trials: Option<NonZeroU8> = None;
    let mut repeats: Option<bool> = None;

    for token in header.split_ascii_whitespace() {
        let (key, val) = token.split_once('=')?;
        match key {
            "track" => {
                if val.is_empty() || val.chars().any(char::is_control) {
                    return None;
                }
                track = Some(val);
            }
            "seed" => seed = Some(val.parse::<u64>().ok()?),
            "start_seed" => start_seed = Some(val.parse::<u64>().ok()?),
            "seeds" => seeds = Some(val.parse::<NonZeroU32>().ok()?),
            "trials" => trials = Some(val.parse::<NonZeroU8>().ok()?),
            "repeats" => repeats = Some(val.parse::<bool>().ok()?),
            _ => return None,
        }
    }

    let scope = match (seed, start_seed, seeds, repeats) {
        (Some(seed), None, None, Some(repeats)) => DstFailureScope::SingleSeed { seed, repeats },
        (None, Some(start_seed), Some(seeds), None) => {
            DstFailureScope::WholeWindow { start_seed, seeds }
        }
        _ => return None,
    };

    Some(DstFailureWitness {
        track: track?.to_owned(),
        scope,
        trials: trials?,
        replay: replay.to_owned(),
        error,
    })
}

/// Explicit overflow summary emitted when a DST sweep prints more distinct
/// `DST-FAILURE` lines than [`MAX_PARSED_DST_FAILURES`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DstFailureOverflow {
    /// Exact count of all distinct printed `DST-FAILURE` lines parsed from sweep output.
    pub total_printed: usize,
    /// Number of printed failures recorded as individual `DstSeed` signals.
    pub recorded: usize,
    /// Number of printed failures omitted without an individual signal (`total_printed - recorded`).
    pub omitted: usize,
    /// Distinct tracks that had at least one printed failure omitted without a signal.
    ///
    /// Tracks with zero recorded witnesses appear first (in encounter order),
    /// followed by tracks with partial witnesses (in encounter order).
    pub omitted_tracks: Vec<String>,
}

impl DstFailureOverflow {
    /// Format a single-line observation detail reporting the total printed DST failures,
    /// recorded and omitted counts, omitted track names, and optional artifact digest.
    #[must_use]
    pub fn format_summary_detail(&self, artifact_digest: Option<&ArtifactDigest>) -> String {
        let mut detail = format!(
            "{} printed DST failures ({} recorded, {} omitted); omitted_tracks({})={}",
            self.total_printed,
            self.recorded,
            self.omitted,
            self.omitted_tracks.len(),
            self.omitted_tracks.join(","),
        );
        if let Some(digest) = artifact_digest {
            let _ = write!(detail, " artifact={}", digest.as_str());
        }
        detail
    }
}

/// Complete parsed DST failure selection and overflow report for one sweep.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedDstFailures {
    /// Up to [`MAX_PARSED_DST_FAILURES`] witnesses selected round-robin across failing tracks.
    pub selected: Vec<DstFailureWitness>,
    /// Exact count of all distinct printed `DST-FAILURE` lines parsed from sweep output.
    pub total_printed: usize,
    /// Explicit overflow summary when `total_printed > selected.len()`.
    pub overflow: Option<DstFailureOverflow>,
}

/// Parse all distinct `DST-FAILURE` diagnostic lines from `stdout` and `stderr`,
/// counting every printed failure, selecting up to [`MAX_PARSED_DST_FAILURES`]
/// witnesses round-robin across failing tracks in first-seen track order, and
/// returning an explicit [`DstFailureOverflow`] notice whenever any printed
/// failure is omitted.
#[must_use]
pub fn parse_dst_failures(stdout: &str, stderr: &str) -> ParsedDstFailures {
    let mut seen = HashSet::new();
    let mut track_index: BTreeMap<String, usize> = BTreeMap::new();
    let mut track_names: Vec<String> = Vec::new();
    let mut buckets: Vec<Vec<DstFailureWitness>> = Vec::new();

    for line in stdout.lines().chain(stderr.lines()) {
        if let Some(failure) = parse_dst_failure_line(line)
            && seen.insert(failure.clone())
        {
            let idx = if let Some(&existing) = track_index.get(&failure.track) {
                existing
            } else {
                let next = buckets.len();
                let _ = track_index.insert(failure.track.clone(), next);
                track_names.push(failure.track.clone());
                buckets.push(Vec::new());
                next
            };
            buckets[idx].push(failure);
        }
    }

    let track_counts: Vec<usize> = buckets.iter().map(Vec::len).collect();
    let plan = plan_round_robin_selection_verified(&track_counts, MAX_PARSED_DST_FAILURES);
    let selected: Vec<DstFailureWitness> = plan
        .picks
        .into_iter()
        .map(|(track_idx, failure_idx)| buckets[track_idx][failure_idx].clone())
        .collect();

    let overflow = (plan.omitted_count > 0).then(|| {
        let mut zero_witness_tracks = Vec::new();
        let mut partial_tracks = Vec::new();
        for ((name, &count), &taken) in
            track_names.into_iter().zip(track_counts.iter()).zip(plan.taken_per_track.iter())
        {
            if taken == 0 {
                zero_witness_tracks.push(name);
            } else if taken < count {
                partial_tracks.push(name);
            }
        }
        zero_witness_tracks.extend(partial_tracks);
        DstFailureOverflow {
            total_printed: plan.total_printed,
            recorded: selected.len(),
            omitted: plan.omitted_count,
            omitted_tracks: zero_witness_tracks,
        }
    });

    ParsedDstFailures { selected, total_printed: plan.total_printed, overflow }
}

/// Parse up to [`MAX_PARSED_DST_FAILURES`] distinct `DST-FAILURE` diagnostic lines
/// from `stdout` and `stderr`, selecting round-robin across failing tracks in
/// first-seen track order.
#[must_use]
pub fn parse_dst_failure_records(stdout: &str, stderr: &str) -> Vec<DstFailureWitness> {
    parse_dst_failures(stdout, stderr).selected
}

/// Parse `DST-FAILURE` witnesses linked to an explicit `scenario_tag`.
#[must_use]
pub fn parse_dst_failure_witnesses_with_tag(
    stdout: &str,
    stderr: &str,
    scenario_tag: &str,
    artifact_digest: Option<&ArtifactDigest>,
) -> Vec<ReproWitness> {
    parse_dst_failure_records(stdout, stderr)
        .into_iter()
        .filter_map(|failure| {
            failure.to_repro_witness_with_tag(scenario_tag, artifact_digest.cloned())
        })
        .collect()
}

/// Parse all distinct `DST-FAILURE` lines emitted by `cargo xtask dst` into
/// validated [`ReproWitness::DstSeed`] witnesses linked to `@SIM-30`.
#[must_use]
pub fn parse_dst_failure_witnesses(stdout: &str, stderr: &str) -> Vec<ReproWitness> {
    parse_dst_failure_witnesses_with_tag(stdout, stderr, WATCH_DST_FAILURE_TAG, None)
}

/// Structured proof parsed from a `cargo xtask dst` finished-window receipt summary line
/// emitted when every seed-window track ran the requested window and at least one failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DstFinishedWindowReceipt {
    /// Total number of seed-window tracks that finished (`>= 1`).
    pub track_count: NonZeroU32,
    /// Inclusive starting seed proven by every track receipt.
    pub start_seed: u64,
    /// Seed count proven by every track receipt (`>= 1`).
    pub seeds: NonZeroU32,
    /// Confluence trial count proven by every track receipt (`>= 1`).
    pub trials: NonZeroU8,
}

/// Parse one `cargo xtask dst` finished-window receipt summary line
/// (`dst: all <N> seed-window tracks finished start_seed=<S> seeds=<C> trials=<T> (failed: <tracks>)`).
#[must_use]
pub fn parse_dst_finished_window_receipt_line(line: &str) -> Option<DstFinishedWindowReceipt> {
    let rest = line.trim_ascii().strip_prefix("dst: all ")?;
    let (count_raw, after_count) = rest.split_once(" seed-window tracks finished ")?;
    let track_count = count_raw.parse::<NonZeroU32>().ok()?;
    let (window_part, failed_part) = after_count.split_once(" (failed: ")?;
    let failed_tracks = failed_part.strip_suffix(')')?.trim_ascii();
    if failed_tracks.is_empty() || failed_tracks.chars().any(char::is_control) {
        return None;
    }
    let mut parts = window_part.split_ascii_whitespace();
    let start_seed = parts.next()?.strip_prefix("start_seed=")?.parse::<u64>().ok()?;
    let seeds = parts.next()?.strip_prefix("seeds=")?.parse::<NonZeroU32>().ok()?;
    let trials = parts.next()?.strip_prefix("trials=")?.parse::<NonZeroU8>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some(DstFinishedWindowReceipt { track_count, start_seed, seeds, trials })
}

/// Return `true` iff `stdout` or `stderr` contains a valid `cargo xtask dst`
/// finished-window receipt summary proving every required track ran `window`.
#[must_use]
pub fn has_dst_finished_window_receipt(stdout: &str, stderr: &str, window: SeedWindow) -> bool {
    stdout.lines().chain(stderr.lines()).any(|line| {
        parse_dst_finished_window_receipt_line(line).is_some_and(|receipt| {
            receipt.start_seed == window.start_seed()
                && receipt.seeds.get() == window.seed_count().as_u32()
        })
    })
}

/// Classify a non-zero exit from a verification pass as an oracle failure or a harness failure.
#[must_use]
pub fn classify_nonzero_pass_outcome(
    pass: WatchPassKind,
    active_window: Option<SeedWindow>,
    stdout: &str,
    stderr: &str,
) -> WatchPassOutcome {
    match pass {
        WatchPassKind::DstSweep => {
            let has_receipt =
                active_window.is_some_and(|w| has_dst_finished_window_receipt(stdout, stderr, w));
            let has_failure_witness = !parse_dst_failure_records(stdout, stderr).is_empty();
            if has_receipt && has_failure_witness {
                WatchPassOutcome::OracleFailed
            } else {
                WatchPassOutcome::HarnessFailed
            }
        }
        WatchPassKind::DstMutantsProbe => {
            if parse_surviving_mutant_witness(stdout, stderr).is_some() {
                WatchPassOutcome::OracleFailed
            } else {
                WatchPassOutcome::HarnessFailed
            }
        }
        WatchPassKind::StaticVerify | WatchPassKind::DstCovProbe => WatchPassOutcome::HarnessFailed,
    }
}

/// Resolve the content-addressed artifacts directory adjacent to `signal_log_path`.
#[must_use]
pub fn watch_artifacts_dir(signal_log_path: &Path) -> PathBuf {
    let parent = signal_log_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    parent.join(WATCH_ARTIFACTS_DIR_NAME)
}

/// Format and bound combined pass output (`stdout` and `stderr`, falling back to
/// `detail` when both streams are empty) to at most `max_bytes` valid UTF-8 bytes,
/// preserving header metadata and trailing failure diagnostics.
#[must_use]
pub fn format_bounded_pass_output(
    pass: WatchPassKind,
    commit_oid: &GitOid,
    stdout: &str,
    stderr: &str,
    detail: Option<&str>,
    max_bytes: usize,
) -> Vec<u8> {
    let mut full = format!(
        "=== sym watch pass output ===\npass: {}\ncommit: {}\n",
        pass.as_str(),
        commit_oid.as_str(),
    );
    if !stdout.is_empty() {
        let _ = write!(full, "=== stdout ===\n{stdout}\n");
    }
    if !stderr.is_empty() {
        let _ = write!(full, "=== stderr ===\n{stderr}\n");
    }
    if stdout.is_empty()
        && stderr.is_empty()
        && let Some(extra) = detail
    {
        let _ = write!(full, "=== detail ===\n{extra}\n");
    }
    if full.len() <= max_bytes {
        return full.into_bytes();
    }
    let Some((head_budget, tail_budget)) =
        bounded_output_split_budgets(max_bytes, WATCH_OUTPUT_TRUNCATION_MARKER.len())
    else {
        let tail_start = full.ceil_char_boundary(full.len() - max_bytes);
        return full.as_bytes()[tail_start..].to_vec();
    };
    let head_end = full.floor_char_boundary(head_budget);
    let tail_start = full.ceil_char_boundary(full.len() - tail_budget);
    let mut bounded = String::with_capacity(
        head_end + WATCH_OUTPUT_TRUNCATION_MARKER.len() + (full.len() - tail_start),
    );
    bounded.push_str(&full[..head_end]);
    bounded.push_str(WATCH_OUTPUT_TRUNCATION_MARKER);
    bounded.push_str(&full[tail_start..]);
    bounded.into_bytes()
}

/// Write raw artifact bytes to `writer`, mapping I/O failures into [`RunnerError::Io`].
///
/// # Errors
///
/// Returns [`RunnerError::Io`] on write failure.
pub fn write_artifact_bytes(writer: &mut dyn io::Write, bytes: &[u8]) -> Result<(), RunnerError> {
    writer.write_all(bytes).map_err(|err| RunnerError::Io {
        operation: "write watch artifact temp file",
        detail: err.to_string(),
    })
}

/// Write raw artifact bytes to a [`File`].
///
/// # Errors
///
/// Returns [`RunnerError::Io`] on write failure.
pub fn write_artifact_bytes_file(file: &mut File, bytes: &[u8]) -> Result<(), RunnerError> {
    write_artifact_bytes(file, bytes)
}

/// Read at most `max_bytes + 1` bytes from `reader` and return `true` iff the
/// read bytes match `expected` exactly.
#[must_use]
pub fn reader_matches_bounded_bytes(
    reader: &mut dyn io::Read,
    expected: &[u8],
    max_bytes: usize,
) -> bool {
    use std::io::Read as _;

    let cap = u64::try_from(max_bytes).unwrap_or(u64::MAX).saturating_add(1);
    let mut existing = Vec::new();
    match reader.take(cap).read_to_end(&mut existing) {
        Ok(_) => existing == expected,
        Err(_) => false,
    }
}

fn existing_regular_artifact_matches(path: &Path, expected: &[u8], max_bytes: usize) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    if !meta.file_type().is_file() {
        return false;
    }
    let Ok(mut file) = File::open(path) else {
        return false;
    };
    reader_matches_bounded_bytes(&mut file, expected, max_bytes)
}

/// Persist bounded pass output bytes into `<signal_log_dir>/artifacts/` with injectable I/O hooks.
///
/// Reuses an existing regular file at the content-addressed destination only
/// after verifying its exact bytes within a `max_bytes + 1` read bound; any
/// missing, damaged, overlong, unreadable, or non-regular entry is atomically
/// replaced via temporary file write, sync, and rename.
///
/// # Errors
///
/// Returns [`RunnerError`] if size limits, digest calculation, file creation, sync, or rename fails.
pub fn persist_pass_output_artifact_with_io(
    signal_log_path: &Path,
    temp_id: &dyn TempIdPort,
    bytes: &[u8],
    max_bytes: usize,
    digester: fn(&[u8]) -> Result<ArtifactDigest, ArtifactDigestError>,
    write_fn: fn(&mut File, &[u8]) -> Result<(), RunnerError>,
    sync_fn: fn(&File) -> io::Result<()>,
) -> Result<ArtifactDigest, RunnerError> {
    if bytes.len() > max_bytes {
        return Err(RunnerError::Io {
            operation: "persist watch pass output artifact",
            detail: format!("pass output size {} exceeds maximum {max_bytes} bytes", bytes.len()),
        });
    }
    let digest = digester(bytes).map_err(|err| RunnerError::InvalidConfig {
        field: "watch_artifact_digest",
        detail: err.to_string(),
    })?;
    let artifacts_dir = watch_artifacts_dir(signal_log_path);
    create_dir_checked(&artifacts_dir, "create watch artifacts directory")?;
    let file_name = digest.storage_file_name();
    let final_path = artifacts_dir.join(&file_name);
    if existing_regular_artifact_matches(&final_path, bytes, max_bytes) {
        return Ok(digest);
    }
    let tmp_name = format!(".{file_name}-{}-{}.tmp", temp_id.owner_id().get(), temp_id.next_seq());
    let tmp_path = artifacts_dir.join(tmp_name);
    let mut file =
        OpenOptions::new().create_new(true).write(true).open(&tmp_path).map_err(|err| {
            RunnerError::Io {
                operation: "create watch artifact temp file",
                detail: err.to_string(),
            }
        })?;
    let write_res = (|| -> Result<(), RunnerError> {
        write_fn(&mut file, bytes)?;
        sync_fn(&file).map_err(|err| RunnerError::Io {
            operation: "sync watch artifact temp file",
            detail: err.to_string(),
        })
    })();
    drop(file);
    if let Err(err) = write_res {
        drop(fs::remove_file(&tmp_path));
        return Err(err);
    }
    if let Err(err) = fs::rename(&tmp_path, &final_path) {
        drop(fs::remove_file(&tmp_path));
        return Err(RunnerError::Io {
            operation: "publish watch artifact file",
            detail: err.to_string(),
        });
    }
    Ok(digest)
}

/// Persist bounded pass output bytes into `<signal_log_dir>/artifacts/` using SHA-256 and `sync_all`.
///
/// # Errors
///
/// Returns [`RunnerError`] if size limits, digest calculation, or filesystem persistence fails.
pub fn persist_pass_output_artifact(
    signal_log_path: &Path,
    temp_id: &dyn TempIdPort,
    bytes: &[u8],
) -> Result<ArtifactDigest, RunnerError> {
    persist_pass_output_artifact_with_io(
        signal_log_path,
        temp_id,
        bytes,
        MAX_WATCH_PASS_OUTPUT_BYTES,
        ArtifactDigest::sha256_from_bytes,
        write_artifact_bytes_file,
        sync_all,
    )
}

/// Rehydrate per-commit exploration cursors and probe history from replayed signal records.
#[must_use]
pub fn rehydrate_commit_states(
    records: &[SignalLogRecord],
) -> BTreeMap<GitOid, CommitExplorationState> {
    let mut states: BTreeMap<GitOid, CommitExplorationState> = BTreeMap::new();
    for rec in records {
        let state = states.entry(rec.event.commit_oid().clone()).or_default();
        if *rec.event_id.producer() == WATCH_PRODUCER_ID {
            state.last_event_id = Some(rec.event_id);
            if rec.event.source() == SignalSource::StaticVerify {
                state.static_verified = true;
            }
        }
        if let Some(window) = rec.seed_window {
            if window.next_seed() > state.next_seed {
                state.next_seed = window.next_seed();
            }
            state.completed_windows = state.completed_windows.saturating_add(1);
        }
        if let Some(reading) = rec.coverage_reading {
            state.last_cov_reading = Some(reading);
        }
    }
    states
}

/// Write one newline-terminated JSONL line to `writer`.
///
/// # Errors
///
/// Returns [`RunnerError::Io`] on write failure.
pub fn write_signal_line(writer: &mut dyn io::Write, line: &str) -> Result<(), RunnerError> {
    writeln!(writer, "{line}").map_err(|err| RunnerError::Io {
        operation: "append watch signal log",
        detail: err.to_string(),
    })
}

fn create_dir_checked(path: &Path, operation: &'static str) -> Result<(), RunnerError> {
    fs::create_dir_all(path).map_err(|err| RunnerError::Io { operation, detail: err.to_string() })
}

/// Parse a shared `babl-f` / `sym watch` / `sym review` JSONL signal log from
/// UTF-8 text and admit every decoded event into a full-capacity causal
/// [`SignalLog`], returning only the watch [`SignalLogRecord`] lines alongside
/// the full causal log.
///
/// Recognizes canonical `BablSignalLogRecord` lines (verifying recorded
/// `depth`), `sym watch` [`SignalLogRecord`] lines (`FormatVersion` 1 and 2),
/// and bare `sym review --output-log` [`SignalEvent`] lines while failing
/// closed on over-length lines, unsupported `format_version` discriminators,
/// unknown fields, tampered causal depths, domain violations, or causal
/// admission refusals.
///
/// # Errors
///
/// Returns [`RunnerError`] when any non-empty JSONL line fails fail-closed
/// decoding, fails recorded-depth verification, or [`SignalLog::admit`] refuses
/// causal admission.
pub fn parse_and_replay_signal_log(
    jsonl: &str,
) -> Result<(Vec<SignalLogRecord>, SignalLog), RunnerError> {
    let replayed = crate::babl_f::replay_shared_signal_log_str(jsonl)?;
    Ok((replayed.watch_records, replayed.log))
}

/// Load and replay an existing `babl-f` JSONL signal log file read-only from disk.
///
/// Returns an empty list and empty full-capacity [`SignalLog`] when `path` does
/// not yet exist. Ignores any uncommitted trailing line without a terminating
/// `\n` without mutating the file, while failing closed on any damaged
/// `\n`-terminated line.
///
/// # Errors
///
/// Returns [`RunnerError::Io`] on filesystem read failure or
/// [`RunnerError::InvalidConfig`] when any committed `\n`-terminated line fails
/// UTF-8, fail-closed decoding, or causal admission.
pub fn load_signal_log(path: &Path) -> Result<(Vec<SignalLogRecord>, SignalLog), RunnerError> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Ok((Vec::new(), SignalLog::new(EventCapacity::MAX, EventCapacity::MAX)));
        }
        Err(err) => {
            return Err(RunnerError::Io {
                operation: "read watch signal log",
                detail: err.to_string(),
            });
        }
    };
    let (committed, _) = committed_jsonl_prefix_utf8(&bytes, "signal_log")?;
    parse_and_replay_signal_log(committed)
}

/// Acquire the exclusive single-writer lock on an existing `babl-f` watch signal
/// log, replay every committed `\n`-terminated line fail-closed into [`SignalLog`],
/// and durably truncate and sync any uncommitted trailing line after the final `\n`.
///
/// Returns an empty list and empty full-capacity [`SignalLog`] when `path` does
/// not yet exist. A trailing line without `\n` was never acknowledged and is
/// dropped even if syntactically complete JSON, while any damaged line that ends
/// with `\n` fails closed and refuses the log without mutating the file on disk.
///
/// # Errors
///
/// Returns [`RunnerError::Io`] if opening, locking, reading, or truncating/syncing
/// a torn tail fails, or [`RunnerError::InvalidConfig`] when any committed
/// `\n`-terminated line fails UTF-8, fail-closed decoding, or causal admission.
pub fn repair_and_load_signal_log(
    path: &Path,
) -> Result<(Vec<SignalLogRecord>, SignalLog), RunnerError> {
    let file = match OpenOptions::new().read(true).append(true).open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Ok((Vec::new(), SignalLog::new(EventCapacity::MAX, EventCapacity::MAX)));
        }
        Err(err) => {
            return Err(RunnerError::Io {
                operation: "open watch signal log",
                detail: err.to_string(),
            });
        }
    };
    let mut lock = lock_signal_log_file(file, path, "lock watch signal log")?;
    let (replayed, _) = load_and_repair_locked_jsonl(
        lock.file_mut(),
        "signal_log",
        LockedTailRepairOps {
            read: "read watch signal log",
            truncate: "truncate torn watch signal log tail",
        },
        &mut parse_and_replay_signal_log,
    )?;
    Ok(replayed)
}

/// Write one newline-terminated JSONL line to `file`.
///
/// # Errors
///
/// Returns [`RunnerError::Io`] on write failure.
pub fn write_signal_line_file(file: &mut File, line: &str) -> Result<(), RunnerError> {
    write_signal_line(file, line)
}

fn append_signal_line_result_with_io(
    path: &Path,
    line: &str,
    write_fn: fn(&mut File, &str) -> Result<(), RunnerError>,
    sync_fn: fn(&File) -> io::Result<()>,
) -> Result<LockedAppendResult, RunnerError> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        create_dir_checked(parent, "create signal log parent directory")?;
    }
    let file =
        OpenOptions::new().create(true).read(true).append(true).open(path).map_err(|err| {
            RunnerError::Io { operation: "open watch signal log", detail: err.to_string() }
        })?;
    let mut lock = lock_signal_log_file(file, path, "lock watch signal log")?;
    drop(read_and_repair_locked_jsonl_with_io(
        lock.file_mut(),
        LockedTailRepairOps {
            read: "read watch signal log",
            truncate: "truncate torn watch signal log tail",
        },
        &mut |f, buf| {
            io::Seek::seek(f, io::SeekFrom::Start(0)).and_then(|_| io::Read::read_to_end(f, buf))
        },
        &mut |f, len| {
            f.set_len(len)
                .and_then(|()| sync_fn(f))
                .and_then(|()| io::Seek::seek(f, io::SeekFrom::End(0)))
                .map(|_| ())
        },
    )?);
    append_locked_file(
        lock.file_mut(),
        LockedAppendOps {
            inspect: "inspect watch signal log length",
            sync: "sync watch signal log",
            rollback: "rollback watch signal log",
        },
        &mut |f| write_fn(f, line),
        &mut |f| sync_fn(f),
    )
}

/// Append one single-writer-locked JSONL line to `path` with injectable write and sync hooks.
///
/// Captures the pre-append byte length under the exclusive lock and rolls back via
/// truncation plus sync if `write_fn` or `sync_fn` fails, failing closed explicitly
/// when rollback itself fails.
///
/// # Errors
///
/// Returns [`RunnerError::Io`] if directory setup, file open, exclusive locking,
/// pre-append length inspection, writing, syncing, or rollback fails.
pub fn append_signal_line_with_io(
    path: &Path,
    line: &str,
    write_fn: fn(&mut File, &str) -> Result<(), RunnerError>,
    sync_fn: fn(&File) -> io::Result<()>,
) -> Result<(), RunnerError> {
    append_signal_line_result_with_io(path, line, write_fn, sync_fn)
        .and_then(LockedAppendResult::into_result)
}

/// Parse a validated [`WatchScratchDir`].
///
/// # Errors
///
/// Returns [`RunnerError::InvalidConfig`] when `raw` violates [`WatchScratchDir`] bounds.
pub fn parse_watch_scratch_dir(raw: String) -> Result<WatchScratchDir, RunnerError> {
    WatchScratchDir::try_new(raw)
        .map_err(|err| RunnerError::InvalidConfig { field: "scratch_dir", detail: err.to_string() })
}

/// Parse a validated [`SignalLogPath`].
///
/// # Errors
///
/// Returns [`RunnerError::InvalidConfig`] when `raw` violates [`SignalLogPath`] bounds.
pub fn parse_signal_log_path(raw: String) -> Result<SignalLogPath, RunnerError> {
    SignalLogPath::try_new(raw)
        .map_err(|err| RunnerError::InvalidConfig { field: "signal_log", detail: err.to_string() })
}

/// Parse a validated [`CommonGitDir`].
///
/// # Errors
///
/// Returns [`RunnerError::InvalidConfig`] when `raw` violates [`CommonGitDir`] bounds.
pub fn parse_common_git_dir(raw: String) -> Result<CommonGitDir, RunnerError> {
    CommonGitDir::try_new(raw)
        .map_err(|err| RunnerError::InvalidConfig { field: "signal_log", detail: err.to_string() })
}

/// Resolve `raw` into an absolute, UTF-8, validated [`WatchScratchDir`] using
/// an injectable path absolutizer.
///
/// Relative paths resolve once against the current working directory at the
/// entry boundary so `git -C <repo> worktree add`, `CARGO_TARGET_DIR`, child
/// `working_dir`, stale-worktree cleanup, and `fs::remove_dir_all` all target
/// the exact same directory.
///
/// # Errors
///
/// Returns [`RunnerError::Io`] if path absolutization fails, or
/// [`RunnerError::InvalidConfig`] if the resulting path is not absolute, is not
/// valid UTF-8, or violates [`WatchScratchDir`] bounds.
pub fn resolve_absolute_scratch_dir_with(
    raw: &Path,
    absolutize: fn(&Path) -> io::Result<PathBuf>,
) -> Result<WatchScratchDir, RunnerError> {
    let abs = absolutize(raw).map_err(|err| RunnerError::Io {
        operation: "absolutize scratch directory",
        detail: err.to_string(),
    })?;
    if !abs.is_absolute() {
        return Err(RunnerError::InvalidConfig {
            field: "scratch_dir",
            detail: "resolved scratch directory path must be absolute".to_owned(),
        });
    }
    let abs_str = abs.to_str().ok_or_else(|| RunnerError::InvalidConfig {
        field: "scratch_dir",
        detail: "resolved scratch directory path is not valid UTF-8".to_owned(),
    })?;
    parse_watch_scratch_dir(abs_str.to_owned())
}

/// Resolve `raw` into an absolute, UTF-8, validated [`WatchScratchDir`] via
/// [`std::path::absolute`].
///
/// # Errors
///
/// Returns [`RunnerError::Io`] if [`std::path::absolute`] fails, or
/// [`RunnerError::InvalidConfig`] if the resulting path is not valid UTF-8 or
/// violates [`WatchScratchDir`] bounds.
pub fn resolve_absolute_scratch_dir(raw: &Path) -> Result<WatchScratchDir, RunnerError> {
    resolve_absolute_scratch_dir_with(raw, |path| std::path::absolute(path))
}
pub(crate) fn resolve_common_git_dir_with_interrupt(
    runner: &mut dyn ProcessRunner,
    repo_path: &WatchRepoPath,
    timeout: CliTimeoutSecs,
    interrupt: Option<&AtomicBool>,
) -> Result<CommonGitDir, RunnerError> {
    let stdout = run_git_command_with_program_with_interrupt(
        runner,
        "git",
        repo_path,
        vec!["rev-parse".to_owned(), "--git-common-dir".to_owned()],
        timeout,
        interrupt,
    )?;
    let raw_common = parse_common_git_dir(stdout)?;
    let resolved = Path::new(repo_path.as_str()).join(raw_common.as_str());
    parse_common_git_dir(resolved.to_string_lossy().into_owned())
}

/// Resolve the durable common Git directory (`git rev-parse --git-common-dir`)
/// for `repo_path` through an injectable [`ProcessRunner`].
///
/// Relative paths returned by Git (such as `.git` or `../../.git`) are
/// resolved against `repo_path`, while absolute paths (such as those returned
/// inside linked Git worktrees) are preserved verbatim. Fails closed when Git
/// fails or returns an empty or invalid path.
///
/// # Errors
///
/// Returns [`RunnerError::Io`] if Git fails to execute or exits non-zero, or
/// [`RunnerError::InvalidConfig`] if the returned path is empty or violates
/// [`CommonGitDir`] bounds.
pub fn resolve_common_git_dir(
    runner: &mut dyn ProcessRunner,
    repo_path: &WatchRepoPath,
    timeout: CliTimeoutSecs,
) -> Result<CommonGitDir, RunnerError> {
    resolve_common_git_dir_with_interrupt(runner, repo_path, timeout, None)
}

/// Resolve the durable default `babl-f` signal log path under the common Git
/// directory of `repo_path` through an injectable [`ProcessRunner`].
///
/// # Errors
///
/// Propagates [`RunnerError`] if common Git directory discovery fails or the
/// resulting path violates [`SignalLogPath`] bounds.
pub fn resolve_default_signal_log_path(
    runner: &mut dyn ProcessRunner,
    repo_path: &WatchRepoPath,
    timeout: CliTimeoutSecs,
) -> Result<SignalLogPath, RunnerError> {
    default_signal_log_path(&resolve_common_git_dir(runner, repo_path, timeout)?)
}

pub(crate) fn resolve_signal_log_path_with_interrupt(
    explicit: Option<&SignalLogPath>,
    runner: &mut dyn ProcessRunner,
    repo_path: &WatchRepoPath,
    timeout: CliTimeoutSecs,
    interrupt: Option<&AtomicBool>,
) -> Result<SignalLogPath, RunnerError> {
    if let Some(path) = explicit {
        return Ok(path.clone());
    }
    default_signal_log_path(&resolve_common_git_dir_with_interrupt(
        runner, repo_path, timeout, interrupt,
    )?)
}

/// Resolve an explicit `--signal-log` path or fall back to the durable
/// common-Git-directory default for `repo_path`.
///
/// # Errors
///
/// Propagates [`RunnerError`] when `explicit` is `None` and durable default
/// resolution fails.
pub fn resolve_signal_log_path(
    explicit: Option<&SignalLogPath>,
    runner: &mut dyn ProcessRunner,
    repo_path: &WatchRepoPath,
    timeout: CliTimeoutSecs,
) -> Result<SignalLogPath, RunnerError> {
    if let Some(path) = explicit {
        return Ok(path.clone());
    }
    resolve_default_signal_log_path(runner, repo_path, timeout)
}

pub(crate) fn run_git_output_with_program(
    runner: &mut dyn ProcessRunner,
    program: &str,
    repo_path: &WatchRepoPath,
    args: Vec<String>,
    timeout: CliTimeoutSecs,
    interrupt: Option<&AtomicBool>,
) -> Result<ProcessOutput, RunnerError> {
    let mut full_args = Vec::with_capacity(args.len() + 2);
    full_args.push("-C".to_owned());
    full_args.push(repo_path.as_str().to_owned());
    full_args.extend(args);
    let spec = build_watch_command_spec(program, full_args, None)?;
    if let Some(flag) = interrupt {
        runner
            .run_cancellable_with_timeout(&spec, timeout, flag)
            .map_err(|err| RunnerError::Io {
                operation: "run git command",
                detail: err.to_string(),
            })?
            .filter(|_| !flag.load(Ordering::Acquire))
            .ok_or(RunnerError::Interrupted)
    } else {
        runner.run_with_timeout(&spec, timeout).map_err(|err| RunnerError::Io {
            operation: "run git command",
            detail: err.to_string(),
        })
    }
}

pub(crate) fn run_git_command_with_program_with_interrupt(
    runner: &mut dyn ProcessRunner,
    program: &str,
    repo_path: &WatchRepoPath,
    args: Vec<String>,
    timeout: CliTimeoutSecs,
    interrupt: Option<&AtomicBool>,
) -> Result<String, RunnerError> {
    let output = run_git_output_with_program(runner, program, repo_path, args, timeout, interrupt)?;
    if !output.exit.is_success() {
        let stderr = output.stderr.trim_ascii();
        return Err(RunnerError::Io {
            operation: "run git command",
            detail: format!("git exited with {}: {stderr}", output.exit),
        });
    }
    Ok(output.stdout)
}

/// Execute a Git command against `repo_path` with an explicit executable name via `runner`.
///
/// # Errors
///
/// Returns [`RunnerError`] if `program` is invalid, execution fails, or Git exits non-zero.
pub fn run_git_command_with_program(
    runner: &mut dyn ProcessRunner,
    program: &str,
    repo_path: &WatchRepoPath,
    args: Vec<String>,
    timeout: CliTimeoutSecs,
) -> Result<String, RunnerError> {
    run_git_command_with_program_with_interrupt(runner, program, repo_path, args, timeout, None)
}

fn run_git_command(
    runner: &mut dyn ProcessRunner,
    repo_path: &WatchRepoPath,
    args: Vec<String>,
    timeout: CliTimeoutSecs,
) -> Result<String, RunnerError> {
    run_git_command_with_program(runner, "git", repo_path, args, timeout)
}

fn resolve_ref_commit_oid(
    runner: &mut dyn ProcessRunner,
    repo_path: &WatchRepoPath,
    git_ref: &GitRefName,
    timeout: CliTimeoutSecs,
) -> Result<GitOid, RunnerError> {
    let rev = format!("{}^{{commit}}", git_ref.as_str());
    let stdout = run_git_command(
        runner,
        repo_path,
        vec!["rev-parse".to_owned(), "--verify".to_owned(), rev],
        timeout,
    )?;
    GitOid::try_new(&stdout).map_err(|err| RunnerError::InvalidConfig {
        field: "git_ref",
        detail: format!("invalid commit OID from git rev-parse: {err}"),
    })
}

fn cleanup_worktree_path(
    runner: &mut dyn ProcessRunner,
    repo_path: &WatchRepoPath,
    worktree_path: &Path,
    target_dir: &Path,
    timeout: CliTimeoutSecs,
) {
    let wt_str = worktree_path.to_string_lossy().into_owned();
    drop(run_git_command(
        runner,
        repo_path,
        vec!["worktree".to_owned(), "remove".to_owned(), "--force".to_owned(), wt_str],
        timeout,
    ));
    drop(fs::remove_dir_all(worktree_path));
    drop(fs::remove_dir_all(target_dir));
    drop(run_git_command(
        runner,
        repo_path,
        vec!["worktree".to_owned(), "prune".to_owned()],
        timeout,
    ));
}

fn cleanup_stale_scratch_worktrees(
    runner: &mut dyn ProcessRunner,
    repo_path: &WatchRepoPath,
    scratch_dir: &Path,
    timeout: CliTimeoutSecs,
) -> u32 {
    let Ok(entries) = fs::read_dir(scratch_dir) else {
        return 0;
    };
    let mut stale_worktrees = Vec::new();
    let mut stale_targets = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with(WATCH_WORKTREE_PREFIX) {
            stale_worktrees.push(entry.path());
        } else if name.starts_with(WATCH_TARGET_PREFIX) {
            stale_targets.push(entry.path());
        }
    }
    stale_worktrees.sort();
    stale_targets.sort();

    let mut cleaned = 0u32;
    for wt in &stale_worktrees {
        let wt_str = wt.to_string_lossy().into_owned();
        drop(run_git_command(
            runner,
            repo_path,
            vec!["worktree".to_owned(), "remove".to_owned(), "--force".to_owned(), wt_str],
            timeout,
        ));
        drop(fs::remove_dir_all(wt));
        cleaned = cleaned.saturating_add(1);
    }
    for target in &stale_targets {
        drop(fs::remove_dir_all(target));
    }
    if cleaned > 0 {
        drop(run_git_command(
            runner,
            repo_path,
            vec!["worktree".to_owned(), "prune".to_owned()],
            timeout,
        ));
    }
    cleaned
}

/// Pin an isolated detached Git worktree and paired Cargo target directory for `commit_oid`.
///
/// # Errors
///
/// Returns [`RunnerError`] if path validation, target directory creation, or `git worktree add` fails.
pub fn pin_detached_worktree(
    runner: &mut dyn ProcessRunner,
    repo_path: &WatchRepoPath,
    scratch_dir: &Path,
    commit_oid: &GitOid,
    temp_id: &dyn TempIdPort,
    timeout: CliTimeoutSecs,
) -> Result<PinnedCommitWorktree, RunnerError> {
    let short_oid = &commit_oid.as_str()[..12];
    let suffix = format!("{short_oid}-{}-{}", temp_id.owner_id().get(), temp_id.next_seq());
    let worktree_path = scratch_dir.join(format!("{WATCH_WORKTREE_PREFIX}{suffix}"));
    let target_path = scratch_dir.join(format!("{WATCH_TARGET_PREFIX}{suffix}"));
    let worktree_dir = parse_watch_working_dir(worktree_path.to_string_lossy().into_owned())?;
    let target_dir = parse_watch_working_dir(target_path.to_string_lossy().into_owned())?;
    create_dir_checked(&target_path, "create isolated watch target directory")?;
    let add_result = run_git_command(
        runner,
        repo_path,
        vec![
            "worktree".to_owned(),
            "add".to_owned(),
            "--detach".to_owned(),
            worktree_dir.as_str().to_owned(),
            commit_oid.as_str().to_owned(),
        ],
        timeout,
    );
    if let Err(err) = add_result {
        cleanup_worktree_path(runner, repo_path, &worktree_path, &target_path, timeout);
        return Err(err);
    }
    Ok(PinnedCommitWorktree {
        commit_oid: commit_oid.clone(),
        worktree_path,
        worktree_dir,
        target_path,
        target_dir,
    })
}

fn pass_command_args(
    pass: WatchPassKind,
    commit_oid: &GitOid,
    start_seed: u64,
    dst_seeds: SeedCount,
    dst_scope: WatchDstSweepScope,
) -> CommandArgs {
    match pass {
        WatchPassKind::StaticVerify => CommandArgs::from_validated_array([
            static_command_arg!("xtask"),
            static_command_arg!("verify"),
        ]),
        WatchPassKind::DstSweep => {
            if dst_scope.uses_seed_tracks_only_flag() {
                CommandArgs::from_validated_array([
                    static_command_arg!("xtask"),
                    static_command_arg!("dst"),
                    static_command_arg!("--profile"),
                    static_command_arg!("bounded"),
                    static_command_arg!("--start-seed"),
                    CommandArg::from(start_seed),
                    static_command_arg!("--seeds"),
                    CommandArg::from(dst_seeds.as_u32()),
                    static_command_arg!("--seed-tracks-only"),
                ])
            } else {
                CommandArgs::from_validated_array([
                    static_command_arg!("xtask"),
                    static_command_arg!("dst"),
                    static_command_arg!("--profile"),
                    static_command_arg!("bounded"),
                    static_command_arg!("--start-seed"),
                    CommandArg::from(start_seed),
                    static_command_arg!("--seeds"),
                    CommandArg::from(dst_seeds.as_u32()),
                ])
            }
        }
        WatchPassKind::DstCovProbe => CommandArgs::from_validated_array([
            static_command_arg!("xtask"),
            static_command_arg!("dst-cov"),
        ]),
        WatchPassKind::DstMutantsProbe => CommandArgs::from_validated_array([
            static_command_arg!("xtask"),
            static_command_arg!("dst-mutants"),
            static_command_arg!("--base"),
            CommandArg::concat_short([
                crate::types::git_oid_short_arg(commit_oid),
                short_command_arg!("~1"),
            ]),
        ]),
    }
}

/// Format a bounded single-line printable-ASCII `sym watch` pass summary.
///
/// Escapes control characters to spaces and non-ASCII Unicode scalars to
/// `\u{...}` before bounding to `512` bytes without splitting escape sequences,
/// so formatting any pass output always produces a valid [`SignalSummary`].
#[must_use]
pub fn format_pass_summary(
    pass: WatchPassKind,
    outcome: WatchPassOutcome,
    commit_oid: &GitOid,
    detail: Option<&str>,
) -> SignalSummary {
    let short_oid = &commit_oid.as_str()[..12];
    let prefix =
        format!("sym watch {} {} on commit {}", pass.as_str(), outcome.as_str(), short_oid);
    if let Some(trimmed_extra) = detail
        .map(|extra| extra.trim_matches(|ch: char| ch == ' ' || ch.is_control()))
        .filter(|s| !s.is_empty())
    {
        let combined = format!("{prefix}: {trimmed_extra}");
        SignalSummary::from_lossy_with_fallback(&combined, &prefix)
    } else {
        SignalSummary::from_lossy_with_fallback(&prefix, "sym watch")
    }
}

struct PassRunOutput {
    outcome: WatchPassOutcome,
    elapsed_ms: u64,
    stdout: String,
    stderr: String,
    detail: Option<String>,
}

#[expect(
    clippy::too_many_arguments,
    reason = "single internal helper driving one verification pass with explicit seed cursor, DST sweep scope, and clamped cycle budget"
)]
fn run_verification_pass(
    runner: &mut dyn ProcessRunner,
    clock: &dyn ClockPort,
    cargo_program: &ProgramName,
    active: &PinnedCommitWorktree,
    pass: WatchPassKind,
    commit_oid: &GitOid,
    start_seed: u64,
    dst_scope: WatchDstSweepScope,
    active_window: Option<SeedWindow>,
    options: &WatchOptions,
    effective_budget_ms: u64,
    interrupt: &AtomicBool,
) -> PassRunOutput {
    let spec = CommandSpec {
        program: cargo_program.clone(),
        args: pass_command_args(pass, commit_oid, start_seed, options.dst_seeds, dst_scope),
        stdin: CommandStdin::empty(),
        working_dir: Some(active.worktree_dir.clone()),
    };
    let env_policy = ChildEnvPolicy::minimal()
        .with_build_cache(SharedBuildCacheMode::SharedTargetDir(active.target_dir.clone()));

    let started = clock.now();
    let run_result = runner.run_with_env_policy(
        &spec,
        &env_policy,
        Some(options.pass_budget_secs),
        Some(effective_budget_ms),
        Some(interrupt),
    );
    let elapsed_ms = clock.now().saturating_duration_since(started);

    let (outcome, stdout, stderr, detail) = match run_result {
        Ok(None) => (WatchPassOutcome::Preempted, String::new(), String::new(), None),
        Ok(Some(output)) if output.exit.is_success() => {
            (WatchPassOutcome::Passed, output.stdout, output.stderr, None)
        }
        Ok(Some(output)) => {
            let outcome =
                classify_nonzero_pass_outcome(pass, active_window, &output.stdout, &output.stderr);
            let excerpt = if output.stderr.trim_ascii().is_empty() {
                format!("exited with {}", output.exit)
            } else {
                output.stderr.clone()
            };
            (outcome, output.stdout, output.stderr, Some(excerpt))
        }
        Err(failure) => match failure {
            ProcessFailure::Terminal(ProcessError::TimedOut { timeout })
            | ProcessFailure::Unconfirmed { error: ProcessError::TimedOut { timeout }, .. } => (
                WatchPassOutcome::TimedOut,
                String::new(),
                String::new(),
                Some(format!("exceeded pass budget of {}s", timeout.as_u16())),
            ),
            ProcessFailure::Terminal(err) | ProcessFailure::Unconfirmed { error: err, .. } => (
                WatchPassOutcome::HarnessFailed,
                String::new(),
                String::new(),
                Some(err.to_string()),
            ),
        },
    };
    PassRunOutput { outcome, elapsed_ms, stdout, stderr, detail }
}

#[expect(
    clippy::too_many_arguments,
    reason = "single internal helper assembling and appending one WatchLogFormatVersion::CURRENT SignalLogRecord"
)]
fn emit_signal_record_with_summary(
    signal_log_path: &Path,
    last_seq: &mut u64,
    commit_oid: &GitOid,
    pass: WatchPassKind,
    status: ClaimStatus,
    summary: &SignalSummary,
    parent_ids: Vec<EventId>,
    linked_tag_ids: Vec<RequirementTag>,
    witness: Option<&ReproWitness>,
    seed_window: Option<SeedWindow>,
    coverage_reading: Option<DstCovReading>,
) -> Result<EventId, RunnerError> {
    let _ = next_watch_event_id(*last_seq)?;
    let causal_parents = build_causal_parents(parent_ids)?;
    let linked_tags = build_linked_tags(linked_tag_ids)?;
    let target_layer = pass.prevention_layer();
    let event = parse_signal_event_params(SignalEventParams {
        format_version: FormatVersion::V1,
        source: pass.signal_source(),
        stratum: pass.work_stratum(),
        status,
        commit_oid: commit_oid.clone(),
        affected_crates: AffectedCrates::empty(),
        linked_tags,
        causal_parents,
        body: SignalBody::Observation(ObservationPayload {
            summary: summary.clone(),
            target_layer: Some(target_layer),
            witness: witness.cloned(),
        }),
    })?;
    let mut locked = LockedBablSignalLog::open(signal_log_path, true, LockedSignalLogOps::WATCH)?;
    let disk_last_seq = locked.heads().get(&WATCH_PRODUCER_ID).map_or(0, |(seq, _)| *seq);
    let event_id = next_watch_event_id((*last_seq).max(disk_last_seq))?;
    let line = encode_observation_record_json(
        event_id,
        &event,
        summary,
        target_layer,
        witness,
        seed_window,
        coverage_reading,
    );
    let outcome = locked.append_line_result(&line)?;
    let _settlement = outcome.settle_cursor(last_seq, *event_id.seq())?;
    Ok(event_id)
}

/// Assemble, validate, and durably append one `sym watch` [`SignalLogRecord`]
/// under the exclusive signal-log writer lock.
///
/// Acquires the exclusive lock before reading the latest committed
/// [`WATCH_PRODUCER_ID`] sequence head from disk, allocating the next monotonic
/// `EventId`, repairing any uncommitted torn trailing line, and appending +
/// syncing under that same held lock.
///
/// # Errors
///
/// Returns [`RunnerError::SignalLogLocked`] if another active writer holds the
/// exclusive lock, or [`RunnerError`] if signal validation, log decoding, or
/// locked JSONL append fails.
#[expect(
    clippy::too_many_arguments,
    reason = "single internal helper assembling and appending one WatchLogFormatVersion::CURRENT SignalLogRecord"
)]
pub fn emit_signal_record_from_parts(
    signal_log_path: &Path,
    last_seq: &mut u64,
    commit_oid: &GitOid,
    pass: WatchPassKind,
    status: ClaimStatus,
    summary_raw: String,
    parent_ids: Vec<EventId>,
    linked_tag_ids: Vec<RequirementTag>,
    witness: Option<&ReproWitness>,
    seed_window: Option<SeedWindow>,
    coverage_reading: Option<DstCovReading>,
) -> Result<EventId, RunnerError> {
    let summary = parse_signal_summary(summary_raw)?;
    emit_signal_record_with_summary(
        signal_log_path,
        last_seq,
        commit_oid,
        pass,
        status,
        &summary,
        parent_ids,
        linked_tag_ids,
        witness,
        seed_window,
        coverage_reading,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "single internal helper emitting one watch pass signal with optional witness, linked tags, seed window, and coverage reading"
)]
fn emit_pass_signal(
    signal_log_path: &Path,
    last_seq: &mut u64,
    commit_oid: &GitOid,
    pass: WatchPassKind,
    outcome: WatchPassOutcome,
    detail: Option<&str>,
    causal_parent: Option<EventId>,
    linked_tags: Vec<RequirementTag>,
    witness: Option<&ReproWitness>,
    seed_window: Option<SeedWindow>,
    coverage_reading: Option<DstCovReading>,
) -> Result<EventId, RunnerError> {
    let summary = format_pass_summary(pass, outcome, commit_oid, detail);
    emit_signal_record_with_summary(
        signal_log_path,
        last_seq,
        commit_oid,
        pass,
        ClaimStatus::Observed,
        &summary,
        causal_parent.into_iter().collect(),
        linked_tags,
        witness,
        seed_window,
        coverage_reading,
    )
}

/// Plan the ordered sequence of verification and exploration passes for one watch cycle.
///
/// Periodic coverage and mutation probes (`cov_probe_every` and `mutants_probe_every`)
/// are scheduled only in cycles that also schedule a [`WatchPassKind::DstSweep`] pass.
#[must_use]
pub fn plan_cycle_passes(
    options: &WatchOptions,
    state: &CommitExplorationState,
) -> Vec<WatchPassKind> {
    plan_cycle_passes_verified(&CyclePassPlanInput {
        exploration_mode: options.exploration_mode,
        max_passes: options.max_passes,
        dst_seeds: options.dst_seeds,
        cov_probe_every: options.cov_probe_every,
        mutants_probe_every: options.mutants_probe_every,
        static_verified: state.static_verified,
        next_seed: state.next_seed,
        completed_windows: state.completed_windows,
        consecutive_harness_failures: state.consecutive_harness_failures,
    })
}

/// One planned `sym watch` signal payload assembled from pass output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedPassSignal {
    /// Optional single-line diagnostic detail suffix.
    pub detail: Option<String>,
    /// Optional structured [`ReproWitness`] attached to the observation.
    pub witness: Option<ReproWitness>,
    /// Linked Gherkin requirement tags for the signal.
    pub linked_tags: Vec<RequirementTag>,
}

/// Pure pass-artifact summary assembled from one completed watch verification pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PassArtifacts {
    /// Signals planned for emission into the watch signal log.
    pub signals: Vec<PlannedPassSignal>,
    /// Seed window persisted when a DST sweep advances the seed cursor.
    pub persisted_window: Option<SeedWindow>,
    /// Coverage reading persisted from a `dst-cov` probe.
    pub persisted_cov_reading: Option<DstCovReading>,
    /// Whether consecutive `dst-cov` probes detected a coverage plateau.
    pub plateau_detected: bool,
    /// Whether a `dst-mutants` probe detected a surviving mutant.
    pub surviving_mutant_detected: bool,
}

fn format_failure_detail_with_artifact(
    detail: Option<String>,
    artifact_digest: Option<&ArtifactDigest>,
) -> Option<String> {
    match (artifact_digest, detail) {
        (Some(digest), Some(extra)) => Some(format!("artifact={} {extra}", digest.as_str())),
        (Some(digest), None) => Some(format!("artifact={}", digest.as_str())),
        (None, extra) => extra,
    }
}

fn build_dst_failure_signals(
    parsed: ParsedDstFailures,
    tag: RequirementTag,
    artifact_digest: Option<&ArtifactDigest>,
) -> Vec<PlannedPassSignal> {
    let mut signals: Vec<PlannedPassSignal> = parsed
        .selected
        .into_iter()
        .map(|failure| PlannedPassSignal {
            detail: Some(failure.format_summary_detail(artifact_digest)),
            witness: Some(ReproWitness::DstSeed {
                seed: failure.seed(),
                scenario: tag.clone(),
                artifact_digest: artifact_digest.cloned(),
            }),
            linked_tags: vec![tag.clone()],
        })
        .collect();
    if let Some(overflow) = parsed.overflow {
        signals.push(PlannedPassSignal {
            detail: Some(overflow.format_summary_detail(artifact_digest)),
            witness: artifact_digest
                .cloned()
                .map(|digest| ReproWitness::ArtifactEvidence { digest }),
            linked_tags: vec![tag],
        });
    }
    signals
}

/// Purely assemble [`PassArtifacts`] from a completed watch pass with an explicit DST failure tag.
#[must_use]
#[expect(
    clippy::too_many_arguments,
    reason = "pure internal helper assembling pass signals, witnesses, and cursor updates without performing filesystem I/O"
)]
pub fn collect_pass_artifacts_with_tag(
    pass: WatchPassKind,
    outcome: WatchPassOutcome,
    active_window: Option<SeedWindow>,
    stdout: &str,
    stderr: &str,
    mut detail: Option<String>,
    artifact_digest: Option<&ArtifactDigest>,
    dst_failure_tag: &str,
    commit_state: &CommitExplorationState,
) -> PassArtifacts {
    let persisted_window = if pass == WatchPassKind::DstSweep && outcome.advances_seed_cursor() {
        active_window
    } else {
        None
    };
    let mut persisted_cov_reading = None;
    let mut plateau_detected = false;
    match pass {
        WatchPassKind::DstCovProbe => {
            if let Some(reading) = parse_dst_cov_reading(stdout) {
                match commit_state.last_cov_reading.filter(|&prev| reading.is_plateau_after(prev)) {
                    Some(prev) => {
                        plateau_detected = true;
                        detail = Some(format!(
                            "uncovered plateau detected: {}/{} lines covered ({} uncovered, prior {}/{})",
                            reading.covered_lines(),
                            reading.total_lines(),
                            reading.uncovered_lines(),
                            prev.covered_lines(),
                            prev.total_lines(),
                        ));
                    }
                    None => {
                        detail = Some(format!(
                            "coverage reading {}/{} lines covered ({} uncovered)",
                            reading.covered_lines(),
                            reading.total_lines(),
                            reading.uncovered_lines(),
                        ));
                    }
                }
                persisted_cov_reading = Some(reading);
            }
        }
        WatchPassKind::StaticVerify | WatchPassKind::DstSweep | WatchPassKind::DstMutantsProbe => {}
    }

    if pass == WatchPassKind::DstSweep && outcome.is_failure() {
        let parsed = parse_dst_failures(stdout, stderr);
        if let (false, Ok(tag)) =
            (parsed.selected.is_empty(), RequirementTag::parse(dst_failure_tag))
        {
            return PassArtifacts {
                signals: build_dst_failure_signals(parsed, tag, artifact_digest),
                persisted_window,
                persisted_cov_reading,
                plateau_detected,
                surviving_mutant_detected: false,
            };
        }
    }

    let mut surviving_mutant_detected = false;
    let witness = if pass == WatchPassKind::DstMutantsProbe && outcome.is_failure() {
        if let Some(mutant) = parse_surviving_mutant_witness_with_fallback(
            stdout,
            stderr,
            "symbiote",
            artifact_digest.cloned(),
        ) {
            surviving_mutant_detected = true;
            Some(mutant)
        } else {
            artifact_digest.cloned().map(|digest| ReproWitness::ArtifactEvidence { digest })
        }
    } else if outcome.is_failure() {
        artifact_digest.cloned().map(|digest| ReproWitness::ArtifactEvidence { digest })
    } else {
        None
    };

    let formatted_detail = if outcome.is_failure() {
        format_failure_detail_with_artifact(detail, artifact_digest)
    } else {
        detail
    };

    PassArtifacts {
        signals: vec![PlannedPassSignal {
            detail: formatted_detail,
            witness,
            linked_tags: Vec::new(),
        }],
        persisted_window,
        persisted_cov_reading,
        plateau_detected,
        surviving_mutant_detected,
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "single internal helper recording a cycle-budget timeout signal without spawning a pass"
)]
fn record_cycle_budget_timeout(
    log_path: &Path,
    last_seq: &mut u64,
    commit_oid: &GitOid,
    pass: WatchPassKind,
    prior_pass_event: Option<EventId>,
    budget_ms: u32,
    commit_state: &mut CommitExplorationState,
    out: &mut CommitPassesOutcome,
) -> Result<(), RunnerError> {
    let detail = format!("exceeded cycle window budget of {budget_ms}ms");
    let id = emit_pass_signal(
        log_path,
        last_seq,
        commit_oid,
        pass,
        WatchPassOutcome::TimedOut,
        Some(&detail),
        prior_pass_event,
        Vec::new(),
        None,
        None,
        None,
    )?;
    out.emitted = out.emitted.saturating_add(1);
    commit_state.last_event_id = Some(id);
    out.records.push(WatchPassRecord {
        commit_oid: commit_oid.clone(),
        pass,
        outcome: WatchPassOutcome::TimedOut,
        elapsed_ms: 0,
        event_id: Some(id),
        seed_window: None,
    });
    out.completed = false;
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "single internal helper recording artifacts, signal emission, and commit state updates for one executed pass"
)]
fn finalize_executed_pass(
    log_path: &Path,
    temp_id: &dyn TempIdPort,
    last_seq: &mut u64,
    commit_oid: &GitOid,
    pass: WatchPassKind,
    run_output: PassRunOutput,
    active_window: Option<SeedWindow>,
    prior_pass_event: &mut Option<EventId>,
    commit_state: &mut CommitExplorationState,
    out: &mut CommitPassesOutcome,
) -> Result<(), RunnerError> {
    let outcome = run_output.outcome;
    let mut persisted_window = None;
    let event_id = if outcome.emits_signal() {
        let artifact_digest = if outcome.is_failure() {
            let bounded = format_bounded_pass_output(
                pass,
                commit_oid,
                &run_output.stdout,
                &run_output.stderr,
                run_output.detail.as_deref(),
                MAX_WATCH_PASS_OUTPUT_BYTES,
            );
            Some(persist_pass_output_artifact(log_path, temp_id, &bounded)?)
        } else {
            None
        };
        let artifacts = collect_pass_artifacts_with_tag(
            pass,
            outcome,
            active_window,
            &run_output.stdout,
            &run_output.stderr,
            run_output.detail,
            artifact_digest.as_ref(),
            WATCH_DST_FAILURE_TAG,
            commit_state,
        );
        persisted_window = artifacts.persisted_window;
        let signal_count = artifacts.signals.len();
        let mut last_emitted_id = None;
        for (sig_idx, sig) in artifacts.signals.into_iter().enumerate() {
            let window_for_sig =
                seed_window_for_pass_signal(sig_idx, signal_count, persisted_window);
            let cov_for_sig = if sig_idx == 0 { artifacts.persisted_cov_reading } else { None };
            let id = emit_pass_signal(
                log_path,
                last_seq,
                commit_oid,
                pass,
                outcome,
                sig.detail.as_deref(),
                *prior_pass_event,
                sig.linked_tags,
                sig.witness.as_ref(),
                window_for_sig,
                cov_for_sig,
            )?;
            out.emitted = out.emitted.saturating_add(1);
            *prior_pass_event = Some(id);
            commit_state.last_event_id = Some(id);
            last_emitted_id = Some(id);
            if let Some(window) = window_for_sig {
                commit_state.next_seed = window.next_seed();
                commit_state.completed_windows = commit_state.completed_windows.saturating_add(1);
                out.seed_windows_executed = out.seed_windows_executed.saturating_add(1);
            }
            if let Some(reading) = cov_for_sig {
                commit_state.last_cov_reading = Some(reading);
            }
        }
        out.coverage_plateaus_detected =
            out.coverage_plateaus_detected.saturating_add(u32::from(artifacts.plateau_detected));
        out.surviving_mutants_detected = out
            .surviving_mutants_detected
            .saturating_add(u32::from(artifacts.surviving_mutant_detected));
        if pass == WatchPassKind::StaticVerify {
            commit_state.static_verified = true;
        }
        last_emitted_id
    } else {
        out.completed = false;
        None
    };

    if pass == WatchPassKind::DstSweep {
        commit_state.consecutive_harness_failures =
            next_harness_failure_streak(commit_state.consecutive_harness_failures, outcome);
    }

    out.records.push(WatchPassRecord {
        commit_oid: commit_oid.clone(),
        pass,
        outcome,
        elapsed_ms: run_output.elapsed_ms,
        event_id,
        seed_window: persisted_window,
    });
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "single internal helper encapsulating pinned-worktree pass execution so the caller enforces one commit-build-cache lifecycle"
)]
fn run_commit_passes(
    runner: &mut dyn ProcessRunner,
    clock: &dyn ClockPort,
    temp_id: &dyn TempIdPort,
    cargo_program: &ProgramName,
    active: &PinnedCommitWorktree,
    commit_oid: &GitOid,
    planned: Vec<WatchPassKind>,
    commit_state: &mut CommitExplorationState,
    options: &WatchOptions,
    log_path: &Path,
    last_seq: &mut u64,
    interrupt: &AtomicBool,
) -> Result<CommitPassesOutcome, RunnerError> {
    let cycle_started = clock.now();
    let mut out = CommitPassesOutcome {
        completed: true,
        preempted_by: None,
        emitted: 0,
        seed_windows_executed: 0,
        coverage_plateaus_detected: 0,
        surviving_mutants_detected: 0,
        records: Vec::with_capacity(planned.len()),
    };
    let mut prior_pass_event: Option<EventId> = commit_state.last_event_id;

    for (pass_idx, pass) in planned.into_iter().enumerate() {
        if pass_idx > 0 {
            if interrupt.load(Ordering::Acquire) {
                out.completed = false;
                break;
            }
            let latest_oid = resolve_ref_commit_oid(
                runner,
                &options.repo_path,
                &options.git_ref,
                options.pass_budget_secs,
            )?;
            if latest_oid != *commit_oid {
                out.records.push(WatchPassRecord {
                    commit_oid: commit_oid.clone(),
                    pass,
                    outcome: WatchPassOutcome::Preempted,
                    elapsed_ms: 0,
                    event_id: None,
                    seed_window: None,
                });
                out.preempted_by = Some(latest_oid);
                out.completed = false;
                break;
            }
        }

        let cycle_elapsed_ms = clock.now().saturating_duration_since(cycle_started);
        let budget_opt = match options.max_window_budget_ms {
            Some(wb) => wb.effective_pass_budget_ms(cycle_elapsed_ms, options.pass_budget_secs),
            None => Some(options.pass_budget_secs.as_millis()),
        };

        let Some(effective_budget_ms) = budget_opt else {
            let budget_ms = options.max_window_budget_ms.map_or(0, WatchWindowBudgetMs::as_u32);
            record_cycle_budget_timeout(
                log_path,
                last_seq,
                commit_oid,
                pass,
                prior_pass_event,
                budget_ms,
                commit_state,
                &mut out,
            )?;
            break;
        };

        let active_window = (pass == WatchPassKind::DstSweep)
            .then(|| SeedWindow::try_new(commit_state.next_seed, options.dst_seeds))
            .flatten();
        let dst_scope = WatchDstSweepScope::for_completed_windows(commit_state.completed_windows);
        let run_output = run_verification_pass(
            runner,
            clock,
            cargo_program,
            active,
            pass,
            commit_oid,
            commit_state.next_seed,
            dst_scope,
            active_window,
            options,
            effective_budget_ms,
            interrupt,
        );
        let emits_signal = run_output.outcome.emits_signal();

        finalize_executed_pass(
            log_path,
            temp_id,
            last_seq,
            commit_oid,
            pass,
            run_output,
            active_window,
            &mut prior_pass_event,
            commit_state,
            &mut out,
        )?;
        if !emits_signal {
            break;
        }
    }

    Ok(out)
}

/// Execute `sym watch` using injectable [`ProcessRunner`], [`ClockPort`],
/// [`TempIdPort`], [`DrainWaitPort`], and cooperative interrupt flag seams.
///
/// # Errors
///
/// Returns [`RunnerError`] when resolving scratch/log paths, loading an existing
/// signal log, resolving the watched Git ref, pinning a detached worktree, or
/// appending to the `babl-f` JSONL signal log fails.
pub fn execute_watch_with_ports<R, Clk, T, W>(
    options: &WatchOptions,
    runner: &mut R,
    clock: &Clk,
    temp_id: &T,
    drain_wait: &W,
    interrupt: &AtomicBool,
) -> Result<WatchReport, RunnerError>
where
    R: ProcessRunner,
    Clk: ClockPort + ?Sized,
    T: TempIdPort + ?Sized,
    W: DrainWaitPort + ?Sized,
{
    execute_watch_dyn(options, runner, &clock, &temp_id, &drain_wait, interrupt)
}

struct WatchRunAccum {
    cycles_executed: u32,
    commits_evaluated: u32,
    preemptions: u32,
    signals_emitted: u32,
    cleaned_worktrees: u32,
    seed_windows_executed: u32,
    coverage_plateaus_detected: u32,
    surviving_mutants_detected: u32,
    last_completed_commit: Option<GitOid>,
    passes: Vec<WatchPassRecord>,
    pending_commit: Option<GitOid>,
}

impl WatchRunAccum {
    fn new(cleaned_worktrees: u32) -> Self {
        Self {
            cycles_executed: 0,
            commits_evaluated: 0,
            preemptions: 0,
            signals_emitted: 0,
            cleaned_worktrees,
            seed_windows_executed: 0,
            coverage_plateaus_detected: 0,
            surviving_mutants_detected: 0,
            last_completed_commit: None,
            passes: Vec::new(),
            pending_commit: None,
        }
    }

    fn record_cleaned_worktree(&mut self, cleaned: bool) {
        self.cleaned_worktrees = self.cleaned_worktrees.saturating_add(u32::from(cleaned));
    }

    fn record_evaluation(&mut self, commit_oid: GitOid, eval: CommitPassesOutcome) {
        self.commits_evaluated = self.commits_evaluated.saturating_add(1);
        self.signals_emitted = self.signals_emitted.saturating_add(eval.emitted);
        self.seed_windows_executed =
            self.seed_windows_executed.saturating_add(eval.seed_windows_executed);
        self.coverage_plateaus_detected =
            self.coverage_plateaus_detected.saturating_add(eval.coverage_plateaus_detected);
        self.surviving_mutants_detected =
            self.surviving_mutants_detected.saturating_add(eval.surviving_mutants_detected);
        self.passes.extend(eval.records);
        if let Some(newer) = eval.preempted_by {
            self.preemptions = self.preemptions.saturating_add(1);
            self.pending_commit = Some(newer);
        }
        if eval.completed {
            self.last_completed_commit = Some(commit_oid);
        }
    }

    fn into_report(
        self,
        options: &WatchOptions,
        scratch_dir: WatchScratchDir,
        signal_log_path: SignalLogPath,
        stop_reason: WatchStopReason,
    ) -> WatchReport {
        let exploration =
            options.exploration_mode.is_continuous().then_some(WatchExplorationSummary {
                mode: options.exploration_mode,
                seed_windows_executed: self.seed_windows_executed,
                coverage_plateaus_detected: self.coverage_plateaus_detected,
                surviving_mutants_detected: self.surviving_mutants_detected,
            });
        WatchReport {
            git_ref: options.git_ref.clone(),
            repo_path: options.repo_path.clone(),
            scratch_dir,
            signal_log_path,
            stop_reason,
            cycles_executed: self.cycles_executed,
            commits_evaluated: self.commits_evaluated,
            preemptions: self.preemptions,
            signals_emitted: self.signals_emitted,
            cleaned_worktrees: self.cleaned_worktrees,
            last_completed_commit: self.last_completed_commit,
            passes: self.passes,
            exploration,
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "single internal loop helper separated from entry so the caller enforces unconditional build-cache cleanup on both Ok and Err"
)]
fn run_watch_loop(
    options: &WatchOptions,
    runner: &mut dyn ProcessRunner,
    clock: &dyn ClockPort,
    temp_id: &dyn TempIdPort,
    drain_wait: &dyn DrainWaitPort,
    cargo_program: &ProgramName,
    scratch_path: &Path,
    log_path: &Path,
    commit_states: &mut BTreeMap<GitOid, CommitExplorationState>,
    last_seq: &mut u64,
    interrupt: &AtomicBool,
    build_cache: &mut CommitBuildCache,
    acc: &mut WatchRunAccum,
) -> Result<WatchStopReason, RunnerError> {
    loop {
        if interrupt.load(Ordering::Acquire) {
            return Ok(WatchStopReason::Interrupted);
        }
        let commit_oid = match acc.pending_commit.take() {
            Some(preempted_oid) => preempted_oid,
            None => resolve_ref_commit_oid(
                runner,
                &options.repo_path,
                &options.git_ref,
                options.pass_budget_secs,
            )?,
        };
        acc.cycles_executed = acc.cycles_executed.saturating_add(1);

        let should_evaluate = options.exploration_mode.is_continuous()
            || acc.last_completed_commit.as_ref() != Some(&commit_oid);
        let planned = if should_evaluate {
            let commit_state = commit_states.entry(commit_oid.clone()).or_default();
            plan_cycle_passes(options, commit_state)
        } else {
            Vec::new()
        };

        if planned.is_empty() {
            acc.record_cleaned_worktree(build_cache.clear(
                runner,
                &options.repo_path,
                options.pass_budget_secs,
            ));
        } else {
            let commit_state = commit_states.entry(commit_oid.clone()).or_default();
            let (active, cleaned_prior) = build_cache.ensure_for_commit(
                runner,
                &options.repo_path,
                scratch_path,
                &commit_oid,
                temp_id,
                options.pass_budget_secs,
            )?;
            acc.record_cleaned_worktree(cleaned_prior);
            let eval = run_commit_passes(
                runner,
                clock,
                temp_id,
                cargo_program,
                active,
                &commit_oid,
                planned,
                commit_state,
                options,
                log_path,
                last_seq,
                interrupt,
            )?;
            let preempted = eval.preempted_by.is_some();
            let completed = eval.completed;
            acc.record_evaluation(commit_oid, eval);
            if preempted || (!options.exploration_mode.is_continuous() && completed) {
                acc.record_cleaned_worktree(build_cache.clear(
                    runner,
                    &options.repo_path,
                    options.pass_budget_secs,
                ));
            }
        }

        if let Some(reason) = options
            .cycle_limit
            .stop_reason_after_cycle(acc.cycles_executed, interrupt.load(Ordering::Acquire))
        {
            return Ok(reason);
        }
        if acc.pending_commit.is_none() {
            drain_wait
                .wait(DrainWaitKind::BlockedPoll, Duration::from_millis(options.poll_ms.as_u64()));
        }
    }
}

/// Execute the `sym watch` polling loop with an explicitly injected `cargo_bin` executable name.
///
/// # Errors
///
/// Returns [`RunnerError`] if setup, Git discovery, pass persistence, or cleanup fails.
pub fn execute_watch_dyn_with_cargo(
    options: &WatchOptions,
    runner: &mut dyn ProcessRunner,
    clock: &dyn ClockPort,
    temp_id: &dyn TempIdPort,
    drain_wait: &dyn DrainWaitPort,
    interrupt: &AtomicBool,
    cargo_bin: &str,
) -> Result<WatchReport, RunnerError> {
    let cargo_program = ProgramName::try_new(cargo_bin.to_owned()).map_err(|err| {
        RunnerError::InvalidConfig { field: "watch_command", detail: err.to_string() }
    })?;
    let (raw_scratch_dir, signal_log_path) = match (&options.scratch_dir, &options.signal_log_path)
    {
        (Some(scratch), Some(log)) => (scratch.clone(), log.clone()),
        (scratch_opt, log_opt) => {
            let common =
                resolve_common_git_dir(runner, &options.repo_path, options.pass_budget_secs)?;
            let scratch = match scratch_opt {
                Some(explicit) => explicit.clone(),
                None => default_watch_scratch_dir(&common, &temp_id.temp_dir())?,
            };
            let log = match log_opt {
                Some(explicit) => explicit.clone(),
                None => default_signal_log_path(&common)?,
            };
            (scratch, log)
        }
    };
    let scratch_dir = resolve_absolute_scratch_dir(Path::new(raw_scratch_dir.as_str()))?;
    let locked_scratch = LockedWatchScratchDir::acquire(scratch_dir)?;
    let log_path = Path::new(signal_log_path.as_str());

    let (existing_records, signal_log) = repair_and_load_signal_log(log_path)?;
    let mut last_seq = signal_log
        .accepted()
        .iter()
        .filter(|acc| *acc.id().producer() == WATCH_PRODUCER_ID)
        .map(|acc| *acc.id().seq())
        .max()
        .unwrap_or(0);
    let mut commit_states = rehydrate_commit_states(&existing_records);
    let cleaned_worktrees = locked_scratch.cleanup_stale_worktrees(
        runner,
        &options.repo_path,
        options.pass_budget_secs,
    );
    let mut acc = WatchRunAccum::new(cleaned_worktrees);
    let mut build_cache = CommitBuildCache::empty();

    let loop_result = run_watch_loop(
        options,
        runner,
        clock,
        temp_id,
        drain_wait,
        &cargo_program,
        locked_scratch.path(),
        log_path,
        &mut commit_states,
        &mut last_seq,
        interrupt,
        &mut build_cache,
        &mut acc,
    );
    acc.record_cleaned_worktree(build_cache.clear(
        runner,
        &options.repo_path,
        options.pass_budget_secs,
    ));
    let stop_reason = loop_result?;
    let scratch_dir = locked_scratch.into_scratch_dir();

    Ok(acc.into_report(options, scratch_dir, signal_log_path, stop_reason))
}

/// Execute the `sym watch` polling loop using object-safe injected port references.
///
/// # Errors
///
/// Returns [`RunnerError`] if setup, Git discovery, pass persistence, or cleanup fails.
pub fn execute_watch_dyn(
    options: &WatchOptions,
    runner: &mut dyn ProcessRunner,
    clock: &dyn ClockPort,
    temp_id: &dyn TempIdPort,
    drain_wait: &dyn DrainWaitPort,
    interrupt: &AtomicBool,
) -> Result<WatchReport, RunnerError> {
    execute_watch_dyn_with_cargo(options, runner, clock, temp_id, drain_wait, interrupt, "cargo")
}
