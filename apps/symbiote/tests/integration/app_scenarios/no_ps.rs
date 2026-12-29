//! The real `sym` on a system that does not let it start `/bin/ps`.

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::PathBuf;

use symbiote_adapter_cli::{
    CliTimeoutSecs, CommandArgs, CommandSpec, CommandStdin, ProcessError, ProcessExit,
    ProcessRunner as _, ProgramName, StdProcessRunner,
};
use symbiote_runtime::SystemClock;

const PLAN: &str = "tasks:\n- id: T-A\n  title: Alpha\n  status: pending\n";

/// Stands in for `codex`. It ends by itself with a good answer.
const CODEX: &str = r#"#!/bin/sh
cat > /dev/null
cat << 'END'
{"type":"item.completed","item":{"type":"agent_message","text":"{\"outcome\":1,\"context_delta\":[\"done\"]}"}}
{"type":"turn.completed"}
END
"#;

/// macOS starts no program with the rights of another user, such as `ps`, in a sandbox, also if
/// the sandbox allows everything. A sandbox inside a sandbox fails, but there `ps` fails already.
const SCRIPT: &str = r#"
cd "$1" || exit 1
PATH="$1/bin:/usr/bin:/bin"
sym=$2
set -- run-plan plan.yaml --provider codex --state-dir state
if [ -n "$BOX" ] && /bin/ps -p $$ > /dev/null 2>&1; then
    exec /usr/bin/sandbox-exec -p '(version 1)(allow default)' "$sym" "$@" > out 2>&1
fi
exec "$sym" "$@" > out 2>&1
"#;

struct Place(PathBuf);

impl Drop for Place {
    fn drop(&mut self) {
        drop(fs::remove_dir_all(&self.0));
    }
}

/// Whether a plan of one short task ends well within 30 seconds.
fn ends_well(sandbox: bool) -> Result<bool, String> {
    let name = format!("sym-no-ps-{sandbox}-{}", std::process::id());
    let place = Place(std::env::temp_dir().join(name));
    let failed = |error: std::io::Error| error.to_string();
    let codex = place.0.join("bin/codex");
    fs::create_dir_all(place.0.join("bin")).map_err(failed)?;
    fs::write(&codex, CODEX).map_err(failed)?;
    fs::set_permissions(&codex, fs::Permissions::from_mode(0o755)).map_err(failed)?;
    fs::write(place.0.join("plan.yaml"), PLAN).map_err(failed)?;
    let folder = place.0.to_string_lossy();
    let script = format!("BOX={}{SCRIPT}", if sandbox { "yes" } else { "" });
    let words = ["-c", &script, "sh", &folder, env!("CARGO_BIN_EXE_sym")].map(str::to_owned);
    let spec = CommandSpec {
        program: ProgramName::try_new("sh".to_owned()).map_err(|error| error.to_string())?,
        args: CommandArgs::try_new(words.to_vec()).map_err(|error| error.to_string())?,
        stdin: CommandStdin::empty(),
        working_dir: None,
    };
    let limit = CliTimeoutSecs::const_new::<30>();
    let mut runner = StdProcessRunner::with_clock_and_timeout(SystemClock::new(), limit);
    match runner.run(&spec) {
        Ok(ran) => Ok(ran.exit == ProcessExit::SUCCESS),
        Err(ProcessError::TimedOut { .. }) => Ok(false),
        Err(error) => Err(format!("script: {error}")),
    }
}

/// Known flaw: `T-BUG-ANSWER-IS-HELD-WITHOUT-PS`. Remove `should_panic` with the fix.
#[test]
#[should_panic(expected = "sym does not take the answer of a worker that ended by itself")]
fn an_answer_is_taken_without_ps() {
    let open = ends_well(false);
    if !matches!(open, Ok(true)) {
        return;
    }
    let boxed = ends_well(true);
    if boxed.is_err() {
        return;
    }
    assert!(
        matches!(boxed, Ok(true)),
        "sym does not take the answer of a worker that ended by itself"
    );
}
