//! The real `sym`, told to stop by a signal while a command of it runs.

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

use symbiote_adapter_cli::{
    CommandArgs, CommandSpec, CommandStdin, ExitCode, ProcessExit, ProcessRunner as _, ProgramName,
    StdProcessRunner,
};
use symbiote_runtime::SystemClock;

/// Stands in for each program that `sym` starts. It writes its PID and a descendant PID, logs
/// when it starts, and logs when it ends by itself once the file `go` appears.
const TOOL: &str = r#"#!/bin/sh
dir="${0%/bin/*}"
sleep 60 &
child=$!
printf '%s\n%s\n' "$$" "$child" >> "$dir/pids"
echo "started ${0##*/}" >> "$dir/told"
i=0
while [ ! -e "$dir/go" ] && [ "$i" -lt 600 ]; do sleep 0.1; i=$((i + 1)); done
kill "$child" 2> /dev/null
echo "ended ${0##*/}" >> "$dir/told"
echo bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb
"#;

/// Sends the requested signal (`TERM` or `INT`) while the first program runs, waits for `sym` to
/// end, checks whether any recorded child or descendant PID is still alive, and returns `sym`'s
/// exit status. Only the stand-ins and the tools of the system are on the path.
const SCRIPT: &str = r#"
place="$1"
sig="$2"
sym="$3"
shift 3
cd "$place/work" || exit 1
PATH="$place/bin:/usr/bin:/bin" "$sym" "$@" > "$place/out" 2>&1 &
sym=$!
i=0
while [ ! -s "$place/told" ] && [ "$i" -lt 600 ]; do sleep 0.1; i=$((i + 1)); done
kill "-$sig" "$sym"
i=0
while kill -0 "$sym" 2> /dev/null && [ "$i" -lt 30 ]; do sleep 0.1; i=$((i + 1)); done
: > "$place/go"
wait "$sym"
rc=$?
: > "$place/alive"
is_live_pid() {
  if ! kill -0 "$1" 2> /dev/null; then
    return 1
  fi
  if stat=$(ps -o stat= -p "$1" 2> /dev/null); then
    stat=$(printf '%s' "$stat" | tr -d '[:space:]')
    case "$stat" in
      ""|Z*|X*) return 1 ;;
      *) return 0 ;;
    esac
  fi
  return 0
}
if [ -f "$place/pids" ]; then
  while read -r pid; do
    if [ -n "$pid" ]; then
      j=0
      while is_live_pid "$pid" && [ "$j" -lt 10 ]; do sleep 0.05; j=$((j + 1)); done
      if is_live_pid "$pid"; then
        echo "$pid" >> "$place/alive"
        kill -KILL "$pid" 2> /dev/null
      fi
    fi
  done < "$place/pids"
fi
exit "$rc"
"#;

struct Place(PathBuf);

impl Place {
    fn new(label: &str) -> std::io::Result<Self> {
        let name = format!("sym-stop-signal-{label}-{}", std::process::id());
        let place = Self(std::env::temp_dir().join(name));
        drop(fs::remove_dir_all(&place.0));
        fs::create_dir_all(place.0.join("work"))?;
        fs::create_dir_all(place.0.join("bin"))?;
        for name in ["git", "cargo", "codex"] {
            let path = place.0.join("bin").join(name);
            fs::write(&path, TOOL)?;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755))?;
        }
        Ok(place)
    }

    fn text(&self, name: &str) -> String {
        self.0.join(name).to_string_lossy().into_owned()
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        drop(fs::remove_dir_all(&self.0));
    }
}

struct SignalRunOutcome {
    told: Vec<String>,
    exit: ProcessExit,
    alive_pids: Vec<String>,
}

/// What the programs told that `sym` started, the exit status of `sym`, and any recorded child or
/// descendant PIDs still alive after `sym` exited when `signal` (`"TERM"` or `"INT"`) arrived
/// during the first command.
fn run_around_a_signal(
    place: &Place,
    signal: &str,
    args: &[&str],
) -> Result<SignalRunOutcome, String> {
    let bin = env!("CARGO_BIN_EXE_sym");
    let mut words = ["-c", SCRIPT, "sh"].map(str::to_owned).to_vec();
    words.extend([place.0.to_string_lossy().into_owned(), signal.to_owned(), bin.to_owned()]);
    words.extend(args.iter().map(|arg| (*arg).to_owned()));
    let spec = CommandSpec {
        program: ProgramName::try_new("sh".to_owned()).map_err(|err| err.to_string())?,
        args: CommandArgs::try_new(words).map_err(|err| err.to_string())?,
        stdin: CommandStdin::empty(),
        working_dir: None,
    };
    let mut runner = StdProcessRunner::with_clock(SystemClock::new());
    let ended = runner.run(&spec).map_err(|err| format!("script: {err}"))?;
    let told = fs::read_to_string(Path::new(&place.text("told")));
    let lines = told.map_err(|err| format!("told: {err}"))?.lines().map(str::to_owned).collect();
    let alive_raw = fs::read_to_string(Path::new(&place.text("alive"))).unwrap_or_default();
    let alive_pids = alive_raw.lines().filter(|l| !l.is_empty()).map(str::to_owned).collect();
    Ok(SignalRunOutcome { told: lines, exit: ended.exit, alive_pids })
}

/// What the programs told that `sym` started, when `SIGTERM` came during the first one.
fn told_around_a_signal(place: &Place, args: &[&str]) -> Result<Vec<String>, String> {
    run_around_a_signal(place, "TERM", args).map(|outcome| outcome.told)
}

/// Known flaw: `T-BUG-SIGNALS-DO-NOT-STOP-COMMANDS`. Remove `should_panic` with the fix.
#[test]
#[should_panic(expected = "sym lets the provider go on after SIGTERM")]
fn a_run_stops_its_provider_at_a_signal() {
    let told = Place::new("run").map_err(|err| err.to_string()).and_then(|place| {
        let args = ["run", "--provider", "codex", "--goal", "hello", "--max-ticks", "20"];
        told_around_a_signal(&place, &args)
    });
    assert!(told.is_ok(), "{told:?}");
    let told = told.unwrap_or_default();
    assert_eq!(told.first().map(String::as_str), Some("started codex"), "no provider: {told:?}");
    assert_eq!(told.len(), 1, "sym lets the provider go on after SIGTERM: {told:?}");
}

/// Bound to `spec/features/app.feature` (`@APP-60`).
#[test]
fn a_backtest_starts_no_command_after_a_signal() -> Result<(), String> {
    for signal in ["TERM", "INT"] {
        let place = Place::new(&format!("backtest-{signal}")).map_err(|err| err.to_string())?;
        let [repo, log, scratch] =
            ["work", "signals.jsonl", "scratch"].map(|name| place.text(name));
        let fix = "a".repeat(40);
        let args = ["babl-f", "backtest", "--fix", &fix, "--candidate", "clippy::unwrap_used"];
        let places = ["--repo", &repo, "--signal-log", &log, "--scratch-dir", &scratch];
        let outcome = run_around_a_signal(&place, signal, &[args, places].concat())?;
        let started = outcome.told.iter().filter(|line| line.starts_with("started")).count();
        assert_eq!(
            outcome.told,
            vec!["started git"],
            "sym goes on after SIG{signal}: {:?}",
            outcome.told
        );
        assert_eq!(started, 1, "sym goes on after SIG{signal}: {:?}", outcome.told);
        assert_eq!(
            outcome.alive_pids,
            Vec::<String>::new(),
            "backtest child process group survived SIG{signal}: {:?}",
            outcome.alive_pids
        );
        assert_eq!(
            outcome.exit,
            ProcessExit::Exited(ExitCode::from(130)),
            "backtest did not exit 130 on SIG{signal}"
        );
        assert!(!Path::new(&log).exists(), "backtest wrote to signal log after SIG{signal}");
    }
    Ok(())
}

/// Stand-in `git` that completes fast setup and cleanup subcommands immediately while logging each
/// subcommand so a signal arriving during `cargo` can verify that cleanup still runs.
const FAST_GIT: &str = r#"#!/bin/sh
dir="${0%/bin/*}"
echo "git $*" >> "$dir/git-ops"
case "$*" in
  *"rev-parse --verify"*)
    echo bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb
    exit 0
    ;;
  *"worktree add --detach"*)
    # Second-to-last argument is the detached worktree path.
    prev=""
    for arg in "$@"; do
      wt="$prev"
      prev="$arg"
    done
    mkdir -p "$wt"
    exit 0
    ;;
  *"worktree remove --force"*|*"worktree prune"*)
    exit 0
    ;;
esac
exit 0
"#;

/// Bound to `spec/features/app.feature` (`@APP-60`).
#[test]
fn a_backtest_still_cleans_up_worktree_after_a_signal() -> Result<(), String> {
    let place = Place::new("backtest-cleanup").map_err(|err| err.to_string())?;
    let git_path = place.0.join("bin/git");
    fs::write(&git_path, FAST_GIT).map_err(|err| format!("write fast git: {err}"))?;
    fs::set_permissions(&git_path, fs::Permissions::from_mode(0o755))
        .map_err(|err| format!("chmod fast git: {err}"))?;
    let [repo, log, scratch] = ["work", "signals.jsonl", "scratch"].map(|name| place.text(name));
    let fix = "a".repeat(40);
    let args = ["babl-f", "backtest", "--fix", &fix, "--candidate", "clippy::unwrap_used"];
    let places = ["--repo", &repo, "--signal-log", &log, "--scratch-dir", &scratch];
    let outcome = run_around_a_signal(&place, "TERM", &[args, places].concat())?;
    assert_eq!(
        outcome.told,
        vec!["started cargo"],
        "backtest let cargo keep running: {:?}",
        outcome.told
    );
    assert_eq!(
        outcome.alive_pids,
        Vec::<String>::new(),
        "backtest cargo process group survived SIGTERM: {:?}",
        outcome.alive_pids
    );
    assert_eq!(outcome.exit, ProcessExit::Exited(ExitCode::from(130)), "backtest did not exit 130");
    assert!(!Path::new(&log).exists(), "backtest wrote to signal log after SIGTERM");

    let git_ops = fs::read_to_string(Path::new(&place.text("git-ops")))
        .map_err(|err| format!("read git-ops: {err}"))?;
    let add_count = git_ops.lines().filter(|line| line.contains("worktree add --detach")).count();
    let remove_count =
        git_ops.lines().filter(|line| line.contains("worktree remove --force --force")).count();
    let prune_count = git_ops.lines().filter(|line| line.contains("worktree prune")).count();
    assert_eq!(add_count, 1, "post-fix worktree started after SIGTERM:\n{git_ops}");
    assert_eq!(remove_count, 1, "cleanup worktree remove did not run:\n{git_ops}");
    assert_eq!(prune_count, 1, "cleanup worktree prune did not run:\n{git_ops}");

    let remaining_scratch: Vec<String> = fs::read_dir(&scratch)
        .map_err(|err| format!("read scratch dir: {err}"))?
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    assert!(
        remaining_scratch.is_empty(),
        "backtest left scratch entries behind after SIGTERM: {remaining_scratch:?}"
    );
    Ok(())
}

/// Minimal valid `babl-f.pack.yaml` so `sym review` reaches its `git` calls cleanly.
const REVIEW_PACK_YAML: &str = r#"schema_version: 1
pack_id: signal-test-pack
version: "2026-12-v1"
authority_order:
  - explicit_owner_intent_and_preferences
hard_constraints:
  - id: no-unsafe
    rule: "Forbid `unsafe` code."
    detector: rust-hygiene
stratified_rubrics:
  L4:
    label: "L4 Governance"
    files:
      - rubrics/l4.md
  L3:
    label: "L3 Architecture"
    files:
      - rubrics/l3.md
  L2:
    label: "L2 Contracts"
    files:
      - rubrics/l2.md
  L1:
    label: "L1 Execution"
    files:
      - rubrics/l1.md
detectors:
  - id: lint
    stratum: L1
    tier: fast
    command: cargo xtask lint
    exit_semantics: fail-closed
cross_review:
  mode: read-only
  isolation: revision-pinned-range
  disallowed_actions:
    - edit-files
  reviewers:
    - id: reviewer
      target_strata: [L1]
      focus:
        - signal-handling
"#;

/// Bound to `spec/features/app.feature` (`@APP-60`).
#[test]
fn review_response_to_sigterm() -> Result<(), String> {
    for signal in ["TERM", "INT"] {
        let place = Place::new(&format!("review-{signal}")).map_err(|err| err.to_string())?;
        let pack = place.0.join("pack");
        let rubrics = pack.join("rubrics");
        fs::create_dir_all(&rubrics).map_err(|err| format!("rubrics dir: {err}"))?;
        fs::write(pack.join("babl-f.pack.yaml"), REVIEW_PACK_YAML)
            .map_err(|err| format!("pack yaml: {err}"))?;
        for name in ["l1.md", "l2.md", "l3.md", "l4.md"] {
            fs::write(rubrics.join(name), "# Rubric\n")
                .map_err(|err| format!("rubric {name}: {err}"))?;
        }
        let prefs = place.text("prefs.md");
        fs::write(&prefs, "").map_err(|err| format!("prefs: {err}"))?;
        let log = place.text("signals.jsonl");
        let pack_str = pack.to_string_lossy().into_owned();
        let args = [
            "review",
            "--pack",
            &pack_str,
            "--stratum",
            "L1",
            "--rev",
            "HEAD~1..HEAD",
            "--preferences",
            &prefs,
            "--output-log",
            &log,
        ];
        let outcome = run_around_a_signal(&place, signal, &args)?;
        assert_eq!(
            outcome.told,
            vec!["started git"],
            "sym review kept running git after SIG{signal}: {:?}",
            outcome.told
        );
        assert_eq!(
            outcome.alive_pids,
            Vec::<String>::new(),
            "review child process group survived SIG{signal}: {:?}",
            outcome.alive_pids
        );
        assert_eq!(
            outcome.exit,
            ProcessExit::Exited(ExitCode::from(130)),
            "review did not exit 130 on SIG{signal}"
        );
        assert!(!Path::new(&log).exists(), "review wrote to signal log after SIG{signal}");
    }
    Ok(())
}
