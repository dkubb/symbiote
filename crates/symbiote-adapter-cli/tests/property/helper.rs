#![expect(
    clippy::disallowed_methods,
    reason = "tests exercise real OS clocks, threads, or subprocess fixtures"
)]

use core::str::FromStr;
use core::time::Duration;
use std::collections::VecDeque;
use std::io;
use std::sync::{Arc, Mutex};

use proptest::prelude::*;
use symbiote_runtime::{ManualClock, SystemClock};
use verin::ClosedSet as _;

use super::{
    Helpers, MOST_OUTPUT_BYTES, ProbeHelperError, Reads, TypedHelperError, Waited,
    probe_helper_exit_code, read_all, spawn_helper_with_pipe, wait_for_with, waited,
};
use crate::runner::output_reader::ReadyPipe;
use crate::runner::{CommandArgs, ProgramName};

fn program(raw: &str) -> ProgramName {
    ProgramName::from_str(raw).expect("valid test program name")
}

fn sh_args(script: &str) -> CommandArgs {
    CommandArgs::from_array(["-c".to_owned(), script.to_owned()]).expect("valid sh args")
}

fn timed_out_error() -> TypedHelperError {
    TypedHelperError { kind: ProbeHelperError::TimedOut, io: io::ErrorKind::TimedOut.into() }
}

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

mod ask {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(4))]

        #[test]
        fn bounded_helpers_enforce_timeout_output_cap_and_stuck_ceiling(exit_code in 0u8..=3) {
            let cmd = format!("exit {exit_code}");
            let empty = CommandArgs::empty();
            prop_assert_eq!(
                probe_helper_exit_code(&ProgramName::POSIX_SHELL, &sh_args(&cmd), Duration::from_secs(2)).ok(),
                Some(Some(i32::from(exit_code)))
            );

            let sys_clock = SystemClock::new();
            let helpers_ok = Helpers {
                clock: sys_clock,
                answer_within: Duration::from_secs(5),
                most_stuck: 2,
                stuck: Mutex::new(Vec::new()),
            };
            let out = helpers_ok.ask(&ProgramName::POSIX_SHELL, &sh_args("printf hi"), Reads::Stdout);
            prop_assert!(out.is_ok());
            if let Ok(ans) = out {
                prop_assert!(ans.succeeded);
                prop_assert_eq!(ans.text, "hi");
            }
            let err_out =
                helpers_ok.ask(&ProgramName::POSIX_SHELL, &sh_args("printf er >&2"), Reads::Stderr);
            prop_assert!(err_out.is_ok());
            // Missing binary fails spawn and returns Err without adding a stuck child.
            prop_assert!(
                helpers_ok
                    .ask(&program("/nonexistent/symbiote-helper-bin"), &empty, Reads::Stdout)
                    .is_err()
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
            prop_assert!(
                helpers_zero.ask(&ProgramName::POSIX_SHELL, &sh_args("sleep 1"), Reads::Stdout).is_err()
            );
            // Re-checking still_stuck() after stop() exercises stuck.retain_mut!
            let _ = helpers_zero.still_stuck();

            let helpers_full = Helpers {
                clock: sys_clock,
                answer_within: Duration::from_secs(5),
                most_stuck: 0,
                stuck: Mutex::new(Vec::new()),
            };
            prop_assert!(
                helpers_full.ask(&ProgramName::POSIX_SHELL, &sh_args("exit 0"), Reads::Stdout).is_err()
            );
            let full_phrase = helpers_full.ask_with_timeout_typed(
                &program("/tmp/wrote too much/ps"),
                &empty,
                Reads::Stdout,
                Duration::from_secs(5),
            );
            prop_assert_eq!(
                full_phrase.err().map(|err| err.kind),
                Some(ProbeHelperError::HelperLimitExceeded)
            );
            let pipe_err = spawn_helper_with_pipe(
                Err(io::Error::other("emfile")),
                &program("/no/such/helper"),
                &empty,
                Reads::Stdout,
            );
            prop_assert_eq!(pipe_err.err().map(|err| err.kind), Some(ProbeHelperError::IoFailed));

            let manual_zero = Helpers {
                clock: ManualClock::new(),
                answer_within: Duration::ZERO,
                most_stuck: 2,
                stuck: Mutex::new(Vec::new()),
            };
            let manual_zero_res = manual_zero.ask_with_timeout_typed(
                &ProgramName::POSIX_SHELL,
                &sh_args("exit 0"),
                Reads::Stdout,
                Duration::ZERO,
            );
            prop_assert_eq!(
                manual_zero_res.err().map(|err| err.kind),
                Some(ProbeHelperError::TimedOut)
            );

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
            prop_assert_eq!(
                ra_over.err().map(|err| err.kind),
                Some(ProbeHelperError::OutputLimitExceeded)
            );

            let ra_err = HelperReadyPipe(Arc::new(Mutex::new(HelperReadyPipeState {
                ready: VecDeque::from([Err(io::Error::other("boom"))]),
                reads: VecDeque::new(),
                fill_remaining: 0,
            })));
            prop_assert_eq!(
                read_all(ra_err, &|| Ok(())).err().map(|err| err.kind),
                Some(ProbeHelperError::IoFailed)
            );

            let ra_to = HelperReadyPipe(Arc::new(Mutex::new(HelperReadyPipeState {
                ready: VecDeque::new(),
                reads: VecDeque::new(),
                fill_remaining: 0,
            })));
            prop_assert_eq!(
                read_all(ra_to, &|| Err(timed_out_error())).err().map(|err| err.kind),
                Some(ProbeHelperError::TimedOut)
            );

            let mut wait_calls = 0usize;
            let wf_err = wait_for_with(
                &mut || {
                    wait_calls += 1;
                    if wait_calls == 1 { Ok(None) } else { Err(io::Error::other("e")) }
                },
                &sys_clock,
                &|| Ok(()),
            );
            prop_assert_eq!(wf_err.err().map(|err| err.kind), Some(ProbeHelperError::IoFailed));
            let wf_to = wait_for_with(&mut || Ok(None), &sys_clock, &|| Err(timed_out_error()));
            prop_assert_eq!(wf_to.err().map(|err| err.kind), Some(ProbeHelperError::TimedOut));
        }
    }
}

mod probe_helper_exit_code {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(4))]

        #[test]
        fn returns_exact_exit_code_and_rejects_missing_program(exit_code in 0u8..=3) {
            let cmd = format!("exit {exit_code}");
            prop_assert_eq!(
                probe_helper_exit_code(
                    &ProgramName::POSIX_SHELL,
                    &sh_args(&cmd),
                    Duration::from_secs(2),
                )
                .ok(),
                Some(Some(i32::from(exit_code)))
            );
            let missing = probe_helper_exit_code(
                &program("/no/such/helper"),
                &CommandArgs::empty(),
                Duration::from_secs(2),
            );
            prop_assert_eq!(missing.err().map(|err| err.kind()), Some(io::ErrorKind::NotFound));
            let bad_program = format!("/bin/sh\0{exit_code}");
            let bad_arg = format!("exit\0{exit_code}");
            prop_assert!(ProgramName::try_new(bad_program).is_err());
            prop_assert!(CommandArgs::from_array(["-c".to_owned(), bad_arg]).is_err());
        }
    }
}

mod probe_helper_stdout {
    use super::*;

    proptest! {
        #[test]
        fn closed_set_round_trips_wire_json_and_schema(idx in 0usize..ProbeHelperError::COUNT) {
            let variant = ProbeHelperError::members()[idx];
            prop_assert_eq!(variant.index(), idx);
            prop_assert_eq!(ProbeHelperError::parse(variant.as_str()), Ok(variant));
            prop_assert_eq!(ProbeHelperError::from_str(variant.as_str()), Ok(variant));
            prop_assert_eq!(variant.to_string(), variant.as_str());
            let err_ref: &dyn std::error::Error = &variant;
            prop_assert!(std::error::Error::source(err_ref).is_none());
            prop_assert_eq!(
                serde_json::to_string(&variant)
                    .ok()
                    .and_then(|s| serde_json::from_str::<ProbeHelperError>(&s).ok()),
                Some(variant)
            );
            prop_assert!(ProbeHelperError::parse("bad").is_err());
            prop_assert!(ProbeHelperError::from_str("bad").is_err());
            prop_assert!(serde_json::from_str::<ProbeHelperError>("\"bad\"").is_err());
            prop_assert!(serde_json::from_str::<ProbeHelperError>("123").is_err());
            prop_assert!(schemars::schema_for!(ProbeHelperError).as_object().is_some());
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(4))]

        #[test]
        fn returns_exact_exit_code_and_stdout_or_typed_error(exit_code in 0u8..=3) {
            let payload = format!("row-{exit_code}");
            let cmd = format!("printf '%s' '{payload}'; exit {exit_code}");
            let empty = CommandArgs::empty();
            let res = symbiote_adapter_cli::probe_helper_stdout(
                &ProgramName::POSIX_SHELL,
                &sh_args(&cmd),
                Duration::from_secs(2),
            );
            prop_assert_eq!(res, Ok((Some(i32::from(exit_code)), payload)));

            let missing = symbiote_adapter_cli::probe_helper_stdout(
                &program("/no/such/helper"),
                &empty,
                Duration::from_secs(2),
            );
            prop_assert_eq!(missing, Err(ProbeHelperError::SpawnFailed));

            let enotdir = symbiote_adapter_cli::probe_helper_stdout(
                &program("/bin/sh/not-a-dir"),
                &empty,
                Duration::from_secs(2),
            );
            prop_assert_eq!(enotdir, Err(ProbeHelperError::SpawnFailed));

            let phrase = symbiote_adapter_cli::probe_helper_stdout(
                &program("/no/such/wrote too much/ps"),
                &empty,
                Duration::from_secs(2),
            );
            prop_assert_eq!(phrase, Err(ProbeHelperError::SpawnFailed));

            let timed_out = symbiote_adapter_cli::probe_helper_stdout(
                &ProgramName::POSIX_SHELL,
                &sh_args("exit 0"),
                Duration::ZERO,
            );
            prop_assert_eq!(timed_out, Err(ProbeHelperError::TimedOut));
        }
    }
}
