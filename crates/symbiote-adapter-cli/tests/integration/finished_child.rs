//! A real child process that ended by itself keeps its output when it is killed later.

#![forbid(unsafe_code)]
#![expect(
    clippy::disallowed_methods,
    reason = "tests exercise real OS clocks, threads, or subprocess fixtures"
)]

use core::str::FromStr as _;
use std::time::{Duration, Instant};

use symbiote_adapter_cli::{
    CommandArgs, CommandSpec, CommandStdin, ExitCode, ProcessExit, ProcessSpawner as _,
    ProgramName, SpawnedProcess as _, StdProcessRunner,
};

use self::real_child::{Child, LIMIT, PROVES_NOTHING_AFTER};

#[path = "real_child.rs"]
mod real_child;

/// The exit and the output of a child, if they count.
type Counted = Option<(ProcessExit, String)>;

/// Run `script`, kill it once `is_ready`, and return what counts of it.
///
/// `check` looks at its descendant after the kill.
///
/// The script writes its process id to `$1`, and that of a descendant to `$2`. `$3` is a `sleep`.
fn output_after_kill(
    script: &str,
    is_ready: impl Fn(&Child, &mut Child) -> bool,
    check: impl FnOnce(&Child),
) -> Option<Counted> {
    let (mut leader, mut descendant) = (Child::new()?, Child::new()?);
    let mut args = vec!["-c".to_owned(), script.to_owned(), "sh".to_owned()];
    args.push(leader.pid_file().to_str()?.to_owned());
    args.push(descendant.pid_file().to_str()?.to_owned());
    args.push(descendant.sleep().to_str()?.to_owned());
    let spec = CommandSpec {
        program: ProgramName::from_str("/bin/sh").ok()?,
        args: CommandArgs::try_new(args).ok()?,
        stdin: CommandStdin::empty(),
        working_dir: None,
    };
    let spawned = Instant::now();
    let mut handle = StdProcessRunner::new().spawn(&spec).ok()?;
    assert!(leader.wait_for_pid());
    let started = Instant::now();
    while !is_ready(&leader, &mut descendant) {
        assert!(started.elapsed() < LIMIT, "the child is in state {:?}", leader.state());
        std::thread::sleep(Duration::from_millis(1));
    }
    while let Err(error) = handle.kill() {
        assert!(started.elapsed() < LIMIT, "not killed: {error}");
        std::thread::sleep(Duration::from_millis(1));
    }
    let output = handle.poll_stop_status().into_output();
    assert!(leader.is_gone());
    check(&descendant);
    assert!(spawned.elapsed() < PROVES_NOTHING_AFTER);
    Some(output.map(|output| (output.exit, output.stdout)))
}

fn has_ended(child: &Child) -> bool {
    child.state().is_some_and(|state| state.starts_with('Z'))
}

#[test]
fn child_that_ended_before_the_kill_keeps_its_exit_and_output() {
    for (script, exit) in [
        ("echo $$ > \"$1\"; printf done", Some(ProcessExit::SUCCESS)),
        (
            "echo $$ > \"$1\"; printf done; exit 3",
            Some(ProcessExit::Exited(ExitCode::const_new::<3>())),
        ),
        // Ended by a signal that is not from its handle.
        ("echo $$ > \"$1\"; printf done; kill -KILL $$", Some(ProcessExit::Signaled)),
    ] {
        let output = output_after_kill(script, |leader, _| has_ended(leader), |_| {});
        assert_eq!(output, Some(exit.map(|exit| (exit, "done".to_owned()))));
    }
}

#[test]
fn child_that_runs_at_the_kill_has_no_output() {
    let script = "printf done; echo $$ > \"$1\"; exec \"$3\" 60";
    let output = output_after_kill(script, |_, _| true, |_| {});
    assert_eq!(output, Some(None));
}

#[test]
fn child_that_ended_keeps_its_output_and_its_descendant_is_killed() {
    let script = "\"$3\" 60 & echo $! > \"$2\"; printf done; echo $$ > \"$1\"";
    let checked = output_after_kill(
        script,
        |leader, descendant| has_ended(leader) && descendant.wait_for_pid() && descendant.sleeps(),
        // It stays as a zombie until its new parent asks for its exit.
        |descendant| assert!(descendant.is_gone() || has_ended(descendant)),
    );
    assert_eq!(checked, Some(Some((ProcessExit::SUCCESS, "done".to_owned()))));
}
