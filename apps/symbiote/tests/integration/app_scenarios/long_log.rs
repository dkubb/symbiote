//! The real `sym` with a provider that writes a long log before its answer.

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::PathBuf;

use symbiote_adapter_cli::{
    CommandArgs, CommandSpec, CommandStdin, ProcessExit, ProcessRunner as _, ProgramName,
    StdProcessRunner,
};
use symbiote_runtime::SystemClock;

const PLAN: &str = "tasks:\n- id: T-A\n  title: Alpha\n  status: pending\n";

/// Stands in for `codex`. It logs the output of as many commands as the file `lines` says, 1,000
/// bytes each, and then gives its answer.
const CODEX: &str = r#"#!/bin/sh
cat > /dev/null
awk -v lines="$(cat "${0%/bin/*}/lines")" 'BEGIN {
    text = sprintf("%1000s", "")
    for (i = 0; i < lines; i++)
        print "{\"type\":\"item.completed\",\"item\":{\"type\":\"command_execution\",\"aggregated_output\":\"" text "\"}}"
}'
cat << 'END'
{"type":"item.completed","item":{"type":"agent_message","text":"{\"outcome\":1,\"context_delta\":[\"done\"]}"}}
{"type":"turn.completed"}
END
"#;

/// Only the stand-in and the tools of the system are on the path.
const SCRIPT: &str = r#"
cd "$1" || exit 1
PATH="$1/bin:/usr/bin:/bin" "$2" run-plan plan.yaml --provider codex --state-dir state > out 2>&1
"#;

struct Place(PathBuf);

impl Drop for Place {
    fn drop(&mut self) {
        drop(fs::remove_dir_all(&self.0));
    }
}

/// Whether a plan of one task ends well if its provider logs `lines` lines, and what `sym` said.
fn ends_well(lines: usize) -> Result<(bool, String), String> {
    let name = format!("sym-long-log-{lines}-{}", std::process::id());
    let place = Place(std::env::temp_dir().join(name));
    let failed = |error: std::io::Error| error.to_string();
    let codex = place.0.join("bin/codex");
    fs::create_dir_all(place.0.join("bin")).map_err(failed)?;
    fs::write(&codex, CODEX).map_err(failed)?;
    fs::set_permissions(&codex, fs::Permissions::from_mode(0o755)).map_err(failed)?;
    fs::write(place.0.join("plan.yaml"), PLAN).map_err(failed)?;
    fs::write(place.0.join("lines"), lines.to_string()).map_err(failed)?;
    let folder = place.0.to_string_lossy();
    let words = ["-c", SCRIPT, "sh", &folder, env!("CARGO_BIN_EXE_sym")].map(str::to_owned);
    let spec = CommandSpec {
        program: ProgramName::try_new("sh".to_owned()).map_err(|error| error.to_string())?,
        args: CommandArgs::try_new(words.to_vec()).map_err(|error| error.to_string())?,
        stdin: CommandStdin::empty(),
        working_dir: None,
    };
    let mut runner = StdProcessRunner::with_clock(SystemClock::new());
    let ran = runner.run(&spec).map_err(|error| format!("script: {error}"))?;
    let said = fs::read_to_string(place.0.join("out")).map_err(failed)?;
    Ok((ran.exit == ProcessExit::SUCCESS, said))
}

/// The limit for the output of a process is 4 MiB. A worker that builds and tests code logs more
/// than that in half an hour, but `sym` needs only the last message.
///
/// Known flaw: `T-BUG-LONG-WORKER-LOG-ENDS-TASK`. Remove `should_panic` with the fix.
#[test]
#[should_panic(expected = "a long log ends the task of a worker that did its work")]
fn a_long_log_of_a_worker_does_not_end_its_task() {
    let short = ends_well(1_000);
    assert!(matches!(short, Ok((true, _))), "setup: {short:?}");
    let long = ends_well(6_000);
    assert!(long.is_ok(), "setup: {long:?}");
    let ended_well = matches!(long, Ok((true, _)));
    assert!(ended_well, "a long log ends the task of a worker that did its work: {long:?}");
}
