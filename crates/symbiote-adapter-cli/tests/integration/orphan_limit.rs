//! While too many runs can't be confirmed as stopped, no new one is started.
//!
//! In a file of its own, because the pool of orphans is one per process.

#![forbid(unsafe_code)]
#![expect(
    clippy::disallowed_methods,
    reason = "tests exercise real OS clocks, threads, or subprocess fixtures"
)]

use core::str::FromStr as _;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::io;
use std::sync::Arc;
use std::time::{Duration, Instant};

use symbiote_adapter_cli::{
    ChildEnvPolicy, ChildOutputStream, ChildStdinStream, CommandArgs, CommandSpec, CommandStdin,
    FailedTries, Orphan, OsManagedChild, ProcessControlPort, ProcessError, ProcessRunner as _,
    ProcessSpawner as _, ProgramName, StdProcessRunner, adopt_orphan,
};
use symbiote_runtime::SystemClock;

const HARD_LIMIT: usize = 2_048;
const LIMIT: Duration = Duration::from_secs(60);

/// Runs until the test lets it end.
struct Runs(Arc<AtomicBool>);

impl Orphan for Runs {
    fn try_confirm_stopped(&mut self, _: FailedTries) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

/// Counts what it is asked to start, and starts nothing.
struct Counts(Arc<AtomicUsize>);

impl ProcessControlPort for Counts {
    type Child = OsManagedChild;

    fn spawn_child(&mut self, _: &CommandSpec, _: &ChildEnvPolicy) -> io::Result<OsManagedChild> {
        let _ = self.0.fetch_add(1, Ordering::AcqRel);
        Err(io::Error::other("no child"))
    }

    fn start_stdin(
        &mut self,
        _: &mut OsManagedChild,
        _: &CommandStdin,
    ) -> io::Result<Option<ChildStdinStream>> {
        Ok(None)
    }

    fn start_stdout(&mut self, _: &mut OsManagedChild) -> io::Result<Option<ChildOutputStream>> {
        Ok(None)
    }

    fn start_stderr(&mut self, _: &mut OsManagedChild) -> io::Result<Option<ChildOutputStream>> {
        Ok(None)
    }
}

#[test]
fn runs_are_refused_at_the_limit_and_start_again_after_orphans_have_ended() {
    let checked = (|| -> Option<()> {
        let spec = CommandSpec {
            program: ProgramName::from_str("cli").ok()?,
            args: CommandArgs::empty(),
            stdin: CommandStdin::empty(),
            working_dir: None,
        };
        let asked = Arc::new(AtomicUsize::new(0));
        let control = Counts(Arc::clone(&asked));
        let mut runner = StdProcessRunner::with_clock_and_control(SystemClock::new(), control);
        let may_end = Arc::new(AtomicBool::new(false));
        for _ in 1..HARD_LIMIT {
            adopt_orphan(Box::new(Runs(Arc::clone(&may_end))));
        }
        assert!(matches!(runner.run(&spec), Err(ProcessError::SpawnFailed { .. })));
        assert_eq!(asked.load(Ordering::Acquire), 1);

        adopt_orphan(Box::new(Runs(Arc::clone(&may_end))));
        assert_eq!(runner.run(&spec), Err(ProcessError::TooManyOrphans));
        assert_eq!(runner.spawn(&spec).err(), Some(ProcessError::TooManyOrphans));
        assert_eq!(asked.load(Ordering::Acquire), 1);

        may_end.store(true, Ordering::Release);
        let since = Instant::now();
        while runner.run(&spec) == Err(ProcessError::TooManyOrphans) {
            assert!(since.elapsed() < LIMIT, "runs are still refused");
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(asked.load(Ordering::Acquire), 2);
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

mod proptests {
    use proptest::prelude::*;

    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(1))]

        #[test]
        fn runner_refuses_new_runs_while_orphan_pool_is_at_hard_limit(tag in "[a-z]{1,6}") {
            let Ok(program) = ProgramName::from_str(&tag) else {
                return Err(TestCaseError::fail("lowercase program name must validate"));
            };
            let spec = CommandSpec {
                program,
                args: CommandArgs::empty(),
                stdin: CommandStdin::empty(),
                working_dir: None,
            };
            let asked = Arc::new(AtomicUsize::new(0));
            let control = Counts(Arc::clone(&asked));
            let mut runner = StdProcessRunner::with_clock_and_control(SystemClock::new(), control);
            let may_end = Arc::new(AtomicBool::new(false));
            for _ in 0..HARD_LIMIT {
                adopt_orphan(Box::new(Runs(Arc::clone(&may_end))));
            }
            prop_assert_eq!(runner.run(&spec), Err(ProcessError::TooManyOrphans));
            prop_assert_eq!(runner.spawn(&spec).err(), Some(ProcessError::TooManyOrphans));
            prop_assert_eq!(asked.load(Ordering::Acquire), 0);

            may_end.store(true, Ordering::Release);
            let since = Instant::now();
            while runner.run(&spec) == Err(ProcessError::TooManyOrphans) {
                prop_assert!(since.elapsed() < LIMIT, "runs remained refused past drain limit");
                std::thread::sleep(Duration::from_millis(1));
            }
            prop_assert_eq!(asked.load(Ordering::Acquire), 1);
        }
    }
}
