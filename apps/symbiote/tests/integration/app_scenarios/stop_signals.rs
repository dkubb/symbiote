//! The real `sym`, told to stop by a signal while a command of it runs.

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

use symbiote_adapter_cli::{
    CommandArgs, CommandSpec, CommandStdin, ProcessRunner as _, ProgramName, StdProcessRunner,
};
use symbiote_runtime::SystemClock;

/// Stands in for each program that `sym` starts. It writes a line when it starts, and one when it
/// ends by itself, which it does when the file `go` is there.
const TOOL: &str = r#"#!/bin/sh
dir="${0%/bin/*}"
echo "started ${0##*/}" >> "$dir/told"
i=0
while [ ! -e "$dir/go" ] && [ "$i" -lt 600 ]; do sleep 0.1; i=$((i + 1)); done
echo "ended ${0##*/}" >> "$dir/told"
echo bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb
"#;

/// Sends the signal while the first program runs, gives `sym` some time to end, and then lets the
/// program end. Only the stand-ins and the tools of the system are on the path.
const SCRIPT: &str = r#"
place="$1"
sym="$2"
shift 2
cd "$place/work" || exit 1
PATH="$place/bin:/usr/bin:/bin" "$sym" "$@" > "$place/out" 2>&1 &
sym=$!
i=0
while [ ! -s "$place/told" ] && [ "$i" -lt 600 ]; do sleep 0.1; i=$((i + 1)); done
kill -TERM "$sym"
i=0
while kill -0 "$sym" 2> /dev/null && [ "$i" -lt 30 ]; do sleep 0.1; i=$((i + 1)); done
: > "$place/go"
wait "$sym"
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

/// What the programs told that `sym` started, when the signal came during the first one.
fn told_around_a_signal(place: &Place, args: &[&str]) -> Result<Vec<String>, String> {
    let bin = env!("CARGO_BIN_EXE_sym");
    let mut words = ["-c", SCRIPT, "sh"].map(str::to_owned).to_vec();
    words.extend([place.0.to_string_lossy().into_owned(), bin.to_owned()]);
    words.extend(args.iter().map(|arg| (*arg).to_owned()));
    let spec = CommandSpec {
        program: ProgramName::try_new("sh".to_owned()).map_err(|err| err.to_string())?,
        args: CommandArgs::try_new(words).map_err(|err| err.to_string())?,
        stdin: CommandStdin::empty(),
        working_dir: None,
    };
    let mut runner = StdProcessRunner::with_clock(SystemClock::new());
    let _ended = runner.run(&spec).map_err(|err| format!("script: {err}"))?;
    let told = fs::read_to_string(Path::new(&place.text("told")));
    Ok(told.map_err(|err| format!("told: {err}"))?.lines().map(str::to_owned).collect())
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

/// Known flaw: `T-BUG-SIGNALS-DO-NOT-STOP-COMMANDS`. Remove `should_panic` with the fix.
#[test]
#[should_panic(expected = "sym goes on after SIGTERM")]
fn a_backtest_starts_no_command_after_a_signal() {
    let told = Place::new("backtest").map_err(|err| err.to_string()).and_then(|place| {
        let [repo, log, scratch] =
            ["work", "signals.jsonl", "scratch"].map(|name| place.text(name));
        let fix = "a".repeat(40);
        let args = ["babl-f", "backtest", "--fix", &fix, "--candidate", "clippy::unwrap_used"];
        let places = ["--repo", &repo, "--signal-log", &log, "--scratch-dir", &scratch];
        told_around_a_signal(&place, &[args, places].concat())
    });
    assert!(told.is_ok(), "{told:?}");
    let told = told.unwrap_or_default();
    let started = told.iter().filter(|line| line.starts_with("started")).count();
    assert!(started > 0, "sym started no command");
    assert_eq!(started, 1, "sym goes on after SIGTERM: {told:?}");
}
