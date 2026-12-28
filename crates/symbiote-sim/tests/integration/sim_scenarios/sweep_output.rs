//! The output of a failed DST sweep, from the tracks that print it to the signals of `sym watch`.
//!
//! Each seed plans which seeds of some tracks fail, and with what text. The runner of the real
//! tracks runs them and makes the lines for the failures. They get into an output as `cargo
//! nextest` makes it: tracks in any order, on either stream, with an indent, between other lines,
//! and some of them again at the end. `cargo xtask dst` adds its line about the window.
//!
//! Oracles, from the plan:
//! - each printed failure is read once, with its track, seeds, trials, command and first line of
//!   text, and a line that is cut or has a wrong field is not read as a failure;
//! - when there are too many, the tracks take turns, and the rest is counted with its tracks;
//! - only a sweep with failures and the line for its own window moves the seed position;
//! - each signal has the seed, the command to run it again and the artifact in its bounded summary;
//! - an artifact that is too long keeps the start and the end of the output.

use core::fmt::Write as _;
use core::num::{NonZeroU8, NonZeroU32};
use core::sync::atomic::{AtomicU32, Ordering};
use std::env::VarError;

use symbiote_babl::{GitOid, ReproWitness};
use symbiote_babl_runner::types::SeedCount;
use symbiote_babl_runner::watch::{
    CommitExplorationState, DstFailureScope, DstFailureWitness, MAX_PARSED_DST_FAILURES,
    MAX_SIGNAL_SUMMARY_BYTES, ParsedDstFailures, SeedWindow, WATCH_DST_FAILURE_TAG, WatchPassKind,
    WatchPassOutcome, classify_nonzero_pass_outcome, collect_pass_artifacts_with_tag,
    format_bounded_pass_output, format_pass_summary, parse_dst_cov_reading, parse_dst_failure_line,
    parse_dst_failures, parse_surviving_mutant_witness,
};
use symbiote_kernel::ArtifactDigest;
use symbiote_runtime::ManualClock;
use symbiote_sim::{
    DST_CONFLUENCE_TRIALS_ENV, DST_SEED_COUNT_ENV, DST_START_SEED_ENV, SimError, SimRng,
    run_seed_window_track_with_env,
};

use crate::runner_contract::{check, fail};

const OID: &str = "0123456789abcdef0123456789abcdef01234567";
/// The most failures that one track prints, from the specification of the runner.
const MOST_PER_TRACK: usize = 8;
/// What stands in an artifact for the part that was left out.
const LEFT_OUT: &str = "\n...[truncated]...\n";
/// Parts of the text of a failure, with those that look like a part of the line itself.
const PARTS: [&str; 18] = [
    "a",
    "word ",
    " ",
    "\"",
    " replay=\"x\" ",
    "error=",
    " seed=9 ",
    "trials=0",
    "é",
    "────",
    "\u{2028}",
    "\t",
    "\u{1b}[31m",
    "\r",
    "\n  at x.rs:1 ",
    "\n\nnote: ",
    "DST-FAILURE ",
    "\\n",
];

/// How much of the space a run of this track used.
#[derive(Debug, Default)]
pub(crate) struct SweepOutputReport {
    pub(crate) failures: usize,
    pub(crate) left_out: usize,
    pub(crate) oracle_failed: usize,
    pub(crate) harness_failed: usize,
    pub(crate) cut: usize,
}

/// The window that each track of one sweep ran.
#[derive(Debug, Clone, Copy)]
struct Window {
    start: u64,
    count: NonZeroU32,
    trials: NonZeroU8,
}

/// One track with failures: what it printed, and what must be read from that.
struct Track {
    name: String,
    printed: String,
    failures: Vec<DstFailureWitness>,
}

fn small(rng: &mut SimRng, below: usize) -> u32 {
    u32::try_from(rng.next_usize_below(below)).unwrap_or(0)
}

fn window(rng: &mut SimRng, count: usize) -> Result<Window, SimError> {
    let count = NonZeroU32::new(1 + small(rng, count)).ok_or_else(|| fail("sweep_count"))?;
    let start = match rng.next_usize_below(4) {
        0 => 0,
        1 => rng.next_u64() % 1_000_000_000,
        2 => 1_000_000_000,
        _ => u64::MAX - u64::from(count.get() - 1),
    };
    let trials = u8::try_from(1 + small(rng, 64)).ok().and_then(NonZeroU8::new);
    Ok(Window { start, count, trials: trials.ok_or_else(|| fail("sweep_trials"))? })
}

fn text(rng: &mut SimRng) -> String {
    let mut text = "E".to_owned();
    for _ in 0..rng.next_usize_below(7) {
        text.push_str(PARTS[rng.next_usize_below(PARTS.len())]);
    }
    if rng.chance_percent(5) {
        text.push_str(&"long ".repeat(300));
    }
    text
}

/// The first line of the text, as a signal can have it.
fn first_line(text: &str) -> String {
    let line: String = text
        .chars()
        .take_while(|ch| *ch != '\n')
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
    line.trim_ascii().to_owned()
}

fn command(name: &str, start: u64, count: u32, trials: NonZeroU8) -> String {
    format!(
        "cargo xtask dst --profile bounded --start-seed {start} --seeds {count} --trials {trials} \
         --filter 'test(=seed_window::{name})'"
    )
}

/// Run one track with the runner of the real tracks, and let some of its seeds fail.
fn run_track(rng: &mut SimRng, name: String, window: Window) -> Result<Track, SimError> {
    let whole = rng.chance_percent(15);
    // For each seed: its text if it fails, and if it fails again when it runs alone.
    let mut plan: Vec<(Option<String>, bool)> = Vec::new();
    for _ in 0..window.count.get() {
        let fails = !whole && rng.chance_percent(60);
        plan.push((fails.then(|| text(rng)), rng.chance_percent(70)));
    }
    if !whole && plan.iter().all(|(error, _)| error.is_none()) {
        plan[0].0 = Some(text(rng));
    }
    let whole_text = text(rng);
    let runs: Vec<AtomicU32> = plan.iter().map(|_| AtomicU32::new(0)).collect();
    let lookup = |variable: &str| match variable {
        DST_START_SEED_ENV => Ok(window.start.to_string()),
        DST_SEED_COUNT_ENV => Ok(window.count.to_string()),
        DST_CONFLUENCE_TRIALS_ENV => Ok(window.trials.to_string()),
        _ => Err(VarError::NotPresent),
    };
    let check_seed = |seed: u64, _trials: usize| {
        let at = usize::try_from(seed - window.start).map_err(|err| err.to_string())?;
        let again = runs[at].fetch_add(1, Ordering::Relaxed) > 0;
        match &plan[at] {
            (Some(error), repeats) if *repeats || !again => Err(error.clone()),
            _ => Ok(()),
        }
    };
    let check_window = |_| if whole { Err(whole_text.clone()) } else { Ok(()) };
    let clock = ManualClock::new();
    let Err(printed) =
        run_seed_window_track_with_env(lookup, None, &name, &clock, check_seed, check_window)
    else {
        return Err(fail("sweep_track_passed"));
    };
    let failure = |scope, replay, error: &str| DstFailureWitness {
        track: name.clone(),
        scope,
        trials: window.trials,
        replay,
        error: first_line(error),
    };
    let failures = if whole {
        let scope = DstFailureScope::WholeWindow { start_seed: window.start, seeds: window.count };
        let replay = command(&name, window.start, window.count.get(), window.trials);
        vec![failure(scope, replay, &whole_text)]
    } else {
        (0..)
            .zip(&plan)
            .filter_map(|(offset, (error, repeats)): (u64, _)| {
                let seed = window.start + offset;
                let scope = DstFailureScope::SingleSeed { seed, repeats: *repeats };
                let replay = command(&name, seed, 1, window.trials);
                error.as_ref().map(|error| failure(scope, replay, error))
            })
            .take(MOST_PER_TRACK)
            .collect()
    };
    Ok(Track { name, printed, failures })
}

/// The part of the output of `cargo nextest` for one failed test.
fn block(rng: &mut SimRng, track: &Track, out: &mut String) {
    let indent = if rng.chance_percent(50) { "    " } else { "" };
    let _ = writeln!(out, "        FAIL [   0.123s] symbiote-sim seed_window::{}", track.name);
    out.push_str("  stderr ───\n");
    for line in track.printed.split('\n') {
        let _ = writeln!(out, "{indent}{line}");
    }
    let _ = writeln!(out, "{indent}assertion `left == right` failed");
    let _ = writeln!(out, "{indent}  left: Err({:?})", track.printed);
    let _ = writeln!(out, "{indent} right: Ok(())\n");
}

/// Print the tracks. Returns both streams and the order in which the tracks are read.
fn print(rng: &mut SimRng, tracks: &[Track]) -> ([String; 2], Vec<usize>) {
    let mut order: Vec<usize> = (0..tracks.len()).collect();
    rng.shuffle(&mut order);
    let mut streams =
        [String::new(), "   Compiling symbiote-sim v0.0.0\n────────────\n".to_owned()];
    let mut seen = [Vec::new(), Vec::new()];
    let split = rng.chance_percent(20);
    for &at in &order {
        let stream = if split { rng.next_usize_below(2) } else { 1 };
        block(rng, &tracks[at], &mut streams[stream]);
        seen[stream].push(at);
    }
    if rng.chance_percent(50) {
        streams[1].push_str("     Summary [   9.000s] some tests failed\n");
        for &at in &order {
            if rng.chance_percent(80) {
                block(rng, &tracks[at], &mut streams[1]);
                seen[1].push(at);
            }
        }
    }
    let mut read = Vec::new();
    for at in seen.concat() {
        if !read.contains(&at) {
            read.push(at);
        }
    }
    (streams, read)
}

/// Add the line of `cargo xtask dst`. Returns whether it tells that each track ran the window.
fn add_window_line(rng: &mut SimRng, out: &mut String, window: Window, tracks: &[Track]) -> bool {
    let Window { mut start, count, trials } = window;
    let mut seeds = count.get();
    let names: Vec<&str> = tracks.iter().map(|track| track.name.as_str()).collect();
    let form = rng.next_usize_below(10);
    match form {
        0 => start = start.wrapping_add(1),
        1 => seeds += 1,
        _ => {}
    }
    let ran = format!("start_seed={start} seeds={seeds} trials={trials}");
    let _ = match form {
        2 => writeln!(out, "dst: incomplete {ran}: 1/57 seed-window tracks finished (missing: x)"),
        3 => writeln!(
            out,
            "dst: all 57 seed-window tracks passed {ran}, but the test command failed"
        ),
        4 => Ok(()),
        5 => writeln!(out, "dst: all 57 seed-window tracks finished {ran}"),
        _ => writeln!(
            out,
            "dst: all 57 seed-window tracks finished {ran} (failed: {})",
            names.join(", ")
        ),
    };
    form > 5
}

/// Let the tracks take turns. Returns the chosen failures and how many each track got.
fn take_turns(tracks: &[&Track]) -> (Vec<DstFailureWitness>, Vec<usize>) {
    let mut chosen = Vec::new();
    let mut taken = vec![0; tracks.len()];
    for turn in 0..MOST_PER_TRACK {
        for (track, count) in tracks.iter().zip(&mut taken) {
            if let Some(failure) = track.failures.get(turn)
                && chosen.len() < MAX_PARSED_DST_FAILURES
            {
                chosen.push(failure.clone());
                *count += 1;
            }
        }
    }
    (chosen, taken)
}

/// Check what was read against the plan. Returns the number of failures that were left out.
fn check_failures(read: &ParsedDstFailures, tracks: &[&Track]) -> Result<usize, SimError> {
    let all: usize = tracks.iter().map(|track| track.failures.len()).sum();
    let (chosen, taken) = take_turns(tracks);
    check(read.total_printed == all, "sweep_count_of_failures")?;
    check(read.selected == chosen, "sweep_failures")?;
    let left_out = all - chosen.len();
    let Some(overflow) = &read.overflow else {
        return check(left_out == 0, "sweep_left_out_is_not_told").map(|()| 0);
    };
    let without = |none: bool| {
        tracks
            .iter()
            .zip(&taken)
            .filter(move |(track, count)| **count < track.failures.len() && (**count == 0) == none)
            .map(|(track, _)| track.name.clone())
    };
    let names: Vec<String> = without(true).chain(without(false)).collect();
    check(left_out > 0, "sweep_told_without_need")?;
    check(
        (overflow.total_printed, overflow.recorded, overflow.omitted)
            == (all, chosen.len(), left_out),
        "sweep_counts_of_left_out",
    )?;
    check(overflow.omitted_tracks == names, "sweep_tracks_of_left_out")?;
    Ok(left_out)
}

/// Check that each failure has a signal from which it can be run again.
fn check_signals(
    [stdout, stderr]: &[String; 2],
    chosen: &[DstFailureWitness],
    window: Option<SeedWindow>,
    outcome: WatchPassOutcome,
    left_out: usize,
) -> Result<(), SimError> {
    let oid = GitOid::try_new(OID).map_err(|_err| fail("sweep_oid"))?;
    let digest = ArtifactDigest::sha256_from_bytes(stderr.as_bytes())
        .map_err(|_err| fail("sweep_digest"))?;
    let artifacts = collect_pass_artifacts_with_tag(
        WatchPassKind::DstSweep,
        outcome,
        window,
        stdout,
        stderr,
        Some(stderr.clone()),
        Some(&digest),
        WATCH_DST_FAILURE_TAG,
        &CommitExplorationState::default(),
    );
    let moves = outcome == WatchPassOutcome::OracleFailed;
    check(artifacts.persisted_window == window.filter(|_| moves), "sweep_seed_position")?;
    let signals = chosen.len() + usize::from(left_out > 0);
    check(artifacts.signals.len() == signals, "sweep_count_of_signals")?;
    for (failure, signal) in chosen.iter().zip(&artifacts.signals) {
        let seed = match failure.scope {
            DstFailureScope::SingleSeed { seed, .. } => seed,
            DstFailureScope::WholeWindow { start_seed, .. } => start_seed,
        };
        check(
            matches!(&signal.witness, Some(ReproWitness::DstSeed { seed: told, scenario, artifact_digest })
                if *told == seed
                    && scenario.to_string() == WATCH_DST_FAILURE_TAG
                    && artifact_digest.as_ref() == Some(&digest)),
            "sweep_witness",
        )?;
        let detail = signal.detail.as_deref();
        let summary = format_pass_summary(WatchPassKind::DstSweep, outcome, &oid, detail);
        check(summary.as_str().len() <= MAX_SIGNAL_SUMMARY_BYTES, "sweep_summary_too_long")?;
        check(!summary.as_str().contains(char::is_control), "sweep_summary_has_control")?;
        let parts = [
            format!(" track={} ", failure.track),
            format!("seed={seed} "),
            format!(" trials={} ", failure.trials),
            format!(" artifact={} ", digest.as_str()),
            format!(" replay=\"{}\" ", failure.replay),
        ];
        check(
            parts.iter().all(|part| summary.as_str().contains(part)),
            "sweep_summary_lost_a_part",
        )?;
    }
    // Without a failure that can be read, the summary has the start of the output itself.
    let raw = format_pass_summary(WatchPassKind::DstSweep, outcome, &oid, Some(stderr));
    check(raw.as_str().len() <= MAX_SIGNAL_SUMMARY_BYTES, "sweep_raw_summary_too_long")?;
    check(!raw.as_str().contains(char::is_control), "sweep_raw_summary_has_control")?;
    let Some(last) = artifacts.signals.last().filter(|_| left_out > 0) else {
        return Ok(());
    };
    let told = last.detail.as_deref().is_some_and(|detail| {
        detail.contains(&format!("{left_out} omitted")) && detail.contains(digest.as_str())
    });
    check(told, "sweep_signal_of_left_out")?;
    check(
        matches!(&last.witness, Some(ReproWitness::ArtifactEvidence { digest: told }) if *told == digest),
        "sweep_witness_of_left_out",
    )
}

/// Check the artifact at a limit from nothing to more than the whole output.
fn check_artifact(rng: &mut SimRng, [stdout, stderr]: &[String; 2]) -> Result<(), SimError> {
    let oid = GitOid::try_new(OID).map_err(|_err| fail("sweep_oid"))?;
    let pass = WatchPassKind::DstSweep;
    let mut whole =
        format!("=== sym watch pass output ===\npass: {}\ncommit: {OID}\n", pass.as_str());
    for (name, stream) in [("stdout", stdout), ("stderr", stderr)] {
        if !stream.is_empty() {
            let _ = write!(whole, "=== {name} ===\n{stream}\n");
        }
    }
    let most = match rng.next_usize_below(4) {
        0 => rng.next_usize_below(2 * LEFT_OUT.len()),
        1 => whole.len() - rng.next_usize_below(3),
        _ => rng.next_usize_below(whole.len() + 9),
    };
    let bytes = format_bounded_pass_output(pass, &oid, stdout, stderr, None, most);
    let artifact = String::from_utf8(bytes).map_err(|_err| fail("sweep_artifact_not_text"))?;
    if whole.len() <= most {
        return check(artifact == whole, "sweep_artifact_changed");
    }
    check(artifact.len() <= most, "sweep_artifact_too_long")?;
    // At each cut up to three bytes of one character are lost.
    check(artifact.len() + 6 >= most, "sweep_artifact_too_short")?;
    if most <= LEFT_OUT.len() {
        return check(whole.ends_with(&artifact), "sweep_artifact_not_the_end");
    }
    // The end can have the mark too, but only if the output has it.
    let Some((start, end)) = artifact.split_once(LEFT_OUT) else {
        return Err(fail("sweep_artifact_without_mark"));
    };
    check(whole.starts_with(start) && whole.ends_with(end), "sweep_artifact_parts")?;
    check(end.len() + 3 >= start.len(), "sweep_artifact_lost_the_end")
}

/// Cut a line, or make one of its fields wrong.
fn check_bad_line(rng: &mut SimRng, track: &Track) -> Result<bool, SimError> {
    let lines: Vec<&str> =
        track.printed.lines().filter(|line| line.starts_with("DST-FAILURE track=")).collect();
    let at = rng.next_usize_below(track.failures.len());
    let (Some(line), Some(failure)) = (lines.get(at), track.failures.get(at)) else {
        return Err(fail("sweep_line_is_missing"));
    };
    if rng.chance_percent(50) {
        let head = line.find(" error=").map_or(line.len(), |found| found + " error=".len());
        let end = if rng.chance_percent(30) { head } else { rng.next_usize_below(line.len()) };
        let end = line.floor_char_boundary(end);
        let kept = first_line(line.get(head..end).unwrap_or(""));
        let wanted =
            (!kept.is_empty()).then(|| DstFailureWitness { error: kept, ..failure.clone() });
        check(parse_dst_failure_line(&line[..end]) == wanted, "sweep_cut_line")?;
        return Ok(true);
    }
    let trials = format!(" trials={} ", failure.trials);
    let name = format!(" track={} ", failure.track);
    let (old, new) = match rng.next_usize_below(9) {
        0 => (trials.as_str(), " "),
        1 => (trials.as_str(), " trials=0 "),
        2 => (trials.as_str(), " trials=256 "),
        3 => (trials.as_str(), " trials=1 more=1 "),
        4 => (trials.as_str(), " trials=1 word "),
        5 => (name.as_str(), " "),
        6 => (name.as_str(), " track= "),
        7 => ("seed=", "seed=-"),
        _ => (" replay=\"cargo", " replay=cargo"),
    };
    let bad = line.replacen(old, new, 1);
    check(bad != *line, "sweep_line_not_changed")?;
    check(parse_dst_failure_line(&bad).is_none(), "sweep_wrong_line_is_read")?;
    Ok(false)
}

/// Check the table of `cargo xtask dst-cov` and the list of `cargo mutants`.
fn check_probes(rng: &mut SimRng) -> Result<(), SimError> {
    let total = 1 + rng.next_u64() % 1_000_000;
    let covered = rng.next_u64() % (total + 1);
    let mut table = String::new();
    for name in ["symbiote-kernel", "symbiote-sim"].iter().take(rng.next_usize_below(3)) {
        let _ = writeln!(table, "{name:<24} {:>10} {:>10} {:>10}", "1.00%", "2.00%", "3.00%");
    }
    let _ = writeln!(
        table,
        "{:<24} {:>10} {:>10} {:>10}  (lines: {covered}/{total})",
        "TOTAL", "1.00%", "2.00%", "3.00%"
    );
    let read = parse_dst_cov_reading(&table);
    check(
        read.is_some_and(|read| (read.covered_lines(), read.total_lines()) == (covered, total)),
        "sweep_coverage",
    )?;

    let (place, owner) = [
        ("crates/symbiote-babl/src/event.rs", "symbiote-babl"),
        ("apps/symbiote/src/cli.rs", "symbiote"),
        ("xtask/src/dst.rs", "symbiote"),
    ][rng.next_usize_below(3)];
    let mutant = format!("{place}:{}:5: replace f -> bool with true", 1 + small(rng, 900));
    let list =
        format!("Found 2 mutants to test\ncaught   a.rs:1:1: b\nMISSED   {mutant}\nMISSED   z\n");
    let (stdout, stderr) =
        if rng.chance_percent(50) { (list.as_str(), "") } else { ("", list.as_str()) };
    check(
        matches!(parse_surviving_mutant_witness(stdout, stderr), Some(ReproWitness::SurvivingMutant { mutant: read, target_crate, .. })
            if read.as_str() == mutant && target_crate.as_str() == owner),
        "sweep_mutant",
    )
}

pub(crate) fn run_sweep_output_chaos(seed: u64) -> Result<SweepOutputReport, SimError> {
    let mut rng = SimRng::from_u64(seed ^ 0x51d7_3c0e_a946_b28f);
    let mut report = SweepOutputReport::default();
    // Many tracks, or many failures in some tracks, are more than a sweep can have signals for.
    let (most_tracks, most_seeds) =
        [(4, 12), (4, 12), (4, 12), (14, 12), (90, 2)][rng.next_usize_below(5)];
    let window = window(&mut rng, most_seeds)?;
    let mut tracks = Vec::new();
    for at in 0..=rng.next_usize_below(most_tracks) {
        tracks.push(run_track(&mut rng, format!("track_{at}"), window)?);
    }
    let (mut streams, order) = print(&mut rng, &tracks);
    let finished = add_window_line(&mut rng, &mut streams[0], window, &tracks);
    let in_order: Vec<&Track> = order.iter().map(|at| &tracks[*at]).collect();

    let read = parse_dst_failures(&streams[0], &streams[1]);
    let left_out = check_failures(&read, &in_order)?;
    report.failures += read.total_printed;
    report.left_out += left_out;

    let seeds = SeedCount::try_new(window.count).map_err(|_err| fail("sweep_seed_count"))?;
    let active = SeedWindow::try_new(window.start, seeds);
    let outcome =
        classify_nonzero_pass_outcome(WatchPassKind::DstSweep, active, &streams[0], &streams[1]);
    let wanted = if finished && active.is_some() {
        report.oracle_failed += 1;
        WatchPassOutcome::OracleFailed
    } else {
        report.harness_failed += 1;
        WatchPassOutcome::HarnessFailed
    };
    check(outcome == wanted, "sweep_outcome")?;
    check_signals(&streams, &read.selected, active, outcome, left_out)?;
    check_artifact(&mut rng, &streams)?;
    for track in tracks.iter().take(4) {
        report.cut += usize::from(check_bad_line(&mut rng, track)?);
    }
    check_probes(&mut rng)?;
    Ok(report)
}

/// Bound to `spec/features/sim.feature` (`@SIM-53`).
#[test]
fn each_printed_failure_of_a_sweep_gets_a_signal_or_is_counted() {
    let mut total = SweepOutputReport::default();
    for seed in 1..=60 {
        let ran = run_sweep_output_chaos(seed);
        assert!(ran.is_ok(), "sweep output seed {seed}: {ran:?}");
        let ran = ran.unwrap_or_default();
        total.failures += ran.failures;
        total.left_out += ran.left_out;
        total.oracle_failed += ran.oracle_failed;
        total.harness_failed += ran.harness_failed;
        total.cut += ran.cut;
    }
    assert!(total.failures > 0 && total.left_out > 0, "{total:?}");
    assert!(total.oracle_failed > 0 && total.harness_failed > 0 && total.cut > 0, "{total:?}");
}
