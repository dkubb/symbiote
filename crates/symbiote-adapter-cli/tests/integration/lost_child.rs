//! A real child process must not outlive a handle whose clock panics.

#![forbid(unsafe_code)]
#![expect(
    clippy::disallowed_methods,
    reason = "tests exercise real OS clocks, threads, or subprocess fixtures"
)]

use core::str::FromStr as _;
use core::sync::atomic::{AtomicBool, Ordering};
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::sync::Arc;
use std::time::{Duration, Instant};

use symbiote_adapter_cli::{
    CommandArgs, CommandSpec, CommandStdin, ProcessSpawner as _, ProgramName, SpawnedProcess as _,
    StdProcessRunner,
};
use symbiote_runtime::{ClockPort, MonotonicInstant, SystemClock};

use self::real_child::{Child, LIMIT, PROVES_NOTHING_AFTER};

#[path = "real_child.rs"]
mod real_child;

/// Panics at each call once it is armed.
#[derive(Debug, Clone)]
struct ArmedClock {
    inner: SystemClock,
    armed: Arc<AtomicBool>,
}

impl ArmedClock {
    fn check(&self) {
        if self.armed.load(Ordering::Acquire) {
            resume_unwind(Box::new("planted clock panic"));
        }
    }
}

impl ClockPort for ArmedClock {
    fn now(&self) -> MonotonicInstant {
        self.check();
        self.inner.now()
    }

    fn sleep(&self, duration: Duration) {
        self.check();
        self.inner.sleep(duration);
    }
}

#[test]
fn child_is_gone_after_its_clock_panicked() {
    let checked = (|| -> Option<()> {
        let mut child = Child::new()?;
        let script = "echo $$ > \"$1\"; exec \"$2\" 60".to_owned();
        let pid_file = child.pid_file().to_str()?.to_owned();
        let sleep = child.sleep().to_str()?.to_owned();
        let spec = CommandSpec {
            program: ProgramName::from_str("/bin/sh").ok()?,
            args: CommandArgs::try_new(vec![
                "-c".to_owned(),
                script,
                "sh".to_owned(),
                pid_file,
                sleep,
            ])
            .ok()?,
            stdin: CommandStdin::empty(),
            working_dir: None,
        };
        let armed = Arc::new(AtomicBool::new(false));
        let clock = ArmedClock { inner: SystemClock::new(), armed: Arc::clone(&armed) };
        let spawned = Instant::now();
        let mut handle = StdProcessRunner::with_clock(clock).spawn(&spec).ok()?;
        assert!(child.wait_for_pid());
        while !child.sleeps() {
            assert!(spawned.elapsed() < LIMIT, "the child doesn't sleep");
        }

        // The next read of the clock is the first one inside `try_wait`.
        armed.store(true, Ordering::Release);
        let unwound = catch_unwind(AssertUnwindSafe(move || {
            let polled = handle.try_wait();
            drop(handle);
            polled
        }));
        assert!(unwound.is_err());

        let started = Instant::now();
        while !child.is_gone() && started.elapsed() < LIMIT {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(child.is_gone(), "the child still runs");
        assert!(spawned.elapsed() < PROVES_NOTHING_AFTER);
        Some(())
    })();
    assert_eq!(checked, Some(()));
}
