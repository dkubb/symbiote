#![expect(
    clippy::disallowed_methods,
    reason = "tests exercise real OS clocks, threads, or subprocess fixtures"
)]

use core::time::Duration;
use std::collections::VecDeque;
use std::io;
use std::sync::{Arc, Mutex};

use proptest::prelude::*;
use symbiote_runtime::SystemClock;

use super::{
    Helpers, MOST_OUTPUT_BYTES, Reads, Waited, probe_helper_exit_code, read_all, wait_for_with,
    waited,
};
use crate::runner::output_reader::ReadyPipe;

struct HelperReadyPipeState {
    ready: VecDeque<io::Result<bool>>,
    reads: VecDeque<io::Result<Vec<u8>>>,
    fill_remaining: usize,
}

struct HelperReadyPipe(Arc<Mutex<HelperReadyPipeState>>);

impl io::Read for HelperReadyPipe {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let mut guard = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(next) = guard.reads.pop_front() {
            return match next {
                Ok(bytes) => {
                    let n = bytes.len().min(buf.len());
                    buf[..n].copy_from_slice(&bytes[..n]);
                    Ok(n)
                }
                Err(err) => Err(err),
            };
        }
        if guard.fill_remaining > 0 {
            let n = guard.fill_remaining.min(buf.len());
            buf[..n].fill(b'a');
            guard.fill_remaining -= n;
            return Ok(n);
        }
        Ok(0)
    }
}

impl ReadyPipe for HelperReadyPipe {
    fn is_ready(&self, _wait_ms: u8) -> io::Result<bool> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .ready
            .pop_front()
            .unwrap_or(Ok(true))
    }
}

mod helper_contracts {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(4))]

        #[test]
        fn bounded_helpers_enforce_timeout_output_cap_and_stuck_ceiling(exit_code in 0u8..=3) {
            let cmd = format!("exit {exit_code}");
            prop_assert_eq!(
                probe_helper_exit_code("/bin/sh", &["-c", &cmd], Duration::from_secs(2)).ok(),
                Some(Some(i32::from(exit_code)))
            );

            let sys_clock = SystemClock::new();
            let helpers_ok = Helpers {
                clock: sys_clock,
                answer_within: Duration::from_secs(5),
                most_stuck: 2,
                stuck: Mutex::new(Vec::new()),
            };
            let out = helpers_ok.ask("/bin/sh", &["-c", "printf hi"], Reads::Stdout);
            prop_assert!(out.is_ok());
            if let Ok(ans) = out {
                prop_assert!(ans.succeeded);
                prop_assert_eq!(ans.text, "hi");
            }
            let err_out = helpers_ok.ask("/bin/sh", &["-c", "printf er >&2"], Reads::Stderr);
            prop_assert!(err_out.is_ok());
            // Missing binary fails spawn and returns Err without adding a stuck child.
            prop_assert!(
                helpers_ok.ask("/nonexistent/symbiote-helper-bin", &[], Reads::Stdout).is_err()
            );
            // Stopping a helper child that already exited is a no-op and does not enqueue it.
            if let Ok(mut exited_child) =
                std::process::Command::new("/bin/sh").args(["-c", "exit 0"]).spawn()
            {
                drop(exited_child.wait());
                helpers_ok.stop(exited_child);
                prop_assert_eq!(helpers_ok.still_stuck(), 0);
            }

            let helpers_zero = Helpers {
                clock: sys_clock,
                answer_within: Duration::ZERO,
                most_stuck: 2,
                stuck: Mutex::new(Vec::new()),
            };
            prop_assert!(helpers_zero.ask("/bin/sh", &["-c", "sleep 1"], Reads::Stdout).is_err());
            // Re-checking still_stuck() after stop() exercises stuck.retain_mut!
            let _ = helpers_zero.still_stuck();

            let helpers_full = Helpers {
                clock: sys_clock,
                answer_within: Duration::from_secs(5),
                most_stuck: 0,
                stuck: Mutex::new(Vec::new()),
            };
            prop_assert!(helpers_full.ask("/bin/sh", &["-c", "exit 0"], Reads::Stdout).is_err());

            prop_assert_eq!(waited(Ok(None)), Waited::Runs);
            prop_assert_eq!(
                waited(Err(io::Error::from_raw_os_error(nix::errno::Errno::ECHILD as i32))),
                Waited::Ended
            );
            prop_assert_eq!(waited(Err(io::Error::other("x"))), Waited::Unknown);

            let ra_ok = HelperReadyPipe(Arc::new(Mutex::new(HelperReadyPipeState {
                ready: VecDeque::from([
                    Ok(false),
                    Err(io::Error::new(io::ErrorKind::Interrupted, "i")),
                    Ok(true),
                    Ok(true),
                ]),
                reads: VecDeque::from([Ok(b"ok".to_vec()), Ok(Vec::new())]),
                fill_remaining: 0,
            })));
            let ra_res = read_all(ra_ok, &|| Ok(())).ok();
            prop_assert_eq!(ra_res.as_deref(), Some("ok"));

            let ra_over = read_all(
                HelperReadyPipe(Arc::new(Mutex::new(HelperReadyPipeState {
                    ready: VecDeque::new(),
                    reads: VecDeque::new(),
                    fill_remaining: MOST_OUTPUT_BYTES + 16,
                }))),
                &|| Ok(()),
            );
            prop_assert!(ra_over.is_err());

            let ra_err = HelperReadyPipe(Arc::new(Mutex::new(HelperReadyPipeState {
                ready: VecDeque::from([Err(io::Error::other("boom"))]),
                reads: VecDeque::new(),
                fill_remaining: 0,
            })));
            prop_assert!(read_all(ra_err, &|| Ok(())).is_err());

            let ra_to = HelperReadyPipe(Arc::new(Mutex::new(HelperReadyPipeState {
                ready: VecDeque::new(),
                reads: VecDeque::new(),
                fill_remaining: 0,
            })));
            prop_assert!(read_all(ra_to, &|| Err(io::Error::new(io::ErrorKind::TimedOut, "to"))).is_err());

            let mut wait_calls = 0usize;
            let wf_err = wait_for_with(
                &mut || {
                    wait_calls += 1;
                    if wait_calls == 1 { Ok(None) } else { Err(io::Error::other("e")) }
                },
                &sys_clock,
                &|| Ok(()),
            );
            prop_assert!(wf_err.is_err());
            let wf_to = wait_for_with(
                &mut || Ok(None),
                &sys_clock,
                &|| Err(io::Error::new(io::ErrorKind::TimedOut, "to")),
            );
            prop_assert!(wf_to.is_err());
        }
    }
}
