//! A result isn't lost when a panic after it carries something that panics too.

#![forbid(unsafe_code)]
#![expect(
    clippy::disallowed_methods,
    reason = "tests exercise real OS clocks, threads, or subprocess fixtures"
)]

use core::str::FromStr as _;
use std::panic::resume_unwind;
use std::thread::ThreadId;
use std::time::{Duration, Instant};

use symbiote_adapter_cli::{
    CommandArgs, CommandSpec, CommandStdin, ProcessError, ProcessExit, ProcessOutput,
    ProcessRunner, ProcessSpawner as _, ProgramName, SpawnedProcess as _, ThreadedProcessSpawner,
};

const LIMIT: Duration = Duration::from_secs(10);

/// Panics when it is dropped, also as what another panic carries.
struct PanicsWhenDropped;

impl Drop for PanicsWhenDropped {
    fn drop(&mut self) {
        resume_unwind(Box::new("planted panic of a payload"));
    }
}

/// Gives an answer. In the thread of the call its destructor then panics with such a payload.
#[derive(Clone)]
struct PanicsAfterItsOutput(ThreadId);

impl Drop for PanicsAfterItsOutput {
    fn drop(&mut self) {
        if std::thread::current().id() != self.0 {
            resume_unwind(Box::new(PanicsWhenDropped));
        }
    }
}

impl ProcessRunner for PanicsAfterItsOutput {
    fn run(&mut self, _: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
        Ok(ProcessOutput::new(ProcessExit::SUCCESS, "answer", ""))
    }
}

fn spec() -> Option<CommandSpec> {
    Some(CommandSpec {
        program: ProgramName::from_str("cli").ok()?,
        args: CommandArgs::empty(),
        stdin: CommandStdin::empty(),
        working_dir: None,
    })
}

#[test]
fn output_is_given_though_the_payload_of_a_later_panic_panics() {
    let checked = (|| -> Option<()> {
        let runner = PanicsAfterItsOutput(std::thread::current().id());
        let mut handle = ThreadedProcessSpawner::new(runner).spawn(&spec()?).ok()?;
        let started = Instant::now();
        let output = loop {
            assert!(started.elapsed() < LIMIT, "the run never ends for its handle");
            match handle.try_wait() {
                Ok(Some(output)) => break output,
                polled => assert_eq!(polled, Ok(None)),
            }
            std::thread::sleep(Duration::from_millis(1));
        };
        assert_eq!(output.stdout, "answer");
        Some(())
    })();
    assert_eq!(checked, Some(()));
}
