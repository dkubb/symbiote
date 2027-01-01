#![expect(
    clippy::disallowed_methods,
    reason = "tests exercise real OS clocks, threads, or subprocess fixtures"
)]

use core::str::FromStr;
use std::collections::BTreeSet;
use std::sync::{Arc, Barrier, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use symbiote_runtime::{ClockPort, ManualClock, MonotonicInstant, SystemClock};

use crate::env_policy::{ChildEnvPolicy, OperationalEnvVarName, SecretEnvVarName};

use super::{
    ChildOutputStream, ChildStdinStream, CliTimeoutSecs, CommandArgs, CommandSpec, CommandStdin,
    ConfirmedTermination, ContainmentTier, DEFAULT_CLI_TIMEOUT_SECS, ExitCode, FailedProcessExit,
    FakeProcessRunner, GroupKillOutcome, GroupProbeStatus, LeaderPollStatus, MAX_CLI_TIMEOUT_SECS,
    MAX_COMMAND_ARGS, MAX_COMMAND_STDIN_BYTES, MAX_POSIX_PID, MAX_PROCESS_OUTPUT_BYTES,
    ManagedChildPort, NonZeroExitCode, OsProcessControl, PosixPid, ProcStatPgid,
    ProcStatusZombieProbe, ProcessControlPort, ProcessError, ProcessExit, ProcessOutput,
    ProcessRunner, ProcessSpawner, ProcessStopStatus, ProgramName, SessionEscapeStatus,
    SpawnedProcess, StdProcessRunner, StdinDeliveryState, TerminationProofBasis,
    ThreadedProcessSpawner, WorkingDir,
};

/// More output than a pipe holds: 1 MiB, and one piece of 8 KiB that the reader has read but not
/// passed on, and one byte. When it comes after the time for the output was seen to be over, its
/// reader had time, and the output kept coming. The number is written here, not taken from the
/// code, so that a wrong limit there fails.
#[cfg(unix)]
fn more_than_a_pipe_holds() -> Vec<u8> {
    vec![b'.'; 1_056_769]
}

fn poll_until_done<H: SpawnedProcess>(
    handle: &mut H,
    timeout: Duration,
) -> Result<ProcessOutput, ProcessError> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(output) = handle.try_wait()? {
            return Ok(output);
        }
        if Instant::now() >= deadline {
            return Err(ProcessError::IoFailed("timed out waiting for spawned process".to_owned()));
        }
        thread::sleep(Duration::from_millis(5));
    }
}

fn sample_spec(program: &str, args: &[&str], stdin: &str) -> Option<CommandSpec> {
    let program = ProgramName::from_str(program).ok()?;
    let args = CommandArgs::try_new(args.iter().map(|s| (*s).to_owned()).collect()).ok()?;
    let stdin = CommandStdin::from_str(stdin).ok()?;
    Some(CommandSpec { program, args, stdin, working_dir: None })
}

fn reap_real_child(child: &mut crate::runner::OsManagedChild) {
    let clock = SystemClock::new();
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut last_err = None;
    while Instant::now() < deadline {
        match super::kill_and_reap(child, &clock) {
            Ok(()) => return,
            Err(err) => {
                last_err = Some(err);
                thread::sleep(Duration::from_millis(5));
            }
        }
    }
    assert_eq!(last_err, None, "real child did not reap within 10s");
}

mod program_name {
    use super::*;

    #[test]
    fn validates_builtins_custom_names_serde_and_schema() {
        assert_eq!(ProgramName::AGY.as_str(), "agy");
        assert_eq!(ProgramName::CODEX.as_str(), "codex");
        assert_eq!(ProgramName::CURL.as_str(), "curl");
        assert_eq!(ProgramName::AGY.to_string(), "agy");
        assert!(format!("{:?}", ProgramName::AGY).contains("agy"));

        let custom_agy = ProgramName::try_new("  agy  ".to_owned());
        assert_eq!(custom_agy.as_ref().ok(), Some(&ProgramName::AGY));
        assert_eq!(ProgramName::try_from("codex").ok(), Some(ProgramName::CODEX));

        let mut set = BTreeSet::new();
        assert!(set.insert(ProgramName::CODEX));
        assert!(set.insert(ProgramName::AGY));
        assert!(!set.insert(ProgramName::from_str("agy").unwrap_or(ProgramName::CURL)));

        for bad in [String::new(), "   ".to_owned(), "a\nb".to_owned(), "a".repeat(257)] {
            let err = ProgramName::try_new(bad);
            assert!(err.as_ref().is_err_and(|e| !e.to_string().is_empty()));
            if let Err(e) = err {
                let dyn_err: &dyn core::error::Error = &e;
                assert_eq!(dyn_err.to_string(), e.to_string());
            }
        }

        let encoded = serde_json::to_string(&ProgramName::AGY);
        assert_eq!(encoded.as_deref().ok(), Some("\"agy\""));
        assert_eq!(serde_json::from_str::<ProgramName>("\"agy\"").ok(), Some(ProgramName::AGY));
        assert!(serde_json::from_str::<ProgramName>("\"bad\\nline\"").is_err());
        assert!(serde_json::from_str::<ProgramName>("123").is_err());
        assert_eq!(
            ProgramName::AGY.partial_cmp(&ProgramName::CODEX),
            Some(core::cmp::Ordering::Less)
        );
        let mut h1 = std::collections::hash_map::DefaultHasher::new();
        core::hash::Hash::hash(&ProgramName::AGY, &mut h1);
        let mut h2 = std::collections::hash_map::DefaultHasher::new();
        core::hash::Hash::hash(&ProgramName::AGY, &mut h2);
        assert_eq!(core::hash::Hasher::finish(&h1), core::hash::Hasher::finish(&h2));
        assert!(schemars::schema_for!(ProgramName).as_object().is_some());
    }
}

mod working_dir {
    use super::*;

    #[test]
    fn trims_and_enforces_printable_line_bounds() {
        let valid = WorkingDir::try_new("  /workspace/repo  ".to_owned());
        assert_eq!(valid.as_ref().map(WorkingDir::as_str), Ok("/workspace/repo"));
        assert!(WorkingDir::try_new(String::new()).is_err());
        assert!(WorkingDir::try_new("   ".to_owned()).is_err());
        assert!(WorkingDir::try_new("/bad\npath".to_owned()).is_err());
        assert!(WorkingDir::try_new("a".repeat(4097)).is_err());
        assert!(WorkingDir::try_new("/work/Müller".to_owned()).is_ok());
        assert!(WorkingDir::try_new("/work/\u{202e}".to_owned()).is_err());
        assert!(ProgramName::try_new("/work/Müller/gate".to_owned()).is_ok());
        assert!(ProgramName::try_new("/work/\u{202e}/gate".to_owned()).is_err());
        assert!(serde_json::from_str::<WorkingDir>("123").is_err());
        assert!(schemars::schema_for!(WorkingDir).as_object().is_some());
    }
}

mod command_args {
    use super::*;

    #[test]
    fn enforces_max_arg_count_and_round_trips_serde() {
        let empty = CommandArgs::empty();
        assert!(empty.is_empty());
        assert_eq!(CommandArgs::default(), empty);

        let valid = CommandArgs::try_new(vec!["--sandbox".to_owned()]);
        assert_eq!(
            valid.as_ref().map(|a| a
                .as_slice()
                .iter()
                .map(crate::CommandArg::as_str)
                .collect::<Vec<_>>()),
            Ok(vec!["--sandbox"])
        );
        let too_many = CommandArgs::try_new(vec!["x".to_owned(); MAX_COMMAND_ARGS + 1]);
        assert!(too_many.as_ref().is_err_and(|e| !e.to_string().is_empty()));
        if let Err(err) = too_many {
            let dyn_err: &dyn core::error::Error = &err;
            assert_eq!(dyn_err.to_string(), err.to_string());
        }

        let encoded = valid.as_ref().ok().and_then(|a| serde_json::to_string(a).ok());
        assert_eq!(
            encoded.as_deref().and_then(|s| serde_json::from_str::<CommandArgs>(s).ok()),
            valid.ok()
        );
        assert!(schemars::schema_for!(CommandArgs).as_object().is_some());
    }

    mod from_array {
        use super::*;

        #[test]
        fn builds_bounded_args_from_compile_time_array() {
            let args = CommandArgs::from_array(["-q".to_owned(), "-sS".to_owned()]);
            assert_eq!(
                args.as_ref().map(|a| a
                    .as_slice()
                    .iter()
                    .map(crate::CommandArg::as_str)
                    .collect::<Vec<_>>()),
                Ok(vec!["-q", "-sS"])
            );
            assert!(CommandArgs::from_array(["-q".to_owned(), "bad\0arg".to_owned()]).is_err());
        }
    }
}

mod command_stdin {
    use super::*;

    #[test]
    fn enforces_byte_cap_and_redacts_debug_and_display() {
        let empty = CommandStdin::empty();
        assert!(empty.is_empty());
        assert_eq!(CommandStdin::default(), empty);
        assert_eq!(format!("{empty:?}"), "CommandStdin(<redacted 0 bytes>)");
        assert_eq!(empty.to_string(), "<redacted 0 bytes>");

        let secret = "header = \"Authorization: Bearer sk-secret-token-999\"";
        let valid = CommandStdin::from_str(secret);
        assert_eq!(valid.as_ref().map(CommandStdin::as_str), Ok(secret));
        if let Ok(stdin) = &valid {
            let debug = format!("{stdin:?}");
            let display = stdin.to_string();
            assert_eq!(debug, format!("CommandStdin(<redacted {} bytes>)", secret.len()));
            assert_eq!(display, format!("<redacted {} bytes>", secret.len()));
            assert!(!debug.contains("sk-secret-token-999"));
            assert!(!display.contains("sk-secret-token-999"));
            let spec = CommandSpec {
                program: ProgramName::CURL,
                args: CommandArgs::empty(),
                stdin: stdin.clone(),
                working_dir: None,
            };
            let spec_debug = format!("{spec:?}");
            assert!(spec_debug.contains("<redacted"));
            assert!(!spec_debug.contains("sk-secret-token-999"));
            if let Ok(inner) = super::super::ValidCommandStdin::try_new(secret.to_owned()) {
                let inner_debug = format!("{inner:?}");
                assert_eq!(
                    inner_debug,
                    format!("ValidCommandStdin(<redacted {} bytes>)", secret.len())
                );
                assert!(!inner_debug.contains("sk-secret-token-999"));
            }
        }

        let too_big = CommandStdin::try_new("a".repeat(MAX_COMMAND_STDIN_BYTES + 1));
        assert!(too_big.as_ref().is_err_and(|e| !e.to_string().is_empty()));
        if let Err(err) = too_big {
            let dyn_err: &dyn core::error::Error = &err;
            assert_eq!(dyn_err.to_string(), err.to_string());
        }
    }

    mod from_owned_prompt {
        use super::*;

        #[test]
        fn converts_owned_prompt_infallibly_and_preserves_contents() {
            let prompt =
                symbiote_provider_contract::PromptText::try_new("bounded prompt".to_owned());
            assert!(prompt.is_ok());
            if let Ok(prompt) = prompt {
                let stdin = CommandStdin::from_owned_prompt(prompt);
                assert_eq!(stdin.as_str(), "bounded prompt");
            }
        }
    }

    mod from_prompt {
        use super::*;

        #[test]
        fn converts_borrowed_prompt_infallibly_and_matches_from_impls() {
            let prompt =
                symbiote_provider_contract::PromptText::try_new("borrowed prompt".to_owned());
            assert!(prompt.is_ok());
            if let Ok(prompt) = prompt {
                let from_ref = CommandStdin::from_prompt(&prompt);
                let via_from_ref = CommandStdin::from(&prompt);
                let via_from_owned = CommandStdin::from(prompt);
                assert_eq!(from_ref.as_str(), "borrowed prompt");
                assert_eq!(via_from_ref, from_ref);
                assert_eq!(via_from_owned, from_ref);
            }
            assert!(
                serde_json::from_str::<super::super::super::ValidCommandStdin>("\"ok\"").is_ok()
            );
            assert!(serde_json::from_str::<super::super::super::ValidCommandStdin>("123").is_err());
        }
    }
}

mod process_exit {
    use super::*;

    #[test]
    fn distinguishes_success_nonzero_exit_and_signal_termination() {
        assert!(ProcessExit::SUCCESS.is_success());
        assert_eq!(ProcessExit::SUCCESS.exit_code(), Some(ExitCode::SUCCESS));
        assert_eq!(ProcessExit::SUCCESS.into_failed(), None);
        assert_eq!(ProcessExit::SUCCESS.to_string(), "exit code 0");

        assert!(NonZeroExitCode::try_new(0).is_err());
        if let Err(err) = NonZeroExitCode::try_new(0) {
            let dyn_err: &dyn core::error::Error = &err;
            assert_eq!(dyn_err.to_string(), err.to_string());
            assert_ne!(err.to_string(), "");
        }
        let nz7 = NonZeroExitCode::const_new::<7>();
        assert_eq!(nz7.as_u8(), 7);
        assert_eq!(nz7.as_non_zero().get(), 7);
        assert_eq!(nz7.to_string(), "7");
        assert_eq!(NonZeroExitCode::try_new(7), Ok(nz7));
        assert_eq!(NonZeroExitCode::from(nz7.as_non_zero()), nz7);
        assert_eq!(ExitCode::from(nz7), ExitCode::const_new::<7>());
        assert_eq!(ExitCode::from(7u8), ExitCode::const_new::<7>());
        assert_eq!(ExitCode::const_new::<7>().to_string(), "7");

        let failed = ProcessExit::Exited(ExitCode::const_new::<7>());
        assert!(!failed.is_success());
        assert_eq!(failed.exit_code().map(ExitCode::as_u8), Some(7));
        assert_eq!(failed.to_string(), "exit code 7");
        let failed_exit = FailedProcessExit::Exited(nz7);
        assert_eq!(failed.into_failed(), Some(failed_exit));
        assert_eq!(failed_exit.exit_code(), Some(nz7));
        assert_eq!(failed_exit.into_process_exit(), failed);
        assert_eq!(failed_exit.to_string(), "exit code 7");

        assert!(!ProcessExit::Signaled.is_success());
        assert_eq!(ProcessExit::Signaled.exit_code(), None);
        assert_eq!(ProcessExit::Signaled.into_failed(), Some(FailedProcessExit::Signaled));
        assert_eq!(FailedProcessExit::Signaled.exit_code(), None);
        assert_eq!(FailedProcessExit::Signaled.into_process_exit(), ProcessExit::Signaled);
        assert_eq!(FailedProcessExit::Signaled.to_string(), "terminated by signal");
        assert_eq!(ProcessExit::Signaled.to_string(), "terminated by signal");
    }

    mod is_success {
        use super::*;

        #[test]
        fn returns_true_only_for_zero_exit_code() {
            assert!(ProcessExit::SUCCESS.is_success());
            assert!(!ProcessExit::Exited(ExitCode::const_new::<1>()).is_success());
            assert!(!ProcessExit::Signaled.is_success());
        }
    }
}

mod exit_code {
    use schemars::JsonSchema as _;

    use super::*;

    mod as_u8 {
        use super::*;

        #[test]
        fn returns_raw_u8_value() {
            assert_eq!(ExitCode::SUCCESS.as_u8(), 0);
            assert_eq!(ExitCode::const_new::<42>().as_u8(), 42);
            assert_eq!(ExitCode::new(u8::MAX).as_u8(), u8::MAX);
        }
    }

    #[test]
    fn round_trips_json_and_matches_u8_transparent_schema() {
        let code = ExitCode::const_new::<7>();
        let encoded = serde_json::to_string(&code);
        assert_eq!(encoded.as_deref().ok(), Some("7"));
        assert_eq!(serde_json::from_str::<ExitCode>("7").ok(), Some(code));
        assert!(serde_json::from_str::<ExitCode>("256").is_err());
        assert_eq!(ExitCode::inline_schema(), u8::inline_schema());
        assert_eq!(ExitCode::schema_name(), u8::schema_name());
        assert_eq!(ExitCode::schema_id(), u8::schema_id());
        assert_eq!(schemars::schema_for!(ExitCode), schemars::schema_for!(u8));
    }
}

mod non_zero_exit_code {
    use core::num::NonZeroU8;

    use schemars::JsonSchema as _;

    use super::*;

    mod as_u8 {
        use super::*;

        #[test]
        fn returns_nonzero_u8_value() {
            assert_eq!(NonZeroExitCode::const_new::<1>().as_u8(), 1);
            assert_eq!(NonZeroExitCode::const_new::<255>().as_u8(), 255);
        }
    }

    #[test]
    fn round_trips_json_and_matches_nonzero_u8_transparent_schema() {
        let code = NonZeroExitCode::const_new::<7>();
        let encoded = serde_json::to_string(&code);
        assert_eq!(encoded.as_deref().ok(), Some("7"));
        assert_eq!(serde_json::from_str::<NonZeroExitCode>("7").ok(), Some(code));
        assert!(serde_json::from_str::<NonZeroExitCode>("0").is_err());
        assert_eq!(NonZeroExitCode::inline_schema(), NonZeroU8::inline_schema());
        assert_eq!(NonZeroExitCode::schema_name(), NonZeroU8::schema_name());
        assert_eq!(NonZeroExitCode::schema_id(), NonZeroU8::schema_id());
        assert_eq!(schemars::schema_for!(NonZeroExitCode), schemars::schema_for!(NonZeroU8));
    }
}

mod stdin_delivery_state {
    use verin::ClosedSet as _;

    use super::*;

    mod is_complete {
        use super::*;

        #[test]
        fn returns_true_for_not_provided_and_delivered_and_round_trips_wire_values() {
            assert_eq!(StdinDeliveryState::default(), StdinDeliveryState::NotProvided);
            assert_eq!(
                StdinDeliveryState::members(),
                &[
                    StdinDeliveryState::NotProvided,
                    StdinDeliveryState::Delivered,
                    StdinDeliveryState::ChildExitedEarly,
                ]
            );
            assert!(StdinDeliveryState::NotProvided.is_complete());
            assert!(StdinDeliveryState::Delivered.is_complete());
            assert!(!StdinDeliveryState::ChildExitedEarly.is_complete());

            for (idx, &state) in StdinDeliveryState::members().iter().enumerate() {
                assert_eq!(state.index(), idx);
                assert_eq!(StdinDeliveryState::parse(state.as_str()), Ok(state));
                let encoded = serde_json::to_string(&state).ok();
                assert_eq!(
                    encoded
                        .as_deref()
                        .and_then(|s| serde_json::from_str::<StdinDeliveryState>(s).ok()),
                    Some(state)
                );
            }
            assert!(serde_json::from_str::<StdinDeliveryState>("123").is_err());
            assert!(schemars::schema_for!(StdinDeliveryState).as_object().is_some());
        }
    }

    mod was_interrupted_by_early_exit {
        use super::*;

        #[test]
        fn returns_true_only_for_child_exited_early() {
            assert!(!StdinDeliveryState::NotProvided.was_interrupted_by_early_exit());
            assert!(!StdinDeliveryState::Delivered.was_interrupted_by_early_exit());
            assert!(StdinDeliveryState::ChildExitedEarly.was_interrupted_by_early_exit());
        }
    }

    mod had_payload {
        use super::*;

        #[test]
        fn returns_true_for_delivered_and_child_exited_early() {
            assert!(!StdinDeliveryState::NotProvided.had_payload());
            assert!(StdinDeliveryState::Delivered.had_payload());
            assert!(StdinDeliveryState::ChildExitedEarly.had_payload());
        }
    }
}

mod containment_tier {
    use verin::ClosedSet as _;

    use super::*;

    mod guarantees_full_tree_containment {
        use super::*;

        #[test]
        fn returns_true_only_for_full_containment_and_round_trips_wire_values() {
            assert_eq!(ContainmentTier::COUNT, 2);
            assert_eq!(
                ContainmentTier::members(),
                &[ContainmentTier::FullContainment, ContainmentTier::ProcessGroupOnly]
            );
            assert_eq!(ContainmentTier::default(), ContainmentTier::ProcessGroupOnly);
            assert!(ContainmentTier::FullContainment.guarantees_full_tree_containment());
            assert!(!ContainmentTier::ProcessGroupOnly.guarantees_full_tree_containment());

            for (idx, &tier) in ContainmentTier::members().iter().enumerate() {
                assert_eq!(tier.index(), idx);
                assert_eq!(ContainmentTier::parse(tier.as_str()), Ok(tier));
                let encoded = serde_json::to_string(&tier).ok();
                assert_eq!(
                    encoded
                        .as_deref()
                        .and_then(|s| serde_json::from_str::<ContainmentTier>(s).ok()),
                    Some(tier)
                );
            }
            assert!(schemars::schema_for!(ContainmentTier).as_object().is_some());
        }
    }

    mod is_process_group_only {
        use super::*;

        #[test]
        fn returns_true_only_for_process_group_only() {
            assert!(!ContainmentTier::FullContainment.is_process_group_only());
            assert!(ContainmentTier::ProcessGroupOnly.is_process_group_only());
        }
    }

    mod permits_escape_status {
        use super::*;

        #[test]
        fn forbids_contained_under_process_group_only_and_requires_it_for_full() {
            assert!(
                ContainmentTier::FullContainment
                    .permits_escape_status(SessionEscapeStatus::Contained)
            );
            assert!(
                !ContainmentTier::FullContainment
                    .permits_escape_status(SessionEscapeStatus::UnverifiedProcessGroupOnly)
            );
            assert!(
                !ContainmentTier::FullContainment
                    .permits_escape_status(SessionEscapeStatus::EscapeDetected)
            );

            assert!(
                !ContainmentTier::ProcessGroupOnly
                    .permits_escape_status(SessionEscapeStatus::Contained)
            );
            assert!(
                ContainmentTier::ProcessGroupOnly
                    .permits_escape_status(SessionEscapeStatus::UnverifiedProcessGroupOnly)
            );
            assert!(
                ContainmentTier::ProcessGroupOnly
                    .permits_escape_status(SessionEscapeStatus::EscapeDetected)
            );
        }
    }

    mod resolve_escape_status {
        use super::*;

        #[test]
        fn fails_closed_across_every_tier_and_escape_combination() {
            assert_eq!(
                ContainmentTier::FullContainment
                    .resolve_escape_status(SessionEscapeStatus::Contained),
                (ContainmentTier::FullContainment, SessionEscapeStatus::Contained)
            );
            assert_eq!(
                ContainmentTier::FullContainment
                    .resolve_escape_status(SessionEscapeStatus::UnverifiedProcessGroupOnly),
                (
                    ContainmentTier::ProcessGroupOnly,
                    SessionEscapeStatus::UnverifiedProcessGroupOnly,
                )
            );
            assert_eq!(
                ContainmentTier::FullContainment
                    .resolve_escape_status(SessionEscapeStatus::EscapeDetected),
                (ContainmentTier::ProcessGroupOnly, SessionEscapeStatus::EscapeDetected)
            );
            assert_eq!(
                ContainmentTier::ProcessGroupOnly
                    .resolve_escape_status(SessionEscapeStatus::Contained),
                (
                    ContainmentTier::ProcessGroupOnly,
                    SessionEscapeStatus::UnverifiedProcessGroupOnly,
                )
            );
            assert_eq!(
                ContainmentTier::ProcessGroupOnly
                    .resolve_escape_status(SessionEscapeStatus::UnverifiedProcessGroupOnly),
                (
                    ContainmentTier::ProcessGroupOnly,
                    SessionEscapeStatus::UnverifiedProcessGroupOnly,
                )
            );
            assert_eq!(
                ContainmentTier::ProcessGroupOnly
                    .resolve_escape_status(SessionEscapeStatus::EscapeDetected),
                (ContainmentTier::ProcessGroupOnly, SessionEscapeStatus::EscapeDetected)
            );
            assert!(serde_json::from_str::<ContainmentTier>("123").is_err());
        }
    }
}

mod session_escape_status {
    use verin::ClosedSet as _;

    use super::*;

    mod is_contained {
        use super::*;

        #[test]
        fn returns_true_only_for_contained_and_round_trips_wire_values() {
            assert_eq!(SessionEscapeStatus::COUNT, 3);
            assert_eq!(
                SessionEscapeStatus::members(),
                &[
                    SessionEscapeStatus::Contained,
                    SessionEscapeStatus::UnverifiedProcessGroupOnly,
                    SessionEscapeStatus::EscapeDetected,
                ]
            );
            assert_eq!(
                SessionEscapeStatus::default(),
                SessionEscapeStatus::UnverifiedProcessGroupOnly
            );
            assert!(SessionEscapeStatus::Contained.is_contained());
            assert!(!SessionEscapeStatus::UnverifiedProcessGroupOnly.is_contained());
            assert!(!SessionEscapeStatus::EscapeDetected.is_contained());

            for (idx, &status) in SessionEscapeStatus::members().iter().enumerate() {
                assert_eq!(status.index(), idx);
                assert_eq!(SessionEscapeStatus::parse(status.as_str()), Ok(status));
                let encoded = serde_json::to_string(&status).ok();
                assert_eq!(
                    encoded
                        .as_deref()
                        .and_then(|s| serde_json::from_str::<SessionEscapeStatus>(s).ok()),
                    Some(status)
                );
            }
            assert!(serde_json::from_str::<SessionEscapeStatus>("123").is_err());
            assert!(schemars::schema_for!(SessionEscapeStatus).as_object().is_some());
        }
    }

    mod is_unverified {
        use super::*;

        #[test]
        fn returns_true_only_for_unverified_process_group_only() {
            assert!(!SessionEscapeStatus::Contained.is_unverified());
            assert!(SessionEscapeStatus::UnverifiedProcessGroupOnly.is_unverified());
            assert!(!SessionEscapeStatus::EscapeDetected.is_unverified());
        }
    }

    mod is_escape_detected {
        use super::*;

        #[test]
        fn returns_true_only_for_escape_detected() {
            assert!(!SessionEscapeStatus::Contained.is_escape_detected());
            assert!(!SessionEscapeStatus::UnverifiedProcessGroupOnly.is_escape_detected());
            assert!(SessionEscapeStatus::EscapeDetected.is_escape_detected());
        }
    }
}

mod termination_proof_basis {
    use verin::ClosedSet as _;

    use super::*;

    mod is_os_group_proof {
        use super::*;

        #[test]
        fn classifies_os_group_proofs_and_round_trips_wire_values() {
            assert_eq!(
                TerminationProofBasis::members(),
                &[
                    TerminationProofBasis::CgroupV2Empty,
                    TerminationProofBasis::LeaderAndGroupReaped,
                    TerminationProofBasis::LeaderReapedGroupAbsent,
                    TerminationProofBasis::ThreadedWorkerExited,
                    TerminationProofBasis::OutputReaped,
                ]
            );
            assert!(TerminationProofBasis::CgroupV2Empty.is_os_group_proof());
            assert!(TerminationProofBasis::LeaderAndGroupReaped.is_os_group_proof());
            assert!(TerminationProofBasis::LeaderReapedGroupAbsent.is_os_group_proof());
            assert!(!TerminationProofBasis::ThreadedWorkerExited.is_os_group_proof());
            assert!(!TerminationProofBasis::OutputReaped.is_os_group_proof());

            for (idx, &basis) in TerminationProofBasis::members().iter().enumerate() {
                assert_eq!(basis.index(), idx);
                assert_eq!(TerminationProofBasis::parse(basis.as_str()), Ok(basis));
                let encoded = serde_json::to_string(&basis).ok();
                assert_eq!(
                    encoded
                        .as_deref()
                        .and_then(|s| serde_json::from_str::<TerminationProofBasis>(s).ok()),
                    Some(basis)
                );
            }
            assert!(serde_json::from_str::<TerminationProofBasis>("123").is_err());
            assert!(schemars::schema_for!(TerminationProofBasis).as_object().is_some());
        }
    }

    mod is_full_tree_containment_proof {
        use super::*;

        #[test]
        fn returns_true_only_for_cgroup_v2_empty() {
            assert!(TerminationProofBasis::CgroupV2Empty.is_full_tree_containment_proof());
            assert!(!TerminationProofBasis::LeaderAndGroupReaped.is_full_tree_containment_proof());
            assert!(
                !TerminationProofBasis::LeaderReapedGroupAbsent.is_full_tree_containment_proof()
            );
            assert!(!TerminationProofBasis::ThreadedWorkerExited.is_full_tree_containment_proof());
            assert!(!TerminationProofBasis::OutputReaped.is_full_tree_containment_proof());
        }
    }
}

mod confirmed_termination {
    use super::*;

    mod basis {
        use super::*;

        #[test]
        fn preserves_proof_basis_across_all_constructors() {
            assert_eq!(
                ConfirmedTermination::from_cgroup_v2_reaped().basis(),
                TerminationProofBasis::CgroupV2Empty
            );
            assert_eq!(
                ConfirmedTermination::from_reaped_group(
                    ContainmentTier::FullContainment,
                    SessionEscapeStatus::Contained,
                ),
                ConfirmedTermination::from_cgroup_v2_reaped()
            );
            assert_eq!(
                ConfirmedTermination::from_reaped_group(
                    ContainmentTier::ProcessGroupOnly,
                    SessionEscapeStatus::UnverifiedProcessGroupOnly,
                )
                .basis(),
                TerminationProofBasis::LeaderAndGroupReaped
            );
            assert_eq!(
                ConfirmedTermination::from_reaped_group_absent(
                    ContainmentTier::ProcessGroupOnly,
                    SessionEscapeStatus::UnverifiedProcessGroupOnly,
                )
                .basis(),
                TerminationProofBasis::LeaderReapedGroupAbsent
            );
            assert_eq!(
                ConfirmedTermination::from_threaded_worker_exit(
                    crate::runner::RunStopped::for_test()
                )
                .basis(),
                TerminationProofBasis::ThreadedWorkerExited
            );
            assert_eq!(
                ConfirmedTermination::from_output_reaped(ContainmentTier::ProcessGroupOnly).basis(),
                TerminationProofBasis::OutputReaped
            );
        }
    }

    mod containment_tier {
        use super::*;

        #[test]
        fn enforces_fail_closed_containment_tier() {
            let cgroup = ConfirmedTermination::from_cgroup_v2_reaped();
            assert_eq!(cgroup.containment_tier(), ContainmentTier::FullContainment);
            let group = ConfirmedTermination::from_reaped_group(
                ContainmentTier::ProcessGroupOnly,
                SessionEscapeStatus::Contained,
            );
            assert_eq!(group.containment_tier(), ContainmentTier::ProcessGroupOnly);
            let escaped = ConfirmedTermination::from_reaped_group(
                ContainmentTier::FullContainment,
                SessionEscapeStatus::EscapeDetected,
            );
            assert_eq!(escaped.containment_tier(), ContainmentTier::ProcessGroupOnly);
            let absent = ConfirmedTermination::from_reaped_group_absent(
                ContainmentTier::ProcessGroupOnly,
                SessionEscapeStatus::UnverifiedProcessGroupOnly,
            );
            assert_eq!(absent.containment_tier(), ContainmentTier::ProcessGroupOnly);
            assert_eq!(
                ConfirmedTermination::from_threaded_worker_exit(
                    crate::runner::RunStopped::for_test()
                )
                .containment_tier(),
                ContainmentTier::ProcessGroupOnly
            );
            assert_eq!(
                ConfirmedTermination::from_output_reaped(ContainmentTier::FullContainment)
                    .containment_tier(),
                ContainmentTier::FullContainment
            );
        }
    }

    mod escape_status {
        use super::*;

        #[test]
        fn forbids_contained_under_process_group_only() {
            assert_eq!(
                ConfirmedTermination::from_cgroup_v2_reaped().escape_status(),
                SessionEscapeStatus::Contained
            );
            assert_eq!(
                ConfirmedTermination::from_reaped_group(
                    ContainmentTier::ProcessGroupOnly,
                    SessionEscapeStatus::Contained,
                )
                .escape_status(),
                SessionEscapeStatus::UnverifiedProcessGroupOnly
            );
            assert_eq!(
                ConfirmedTermination::from_reaped_group(
                    ContainmentTier::ProcessGroupOnly,
                    SessionEscapeStatus::EscapeDetected,
                )
                .escape_status(),
                SessionEscapeStatus::EscapeDetected
            );
            assert_eq!(
                ConfirmedTermination::from_threaded_worker_exit(
                    crate::runner::RunStopped::for_test()
                )
                .escape_status(),
                SessionEscapeStatus::UnverifiedProcessGroupOnly
            );
            assert_eq!(
                ConfirmedTermination::from_output_reaped(ContainmentTier::FullContainment)
                    .escape_status(),
                SessionEscapeStatus::Contained
            );
        }
    }

    mod is_os_group_confirmed {
        use super::*;

        #[test]
        fn distinguishes_os_group_proofs_from_threaded_and_output_proofs() {
            assert!(ConfirmedTermination::from_cgroup_v2_reaped().is_os_group_confirmed());
            assert!(
                ConfirmedTermination::from_reaped_group(
                    ContainmentTier::ProcessGroupOnly,
                    SessionEscapeStatus::UnverifiedProcessGroupOnly,
                )
                .is_os_group_confirmed()
            );
            assert!(
                ConfirmedTermination::from_reaped_group_absent(
                    ContainmentTier::ProcessGroupOnly,
                    SessionEscapeStatus::UnverifiedProcessGroupOnly,
                )
                .is_os_group_confirmed()
            );
            assert!(
                !ConfirmedTermination::from_threaded_worker_exit(
                    crate::runner::RunStopped::for_test()
                )
                .is_os_group_confirmed()
            );
            assert!(
                !ConfirmedTermination::from_output_reaped(ContainmentTier::ProcessGroupOnly)
                    .is_os_group_confirmed()
            );
        }
    }

    mod guarantees_full_tree_containment {
        use super::*;

        #[test]
        fn returns_true_only_for_full_containment_witnesses() {
            assert!(
                ConfirmedTermination::from_cgroup_v2_reaped().guarantees_full_tree_containment()
            );
            assert!(
                !ConfirmedTermination::from_reaped_group(
                    ContainmentTier::ProcessGroupOnly,
                    SessionEscapeStatus::UnverifiedProcessGroupOnly,
                )
                .guarantees_full_tree_containment()
            );
            assert!(
                !ConfirmedTermination::from_threaded_worker_exit(
                    crate::runner::RunStopped::for_test()
                )
                .guarantees_full_tree_containment()
            );
            assert!(
                ConfirmedTermination::from_output_reaped(ContainmentTier::FullContainment)
                    .guarantees_full_tree_containment()
            );
        }
    }
}

mod process_output {
    use super::*;

    mod new {
        use super::*;

        #[test]
        fn defaults_stdin_delivery_and_fail_closed_containment_tier() {
            let base = ProcessOutput::new(ProcessExit::SUCCESS, "out", "err");
            assert_eq!(base.exit, ProcessExit::SUCCESS);
            assert_eq!(base.stdout, "out");
            assert_eq!(base.stderr, "err");
            assert_eq!(base.stdin_delivery, StdinDeliveryState::NotProvided);
            assert_eq!(base.containment_tier(), ContainmentTier::ProcessGroupOnly);
        }
    }

    mod containment_tier {
        use super::*;

        #[test]
        fn returns_sealed_containment_tier_across_default_and_verified_values() {
            let base = ProcessOutput::new(ProcessExit::SUCCESS, "out", "err");
            assert_eq!(base.containment_tier(), ContainmentTier::ProcessGroupOnly);

            let full = base.with_containment_tier(ContainmentTier::FullContainment);
            assert_eq!(full.containment_tier(), ContainmentTier::FullContainment);
        }
    }

    mod with_stdin_delivery {
        use super::*;

        #[test]
        fn overrides_stdin_delivery_without_altering_containment_tier() {
            let base = ProcessOutput::new(ProcessExit::SUCCESS, "out", "err");
            let early = base.with_stdin_delivery(StdinDeliveryState::ChildExitedEarly);
            assert_eq!(early.stdin_delivery, StdinDeliveryState::ChildExitedEarly);
            assert_eq!(early.containment_tier(), ContainmentTier::ProcessGroupOnly);
        }
    }
}

mod process_stop_status {
    use super::*;

    mod is_confirmed {
        use super::*;

        #[test]
        fn returns_true_only_for_confirmed_variants() {
            let out = ProcessOutput::new(ProcessExit::SUCCESS, "ok", "");
            assert!(ProcessStopStatus::confirmed_with_output(out).is_confirmed());
            let witness = ConfirmedTermination::from_reaped_group(
                ContainmentTier::ProcessGroupOnly,
                SessionEscapeStatus::UnverifiedProcessGroupOnly,
            );
            assert!(ProcessStopStatus::ConfirmedStopped(witness).is_confirmed());
            assert!(!ProcessStopStatus::StillRunning.is_confirmed());
            assert!(!ProcessStopStatus::Inconclusive.is_confirmed());
        }
    }

    mod termination {
        use super::*;

        #[test]
        fn returns_witness_only_for_confirmed_variants() {
            let out = ProcessOutput::new(ProcessExit::SUCCESS, "ok", "");
            let with_out = ProcessStopStatus::confirmed_with_output(out);
            assert_eq!(
                with_out.termination().map(ConfirmedTermination::basis),
                Some(TerminationProofBasis::OutputReaped)
            );
            assert_eq!(
                with_out.termination().map(ConfirmedTermination::containment_tier),
                Some(ContainmentTier::ProcessGroupOnly)
            );

            let full_out = ProcessOutput::new(ProcessExit::SUCCESS, "ok", "")
                .with_containment_tier(ContainmentTier::FullContainment);
            let with_full = ProcessStopStatus::confirmed_with_output(full_out);
            assert_eq!(
                with_full.termination().map(ConfirmedTermination::containment_tier),
                Some(ContainmentTier::FullContainment)
            );
            assert_eq!(
                with_full.termination().map(ConfirmedTermination::escape_status),
                Some(SessionEscapeStatus::Contained)
            );

            let witness = ConfirmedTermination::from_reaped_group(
                ContainmentTier::ProcessGroupOnly,
                SessionEscapeStatus::UnverifiedProcessGroupOnly,
            );
            assert_eq!(ProcessStopStatus::ConfirmedStopped(witness).termination(), Some(witness));
            assert_eq!(ProcessStopStatus::StillRunning.termination(), None);
            assert_eq!(ProcessStopStatus::Inconclusive.termination(), None);
        }
    }

    mod into_output {
        use super::*;

        #[test]
        fn returns_captured_output_only_for_confirmed_with_output() {
            let out = ProcessOutput::new(ProcessExit::SUCCESS, "ok", "");
            assert_eq!(
                ProcessStopStatus::confirmed_with_output(out.clone()).into_output(),
                Some(out)
            );
            let witness = ConfirmedTermination::from_reaped_group(
                ContainmentTier::ProcessGroupOnly,
                SessionEscapeStatus::UnverifiedProcessGroupOnly,
            );
            assert_eq!(ProcessStopStatus::ConfirmedStopped(witness).into_output(), None);
            assert_eq!(ProcessStopStatus::StillRunning.into_output(), None);
            assert_eq!(ProcessStopStatus::Inconclusive.into_output(), None);
        }
    }
}

mod cli_timeout_secs {
    use core::num::NonZeroU16;

    use crate::runner::timeout_secs_for_budget_ms;

    use super::*;

    #[test]
    fn saturating_from_u16_clamps_zero_and_above_max() {
        assert_eq!(CliTimeoutSecs::saturating_from_u16(0).as_u16(), 1);
        assert_eq!(CliTimeoutSecs::saturating_from_u16(1).as_u16(), 1);
        assert_eq!(
            CliTimeoutSecs::saturating_from_u16(DEFAULT_CLI_TIMEOUT_SECS),
            CliTimeoutSecs::DEFAULT
        );
        assert_eq!(CliTimeoutSecs::saturating_from_u16(MAX_CLI_TIMEOUT_SECS), CliTimeoutSecs::MAX);
        assert_eq!(
            CliTimeoutSecs::saturating_from_u16(MAX_CLI_TIMEOUT_SECS + 1),
            CliTimeoutSecs::MAX
        );
        assert_eq!(CliTimeoutSecs::saturating_from_u16(u16::MAX), CliTimeoutSecs::MAX);
        assert_eq!(timeout_secs_for_budget_ms(0, None).as_u16(), 1);
        assert_eq!(timeout_secs_for_budget_ms(1_000, None).as_u16(), 1);
        assert_eq!(timeout_secs_for_budget_ms(1_001, None).as_u16(), 2);
        assert_eq!(timeout_secs_for_budget_ms(1_500, None).as_u16(), 2);
        assert_eq!(timeout_secs_for_budget_ms(u64::MAX, None), CliTimeoutSecs::MAX);
        assert_eq!(
            timeout_secs_for_budget_ms(10_000, Some(CliTimeoutSecs::const_new::<5>())),
            CliTimeoutSecs::const_new::<5>()
        );
    }

    #[test]
    fn enforces_domain_bounds_and_default() {
        assert_eq!(CliTimeoutSecs::DEFAULT.as_u16(), DEFAULT_CLI_TIMEOUT_SECS);
        assert_eq!(CliTimeoutSecs::default(), CliTimeoutSecs::DEFAULT);

        let too_big = NonZeroU16::new(MAX_CLI_TIMEOUT_SECS + 1)
            .map(CliTimeoutSecs::try_new)
            .is_some_and(|res| res.is_err());
        assert!(too_big);

        let min = NonZeroU16::new(1).and_then(|nz| CliTimeoutSecs::try_new(nz).ok());
        let max =
            NonZeroU16::new(MAX_CLI_TIMEOUT_SECS).and_then(|nz| CliTimeoutSecs::try_new(nz).ok());
        assert_eq!(min.map(CliTimeoutSecs::as_millis), Some(1_000));
        assert_eq!(min.map(CliTimeoutSecs::as_duration), Some(Duration::from_secs(1)));
        assert_eq!(max.map(CliTimeoutSecs::as_u16), Some(MAX_CLI_TIMEOUT_SECS));

        let serialized = serde_json::to_string(&CliTimeoutSecs::DEFAULT);
        assert_eq!(serialized.ok().as_deref(), Some("300"));
        let roundtrip: Result<CliTimeoutSecs, _> = serde_json::from_str("45");
        assert_eq!(roundtrip.ok().map(CliTimeoutSecs::as_u16), Some(45));
        let invalid: Result<CliTimeoutSecs, _> = serde_json::from_str("0");
        assert!(invalid.is_err());
        let too_large: Result<CliTimeoutSecs, _> = serde_json::from_str("3601");
        assert!(too_large.is_err());
        assert_eq!(CliTimeoutSecs::from_str("10"), Ok(CliTimeoutSecs::const_new::<10>()));
        assert!(CliTimeoutSecs::from_str("0").is_err());
        assert!(CliTimeoutSecs::from_str("abc").is_err());
        assert!(serde_json::from_str::<CliTimeoutSecs>("\"bad\"").is_err());
    }
}

mod process_error {
    use super::*;

    #[test]
    fn displays_all_variants() {
        let variants = [
            ProcessError::SpawnFailed { program: "agy".to_owned(), detail: "not found".to_owned() },
            ProcessError::IoFailed("broken pipe".to_owned()),
            ProcessError::TimedOut { timeout: CliTimeoutSecs::DEFAULT },
            ProcessError::UnconfirmedTermination("EPERM".to_owned()),
            ProcessError::IncompleteOutput("stdout".to_owned()),
            ProcessError::TooManyOrphans,
            ProcessError::NoScriptedResponse,
            ProcessError::RunnerPanicked,
        ];
        for err in variants {
            assert_ne!(err.to_string(), "");
            let dyn_err: &dyn core::error::Error = &err;
            assert_eq!(dyn_err.to_string(), err.to_string());
        }
    }
}

mod group_kill_outcome {
    use verin::ClosedSet as _;

    use super::*;

    mod requires_direct_child_kill {
        use super::*;

        #[test]
        fn returns_true_for_signaled_and_no_such_process_group() {
            assert_eq!(GroupKillOutcome::COUNT, 3);
            for (idx, &outcome) in GroupKillOutcome::members().iter().enumerate() {
                assert_ne!(outcome.requires_direct_child_kill(), outcome.requires_zombie_probe());
                assert_eq!(outcome.index(), idx);
                assert_eq!(GroupKillOutcome::parse(outcome.as_str()), Ok(outcome));
            }
            assert!(GroupKillOutcome::Signaled.requires_direct_child_kill());
            assert!(GroupKillOutcome::NoSuchProcessGroup.requires_direct_child_kill());
            assert!(!GroupKillOutcome::PermissionDenied.requires_direct_child_kill());
            assert!(serde_json::from_str::<GroupKillOutcome>("123").is_err());
        }
    }

    mod requires_zombie_probe {
        use super::*;

        #[test]
        fn returns_true_only_for_permission_denied() {
            assert!(!GroupKillOutcome::Signaled.requires_zombie_probe());
            assert!(!GroupKillOutcome::NoSuchProcessGroup.requires_zombie_probe());
            assert!(GroupKillOutcome::PermissionDenied.requires_zombie_probe());
        }
    }
}

mod group_probe_status {
    use verin::ClosedSet as _;

    use super::*;

    mod confirms_no_live_members {
        use super::*;

        #[test]
        fn returns_true_only_for_no_live_members() {
            assert_eq!(GroupProbeStatus::COUNT, 3);
            for (idx, &status) in GroupProbeStatus::members().iter().enumerate() {
                assert!(
                    !(status.confirms_no_live_members()
                        && status.requires_post_reap_absence_probe())
                );
                assert_eq!(status.index(), idx);
                assert_eq!(GroupProbeStatus::parse(status.as_str()), Ok(status));
            }
            assert!(GroupProbeStatus::NoLiveMembers.confirms_no_live_members());
            assert!(!GroupProbeStatus::LiveMembersRemain.confirms_no_live_members());
            assert!(!GroupProbeStatus::RestrictedVisibility.confirms_no_live_members());
            assert!(serde_json::from_str::<GroupProbeStatus>("123").is_err());
        }
    }

    mod requires_post_reap_absence_probe {
        use super::*;

        #[test]
        fn returns_true_only_for_restricted_visibility() {
            assert!(!GroupProbeStatus::NoLiveMembers.requires_post_reap_absence_probe());
            assert!(!GroupProbeStatus::LiveMembersRemain.requires_post_reap_absence_probe());
            assert!(GroupProbeStatus::RestrictedVisibility.requires_post_reap_absence_probe());
        }
    }
}

mod proc_stat_pgid {
    use super::*;

    mod belongs_to_group {
        use super::*;

        #[test]
        fn returns_true_only_for_matching_group_variant() {
            let target = PosixPid::const_new::<42>();
            assert!(ProcStatPgid::Group(42).belongs_to_group(target));
            assert!(!ProcStatPgid::Group(0).belongs_to_group(target));
            assert!(!ProcStatPgid::Group(99).belongs_to_group(target));
            assert!(!ProcStatPgid::Gone.belongs_to_group(target));
            assert!(!ProcStatPgid::Malformed.belongs_to_group(target));
        }
    }

    mod can_skip_in_group_scan {
        use super::*;

        #[test]
        fn skips_other_groups_kernel_threads_and_gone_entries() {
            let target = PosixPid::const_new::<42>();
            assert!(!ProcStatPgid::Group(42).can_skip_in_group_scan(target));
            assert!(ProcStatPgid::Group(0).can_skip_in_group_scan(target));
            assert!(ProcStatPgid::Group(99).can_skip_in_group_scan(target));
            assert!(ProcStatPgid::Gone.can_skip_in_group_scan(target));
            assert!(!ProcStatPgid::Malformed.can_skip_in_group_scan(target));
        }
    }

    mod is_malformed {
        use super::*;

        #[test]
        fn returns_true_only_for_malformed() {
            assert!(!ProcStatPgid::Group(42).is_malformed());
            assert!(!ProcStatPgid::Gone.is_malformed());
            assert!(ProcStatPgid::Malformed.is_malformed());
        }
    }
}

mod proc_status_zombie_probe {
    use verin::ClosedSet as _;

    use super::*;

    mod allows_group_scan_continue {
        use super::*;

        #[test]
        fn returns_true_for_waitable_zombie_and_gone() {
            assert_eq!(ProcStatusZombieProbe::COUNT, 4);
            for (idx, &probe) in ProcStatusZombieProbe::members().iter().enumerate() {
                let count = usize::from(probe.allows_group_scan_continue())
                    + usize::from(probe.has_live_member())
                    + usize::from(probe.is_malformed());
                assert_eq!(count, 1);
                assert_eq!(probe.index(), idx);
                assert_eq!(ProcStatusZombieProbe::parse(probe.as_str()), Ok(probe));
            }
            assert!(!ProcStatusZombieProbe::Alive.allows_group_scan_continue());
            assert!(ProcStatusZombieProbe::WaitableZombie.allows_group_scan_continue());
            assert!(ProcStatusZombieProbe::Gone.allows_group_scan_continue());
            assert!(!ProcStatusZombieProbe::Malformed.allows_group_scan_continue());
            assert!(serde_json::from_str::<ProcStatusZombieProbe>("123").is_err());
        }
    }

    mod has_live_member {
        use super::*;

        #[test]
        fn returns_true_only_for_alive() {
            assert!(ProcStatusZombieProbe::Alive.has_live_member());
            assert!(!ProcStatusZombieProbe::WaitableZombie.has_live_member());
            assert!(!ProcStatusZombieProbe::Gone.has_live_member());
            assert!(!ProcStatusZombieProbe::Malformed.has_live_member());
        }
    }

    mod is_malformed {
        use super::*;

        #[test]
        fn returns_true_only_for_malformed() {
            assert!(!ProcStatusZombieProbe::Alive.is_malformed());
            assert!(!ProcStatusZombieProbe::WaitableZombie.is_malformed());
            assert!(!ProcStatusZombieProbe::Gone.is_malformed());
            assert!(ProcStatusZombieProbe::Malformed.is_malformed());
        }
    }
}

mod child_stdin_stream {
    use super::*;

    mod from_writer {
        use super::*;

        #[test]
        fn spawns_background_writer_for_payload() {
            use std::sync::{Arc, Mutex};

            struct SharedBuf(Arc<Mutex<Vec<u8>>>);
            impl std::io::Write for SharedBuf {
                fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                    let mut guard =
                        self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    guard.extend_from_slice(buf);
                    Ok(buf.len())
                }
                fn flush(&mut self) -> std::io::Result<()> {
                    Ok(())
                }
            }

            let written = Arc::new(Mutex::new(Vec::new()));
            let writer_stream =
                ChildStdinStream::from_writer(SharedBuf(Arc::clone(&written)), b"abc".to_vec());
            assert!(matches!(
                writer_stream.map(ChildStdinStream::into_slot),
                Ok(super::super::super::streams::StreamSlot::Pending { rx, .. })
                    if matches!(rx.recv(), Ok(Ok(())))
            ));
            assert_eq!(
                written.lock().unwrap_or_else(std::sync::PoisonError::into_inner).as_slice(),
                b"abc"
            );
        }
    }

    mod ready {
        use super::*;

        #[test]
        fn constructs_ready_ok_and_err_states() {
            let ready_ok = ChildStdinStream::ready(Ok(()));
            assert!(format!("{ready_ok:?}").contains("Ready(Ok)"));

            let ready_err = ChildStdinStream::ready(Err(std::io::Error::other("boom")));
            assert!(format!("{ready_err:?}").contains("Ready(Err)"));
        }
    }

    mod pending {
        use super::*;

        #[test]
        fn constructs_pending_receiver_stream() {
            let (tx, rx) = std::sync::mpsc::sync_channel::<std::io::Result<()>>(1);
            let pending = ChildStdinStream::pending(rx);
            assert!(format!("{pending:?}").contains("Pending"));
            drop(tx);
        }
    }
}

mod child_output_sender {
    use super::*;

    mod send_bytes {
        use super::*;

        #[test]
        fn returns_true_while_open_and_false_after_receiver_drop() {
            let (tx, stream) = ChildOutputStream::paired();
            assert!(tx.send_bytes(b"hello".to_vec()));
            tx.finish();
            let mut slot = stream.into_slot();
            assert_eq!(slot.poll("stdout"), Ok(true));
            assert_eq!(slot.into_bytes(), b"hello");

            let (dropped_tx, dropped_stream) = ChildOutputStream::paired();
            drop(dropped_stream);
            assert!(!dropped_tx.send_bytes(b"closed".to_vec()));
        }
    }

    mod finish {
        use super::*;

        #[test]
        fn closes_paired_stream_cleanly_with_eof() {
            let (tx, stream) = ChildOutputStream::paired();
            tx.finish();
            let mut slot = stream.into_slot();
            assert_eq!(slot.poll("stdout"), Ok(true));
            assert_eq!(slot.into_bytes(), Vec::<u8>::new());
        }

        /// The reader of a pipe stops by itself. Then what came before stays, up to the limit.
        #[test]
        fn pipe_that_goes_over_the_limit_fails_and_keeps_the_output_up_to_the_limit() {
            use super::super::super::{OutputStreamSlot, read_bounded_stream_chunks};

            let (tx, rx) = std::sync::mpsc::channel();
            let pipe = vec![b'a'; MAX_PROCESS_OUTPUT_BYTES + 1];
            read_bounded_stream_chunks(pipe.as_slice(), MAX_PROCESS_OUTPUT_BYTES, &tx);
            let mut slot = OutputStreamSlot::pending(rx);
            for _ in 0..2 {
                let polled = slot.poll("stdout").map_err(|error| error.to_string());
                assert!(polled.is_err_and(|error| error.contains("exceeded")));
                assert_eq!(slot.observed_bytes(), MAX_PROCESS_OUTPUT_BYTES);
            }
        }

        #[test]
        fn output_at_the_limit_is_kept_and_one_more_byte_fails_the_stream() {
            let (tx, stream) = ChildOutputStream::paired();
            let mut slot = stream.into_slot();
            assert!(tx.send_bytes(vec![b'a'; MAX_PROCESS_OUTPUT_BYTES - 1]));
            assert!(tx.send_bytes(b"b".to_vec()));
            assert_eq!(slot.poll("stdout"), Ok(false));
            assert_eq!(slot.observed_bytes(), MAX_PROCESS_OUTPUT_BYTES);

            assert!(tx.send_bytes(b"c".to_vec()));
            tx.finish();

            for _ in 0..2 {
                assert!(matches!(slot.poll("stdout"), Err(ProcessError::IoFailed(_))));
                assert_eq!(slot.observed_bytes(), 0);
            }
        }

        #[test]
        fn ready_ok_over_the_limit_fails_and_reading_into_bytes_returns_partial() {
            use super::super::super::OutputStreamSlot;

            let mut oversized =
                OutputStreamSlot::ready_ok(vec![b'x'; MAX_PROCESS_OUTPUT_BYTES + 1]);
            let polled = oversized.poll("stdout").map_err(|error| error.to_string());
            assert!(polled.is_err_and(|error| error.contains("exceeded")));
            assert_eq!(oversized.observed_bytes(), 0);
            assert_eq!(oversized.into_bytes(), Vec::<u8>::new());

            let (tx, stream) = ChildOutputStream::paired();
            let mut reading = stream.into_slot();
            assert!(tx.send_bytes(b"part".to_vec()));
            assert_eq!(reading.poll("stdout"), Ok(false));
            assert_eq!(reading.into_bytes(), b"part");
        }
    }

    mod fail {
        use super::*;

        #[test]
        fn delivers_io_error_to_paired_stream() {
            let (err_tx, err_stream) = ChildOutputStream::paired();
            err_tx.fail(std::io::Error::other("stream failed"));
            let mut err_slot = err_stream.into_slot();
            assert!(matches!(
                err_slot.poll("stderr"),
                Err(ProcessError::IoFailed(ref detail)) if detail.contains("stream failed")
            ));
        }

        #[test]
        fn keeps_the_output_before_the_failure_and_reports_it_at_each_poll() {
            let failed = std::io::Error::other("stream failed");
            let disconnected = "stdout stream thread disconnected";
            for (error, detail) in [(Some(failed), "stream failed"), (None, disconnected)] {
                let (tx, stream) = ChildOutputStream::paired();
                let mut slot = stream.into_slot();
                assert!(tx.send_bytes(b"kept".to_vec()));
                if let Some(error) = error {
                    tx.fail(error);
                } else {
                    drop(tx);
                }

                for _ in 0..2 {
                    assert_eq!(slot.poll("stdout"), Err(ProcessError::IoFailed(detail.to_owned())));
                    assert_eq!(slot.observed_bytes(), 4);
                }
                assert_eq!(slot.into_bytes(), b"kept");
            }
        }
    }
}

#[path = "runner/child_output_stream.rs"]
mod child_output_stream;

#[path = "runner/os_process_control.rs"]
mod os_process_control;

mod posix_pid {
    use super::*;

    mod core {
        use super::*;

        mod str {
            use super::*;

            mod from_str {
                use super::*;

                #[test]
                fn parses_signed_posix_range_and_rejects_invalid_strings() {
                    assert_eq!(PosixPid::from_str("1").ok().map(PosixPid::as_u32), Some(1));
                    assert_eq!(PosixPid::from_str("42").ok().map(PosixPid::as_u32), Some(42));
                    assert_eq!(
                        PosixPid::from_str(&MAX_POSIX_PID.to_string()).ok(),
                        Some(PosixPid::MAX)
                    );
                    assert!(PosixPid::from_str("").is_err());
                    assert!(PosixPid::from_str("0").is_err());
                    assert!(PosixPid::from_str("-1").is_err());
                    assert!(PosixPid::from_str("abc").is_err());
                    assert!(PosixPid::from_str(&(MAX_POSIX_PID + 1).to_string()).is_err());
                }
            }
        }
    }
}

#[path = "runner/os_managed_child.rs"]
mod os_managed_child;

#[path = "runner/std_process_runner.rs"]
mod std_process_runner;

#[path = "runner/std_spawned_process.rs"]
mod std_spawned_process;

#[path = "runner/threaded_process_handle.rs"]
mod threaded_process_handle;

#[path = "runner/threaded_process_spawner.rs"]
mod threaded_process_spawner;

mod fake_process_runner {
    use super::*;

    #[test]
    fn queues_and_replays_scripted_responses_and_records_specs() {
        let mut runner = FakeProcessRunner::new();
        assert_eq!(runner.remaining(), 0);
        assert_eq!(runner.recorded(), []);

        runner.push_stdout("first");
        runner.push_output(ProcessOutput::new(
            ProcessExit::Exited(ExitCode::const_new::<2>()),
            String::new(),
            "bad".to_owned(),
        ));
        runner.push_error(ProcessError::IoFailed("pipe closed".to_owned()));
        assert_eq!(runner.remaining(), 3);

        let checked = sample_spec("agy", &["--sandbox"], "")
            .zip(sample_spec("codex", &["exec"], "prompt"))
            .zip(sample_spec("agy", &[], ""))
            .zip(sample_spec("agy", &["--extra"], ""))
            .map(|(((spec_a, spec_b), spec_c), spec_d)| {
                assert_eq!(
                    runner.run(&spec_a),
                    Ok(ProcessOutput::new(ProcessExit::SUCCESS, "first".to_owned(), String::new()))
                );
                assert_eq!(
                    runner.run(&spec_b),
                    Ok(ProcessOutput::new(
                        ProcessExit::Exited(ExitCode::const_new::<2>()),
                        String::new(),
                        "bad".to_owned()
                    ))
                );
                assert_eq!(
                    runner.run(&spec_c),
                    Err(ProcessError::IoFailed("pipe closed".to_owned()))
                );
                assert_eq!(runner.run(&spec_d), Err(ProcessError::NoScriptedResponse));
                assert_eq!(runner.remaining(), 0);
                assert_eq!(runner.recorded(), &[spec_a, spec_b, spec_c, spec_d]);
            });
        assert_eq!(checked, Some(()));

        let preloaded = FakeProcessRunner::with_responses([Ok(ProcessOutput::new(
            ProcessExit::SUCCESS,
            "pre".to_owned(),
            String::new(),
        ))]);
        assert_eq!(preloaded.remaining(), 1);
    }

    mod recorded_env_policies {
        use super::*;

        #[test]
        fn records_scoped_env_policies_in_call_order() {
            let mut runner = FakeProcessRunner::new();
            runner.push_stdout("one");
            runner.push_stdout("two");
            let policy_a = ChildEnvPolicy::network_proxy_and_ca();
            let policy_b = ChildEnvPolicy::codex_operational();
            let checked = sample_spec("curl", &[], "").zip(sample_spec("codex", &[], "")).map(
                |(spec_a, spec_b)| {
                    let out_a = runner.run_with_env_policy(&spec_a, &policy_a, None, None, None);
                    let out_b = runner.run_with_env_policy(&spec_b, &policy_b, None, None, None);
                    assert_eq!(
                        out_a.as_ref().ok().and_then(|o| o.as_ref()).map(|p| p.stdout.as_str()),
                        Some("one")
                    );
                    assert_eq!(
                        out_b.as_ref().ok().and_then(|o| o.as_ref()).map(|p| p.stdout.as_str()),
                        Some("two")
                    );
                    assert_eq!(runner.recorded_env_policies(), &[policy_a, policy_b]);
                },
            );
            assert_eq!(checked, Some(()));
        }
    }
}

#[path = "runner/boxed_spawned_process.rs"]
mod boxed_spawned_process;

mod process_failure {
    use super::super::{BoxedSpawnedProcess, ProcessFailure};
    use super::*;

    struct NoopHandle;

    impl SpawnedProcess for NoopHandle {
        fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
            Ok(None)
        }

        fn kill(&mut self) -> Result<(), ProcessError> {
            Ok(())
        }
    }

    mod from_error {
        use super::*;

        #[test]
        fn wraps_error_without_unconfirmed_stop_handle() {
            let terminal = ProcessFailure::from_error(ProcessError::NoScriptedResponse);
            assert!(matches!(terminal, ProcessFailure::Terminal(ProcessError::NoScriptedResponse)));
            let unconfirmed = ProcessFailure::from_error(ProcessError::UnconfirmedTermination(
                "still alive".to_owned(),
            ));
            assert!(matches!(
                unconfirmed,
                ProcessFailure::Unconfirmed {
                    error: ProcessError::UnconfirmedTermination(ref detail),
                    stop_handle: None,
                } if detail == "still alive"
            ));
        }

        #[test]
        fn failure_of_a_panicked_runner_never_confirms_a_stop() {
            let error = ProcessError::RunnerPanicked;
            let from_error = ProcessFailure::from_error(error.clone());

            assert!(from_error.confirm_stop().is_err_and(|run| run.error == error));
            assert!(ProcessFailure::Terminal(error).confirm_stop().is_err());
        }
    }

    mod with_unconfirmed_stop {
        use super::*;

        #[test]
        fn pairs_error_with_retained_stop_handle() {
            let err = ProcessError::IoFailed("pipe".to_owned());
            let failure = ProcessFailure::with_unconfirmed_stop(
                err.clone(),
                BoxedSpawnedProcess::new(Box::new(NoopHandle)),
            );
            assert!(matches!(
                failure,
                ProcessFailure::Unconfirmed { error, stop_handle: Some(_) } if error == err
            ));
        }
    }
}

#[path = "runner/shared_process_runner.rs"]
mod shared_process_runner;

#[path = "runner/process_runner.rs"]
mod process_runner;

#[path = "runner/process_spawner.rs"]
mod process_spawner;

#[path = "runner/spawned_process.rs"]
mod spawned_process;

mod managed_child_port {
    use super::*;

    struct DefaultManagedChild;

    impl ManagedChildPort for DefaultManagedChild {
        fn poll_leader_state(&mut self) -> std::io::Result<LeaderPollStatus> {
            Ok(LeaderPollStatus::Running)
        }

        fn try_wait_exit(&mut self) -> std::io::Result<Option<ProcessExit>> {
            Ok(None)
        }

        fn kill_process_group(&mut self) -> std::io::Result<GroupKillOutcome> {
            Ok(GroupKillOutcome::Signaled)
        }

        fn kill_direct_child(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    mod probe_group_has_only_zombies {
        use super::*;

        #[test]
        fn default_fails_closed_to_false() {
            let mut child = DefaultManagedChild;
            assert_eq!(child.probe_group_has_only_zombies().ok(), Some(false));
        }
    }

    mod probe_group_stopped {
        use super::*;

        #[test]
        fn default_fails_closed_with_unsupported_error() {
            let mut child = DefaultManagedChild;
            assert!(matches!(
                child.probe_group_stopped(),
                Err(ref err) if err.kind() == std::io::ErrorKind::Unsupported
            ));
        }
    }

    mod probe_reaped_group_absent {
        use super::*;

        #[test]
        fn default_fails_closed_with_unsupported_error() {
            let mut child = DefaultManagedChild;
            assert!(matches!(
                child.probe_reaped_group_absent(),
                Err(ref err) if err.kind() == std::io::ErrorKind::Unsupported
            ));
        }
    }
}

#[path = "runner/liveness_policy.rs"]
mod liveness_policy;

/// The launcher runs for real here. Only the cgroup filesystem is a fake: plain
/// files in a temporary directory, so these tests also run on macOS.
#[cfg(unix)]
#[path = "runner/spawn_in_cgroup_leaf.rs"]
mod spawn_in_cgroup_leaf;

#[cfg(unix)]
#[path = "runner/select_contained_runner.rs"]
mod select_contained_runner;

/// The thread of a call must say that it skipped the call. Otherwise that looks like a panic,
/// and the capacity of the `Job` is never freed.
#[test]
fn call_that_is_cancelled_before_its_thread_starts_is_a_confirmed_stop() {
    let checked = (|| -> Option<()> {
        let input = sample_spec("cli", &[], "")?;
        let (start_tx, start_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let mut start_rx = Some(start_rx);
        let mut threads = 0_u8;
        let mut spawner = ThreadedProcessSpawner::new(FakeProcessRunner::new());
        let mut handle = spawner
            .spawn_inner_with_thread_spawner(&input, None, None, None, None, &mut |task| {
                threads += 1;
                // The first thread only waits for the end of the second one, which makes the call.
                let gate = if threads == 2 { start_rx.take() } else { None };
                thread::Builder::new().spawn(move || {
                    if let Some(gate) = gate {
                        let _ = gate.recv();
                    }
                    task();
                })
            })
            .ok()?;
        assert!(handle.kill().is_err());
        assert_eq!(start_tx.send(()), Ok(()));

        let started = Instant::now();
        let mut status = handle.poll_stop_status();
        while status == ProcessStopStatus::StillRunning
            && started.elapsed() < Duration::from_secs(10)
        {
            thread::yield_now();
            status = handle.poll_stop_status();
        }
        assert!(status.is_confirmed(), "status: {status:?}");
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

/// The clock and the process control are injected, so each call to them may panic.
#[path = "runner/panicking_ports.rs"]
mod panicking_ports;

/// A kill that returned isn't a stop. Only the status of the handle can say that.
mod orphaned_process {
    use super::*;
    use crate::{BoxedSpawnedProcess, FailedTries, Orphan as _};

    struct Says {
        kill: Result<(), ProcessError>,
        status: fn() -> ProcessStopStatus,
        tried: bool,
        /// The other way to ask gives no answer.
        answers_after: FailedTries,
    }

    impl Says {
        fn asked(&self, failed: FailedTries) -> ProcessStopStatus {
            if self.tried && self.answers_after == failed {
                (self.status)()
            } else {
                ProcessStopStatus::Inconclusive
            }
        }
    }

    impl SpawnedProcess for Says {
        fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
            Ok(None)
        }

        fn kill(&mut self) -> Result<(), ProcessError> {
            self.tried = true;
            self.kill.clone()
        }

        fn poll_stop_status(&mut self) -> ProcessStopStatus {
            self.asked(FailedTries::Few)
        }

        fn poll_stop_status_after_kill_exhaustion(&mut self) -> ProcessStopStatus {
            self.asked(FailedTries::Many)
        }
    }

    #[test]
    fn has_stopped_only_if_its_status_says_so() {
        const fn witness() -> ConfirmedTermination {
            ConfirmedTermination::from_reaped_group(
                ContainmentTier::ProcessGroupOnly,
                SessionEscapeStatus::UnverifiedProcessGroupOnly,
            )
        }
        for kill in [Ok(()), Err(ProcessError::IoFailed("EPERM".to_owned()))] {
            for (status, has_stopped) in [
                ((|| ProcessStopStatus::StillRunning) as fn() -> ProcessStopStatus, false),
                (|| ProcessStopStatus::Inconclusive, false),
                (|| ProcessStopStatus::ConfirmedStopped(witness()), true),
                (
                    || ProcessStopStatus::ConfirmedWithOutput {
                        output: ProcessOutput::new(ProcessExit::SUCCESS, "answer", ""),
                        termination: witness(),
                    },
                    true,
                ),
            ] {
                for (answers_after, failed) in [
                    (FailedTries::Few, FailedTries::Few),
                    (FailedTries::Many, FailedTries::Many),
                    (FailedTries::Many, FailedTries::Few),
                ] {
                    let says = Says { kill: kill.clone(), status, tried: false, answers_after };
                    let mut orphan = BoxedSpawnedProcess::new(Box::new(says));
                    let expected = has_stopped && answers_after == failed;
                    let shown = format!("{kill:?} {:?} {answers_after:?} {failed:?}", status());
                    assert_eq!(orphan.try_confirm_stopped(failed), expected, "{shown}");
                }
            }
        }
    }
}

/// The end is told first. Then what the panic carries is dropped, which may panic as well.
#[test]
fn worker_is_reaped_though_the_payload_of_its_panic_panics() {
    use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
    use std::sync::mpsc;

    /// Notes whether the end was told before this is dropped, and then panics.
    struct PanicsWhenDropped {
        exited_rx: mpsc::Receiver<()>,
        was_told_tx: mpsc::Sender<bool>,
    }

    impl Drop for PanicsWhenDropped {
        fn drop(&mut self) {
            let _ = self.was_told_tx.send(self.exited_rx.try_recv().is_ok());
            resume_unwind(Box::new("planted panic of a payload"));
        }
    }

    let (handle_tx, handle_rx) = mpsc::channel();
    let (exited_tx, exited_rx) = mpsc::sync_channel(1);
    let (was_told_tx, was_told_rx) = mpsc::channel();
    let payload = PanicsWhenDropped { exited_rx, was_told_tx };
    let worker = std::thread::spawn(move || resume_unwind(Box::new(payload)));
    assert!(handle_tx.send(worker).is_ok());
    let reaped =
        catch_unwind(AssertUnwindSafe(|| super::reap_joined_worker(&handle_rx, &exited_tx)));
    assert!(reaped.is_ok());
    assert_eq!(was_told_rx.try_recv(), Ok(true));
}
