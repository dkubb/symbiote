use core::str::FromStr;
use std::collections::BTreeSet;
use std::sync::{Arc, Barrier, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use symbiote_runtime::{ClockPort, ManualClock, MonotonicInstant};

use crate::env_policy::{ChildEnvPolicy, OperationalEnvVarName, SecretEnvVarName};

use super::{
    ChildOutputStream, ChildStdinStream, CliTimeoutSecs, CommandArgs, CommandSpec, CommandStdin,
    ConfirmedTermination, ContainmentTier, DEFAULT_CLI_TIMEOUT_SECS, ExitCode, FailedProcessExit,
    FakeProcessRunner, GroupKillOutcome, GroupProbeStatus, LeaderPollStatus, MAX_CLI_TIMEOUT_SECS,
    MAX_COMMAND_ARGS, MAX_COMMAND_STDIN_BYTES, MAX_POSIX_PID, MAX_PROCESS_OUTPUT_BYTES,
    ManagedChildPort, NonZeroExitCode, OsProcessControl, PosixPid, ProcessControlPort,
    ProcessError, ProcessExit, ProcessOutput, ProcessRunner, ProcessSpawner, ProcessStopStatus,
    ProgramName, SessionEscapeStatus, SpawnedProcess, StdProcessRunner, StdinDeliveryState,
    TerminationProofBasis, ThreadedProcessSpawner, WorkingDir,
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
        assert_eq!(valid.as_ref().map(CommandArgs::as_slice), Ok(&["--sandbox".to_owned()][..]));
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
            assert_eq!(args.as_slice(), &["-q".to_owned(), "-sS".to_owned()]);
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

mod child_stdin_stream {
    use super::*;

    mod from_writer {
        use super::*;

        #[test]
        fn spawns_background_writer_for_payload() {
            let writer_stream = ChildStdinStream::from_writer(std::io::sink(), b"abc".to_vec());
            assert!(writer_stream.is_ok());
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

mod child_output_stream {
    use super::*;

    mod from_reader {
        use super::*;

        #[test]
        fn reads_bounded_cursor_stream() {
            let reader = ChildOutputStream::from_reader(std::io::Cursor::new(b"cursor".to_vec()));
            assert!(reader.is_ok());
            if let Ok(stream) = reader {
                let mut slot = stream.into_slot();
                let deadline = Instant::now() + Duration::from_secs(5);
                while slot.poll("stdout") == Ok(false) {
                    assert!(Instant::now() < deadline, "timed out reading cursor stream");
                    thread::sleep(Duration::from_millis(1));
                }
                assert_eq!(slot.into_bytes(), b"cursor");
            }
        }
    }

    mod ready {
        use super::*;

        #[test]
        fn buffers_within_limit_and_fails_closed_above_limit() {
            let ready = ChildOutputStream::ready(b"ok".to_vec());
            assert!(format!("{ready:?}").contains("buffered_bytes: 2"));

            // Exact MAX_PROCESS_OUTPUT_BYTES succeeds.
            let exact_ready = ChildOutputStream::ready(vec![b'a'; MAX_PROCESS_OUTPUT_BYTES]);
            assert!(format!("{exact_ready:?}").contains("has_error: false"));
            let mut exact_ready_slot = exact_ready.into_slot();
            assert_eq!(exact_ready_slot.poll("stdout"), Ok(true));
            assert_eq!(exact_ready_slot.into_bytes().len(), MAX_PROCESS_OUTPUT_BYTES);

            // Oversized ready stream fails closed without retaining oversized bytes.
            let over_ready = ChildOutputStream::ready(vec![b'a'; MAX_PROCESS_OUTPUT_BYTES + 1]);
            assert!(format!("{over_ready:?}").contains("has_error: true"));
            assert!(format!("{over_ready:?}").contains("buffered_bytes: 0"));
            let mut over_ready_slot = over_ready.into_slot();
            assert!(matches!(
                over_ready_slot.poll("stdout"),
                Err(ProcessError::IoFailed(ref detail)) if detail.contains("byte limit")
            ));
        }
    }

    mod ready_error {
        use super::*;

        #[test]
        fn marks_stream_as_failed_with_detail() {
            let err = ChildOutputStream::ready_error("read boom");
            assert!(format!("{err:?}").contains("has_error: true"));
            let mut slot = err.into_slot();
            assert!(matches!(
                slot.poll("stderr"),
                Err(ProcessError::IoFailed(ref detail)) if detail.contains("read boom")
            ));
        }
    }

    mod paired {
        use super::*;

        #[test]
        fn enforces_max_output_bytes_across_paired_chunks() {
            // Paired sender exceeding MAX_PROCESS_OUTPUT_BYTES across chunks fails closed,
            // closes the receiver, and latches the error on repeated polls.
            let (tx, paired) = ChildOutputStream::paired();
            assert!(tx.send_bytes(vec![b'b'; MAX_PROCESS_OUTPUT_BYTES]));
            assert!(tx.send_bytes(vec![b'c']));
            let mut paired_slot = paired.into_slot();
            assert!(matches!(
                paired_slot.poll("stderr"),
                Err(ProcessError::IoFailed(ref detail)) if detail.contains("byte limit")
            ));
            assert!(!tx.send_bytes(vec![b'd']));
            assert!(matches!(
                paired_slot.poll("stderr"),
                Err(ProcessError::IoFailed(ref detail)) if detail.contains("byte limit")
            ));
        }
    }

    #[test]
    fn covers_bounded_stream_reader_and_stdin_slot_error_branches() {
        use std::collections::VecDeque;
        use std::io;
        use std::sync::mpsc;

        use super::super::{StreamChunk, StreamSlot, StreamSlots, read_bounded_stream_chunks};

        struct ScriptedRead {
            steps: VecDeque<io::Result<Vec<u8>>>,
        }

        impl io::Read for ScriptedRead {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                match self.steps.pop_front() {
                    Some(Ok(data)) => {
                        let n = data.len().min(buf.len());
                        buf[..n].copy_from_slice(&data[..n]);
                        Ok(n)
                    }
                    Some(Err(err)) => Err(err),
                    None => Ok(0),
                }
            }
        }

        let (tx1, rx1) = mpsc::channel::<StreamChunk>();
        read_bounded_stream_chunks(
            ScriptedRead {
                steps: VecDeque::from([
                    Err(io::Error::new(io::ErrorKind::Interrupted, "retry")),
                    Ok(b"hi".to_vec()),
                ]),
            },
            16,
            &tx1,
        );
        assert!(matches!(rx1.try_recv(), Ok(StreamChunk::Data(ref b)) if b == b"hi"));
        assert!(matches!(rx1.try_recv(), Ok(StreamChunk::Eof)));

        let (tx2, rx2) = mpsc::channel::<StreamChunk>();
        read_bounded_stream_chunks(
            ScriptedRead { steps: VecDeque::from([Ok(b"12345".to_vec())]) },
            4,
            &tx2,
        );
        assert!(
            matches!(rx2.try_recv(), Ok(StreamChunk::Err(ref e)) if e.kind() == io::ErrorKind::InvalidData)
        );

        let (tx3, rx3) = mpsc::channel::<StreamChunk>();
        drop(rx3);
        read_bounded_stream_chunks(
            ScriptedRead { steps: VecDeque::from([Ok(b"drop".to_vec())]) },
            16,
            &tx3,
        );

        let (tx4, rx4) = mpsc::channel::<StreamChunk>();
        read_bounded_stream_chunks(
            ScriptedRead { steps: VecDeque::from([Err(io::Error::other("read-fail"))]) },
            16,
            &tx4,
        );
        assert!(matches!(rx4.try_recv(), Ok(StreamChunk::Err(_))));

        let mut slots_bp = StreamSlots {
            stdin: Some(StreamSlot::Ready(Err(io::Error::new(io::ErrorKind::BrokenPipe, "bp")))),
            stdout: None,
            stderr: None,
        };
        assert!(matches!(slots_bp.poll_all(), Ok(status) if status.all_ready()));

        let (stx, srx) = mpsc::sync_channel::<io::Result<()>>(1);
        drop(stx.send(Err(io::Error::other("write-fail"))));
        let mut slots_err = StreamSlots {
            stdin: Some(StreamSlot::Pending { rx: srx, _wanted: None }),
            stdout: None,
            stderr: None,
        };
        assert!(matches!(slots_err.poll_all(), Err(ProcessError::IoFailed(_))));

        let (dtx, drx) = mpsc::sync_channel::<io::Result<()>>(1);
        drop(dtx);
        let mut slots_disc = StreamSlots {
            stdin: Some(StreamSlot::Pending { rx: drx, _wanted: None }),
            stdout: None,
            stderr: None,
        };
        assert!(matches!(slots_disc.poll_all(), Err(ProcessError::IoFailed(_))));
    }

    #[test]
    fn outputs_are_ready_only_after_both_streams_ended() {
        use std::sync::mpsc;

        use super::super::{OutputStreamSlot, StreamChunk, StreamSlots};

        for stderr_ends_first in [false, true] {
            let (stdout_tx, stdout_rx) = mpsc::channel::<StreamChunk>();
            let (stderr_tx, stderr_rx) = mpsc::channel::<StreamChunk>();
            let mut slots = StreamSlots {
                stdin: None,
                stdout: Some(OutputStreamSlot::pending(stdout_rx)),
                stderr: Some(OutputStreamSlot::pending(stderr_rx)),
            };
            let mut senders = [stdout_tx, stderr_tx];
            if stderr_ends_first {
                senders.reverse();
            }

            assert!(matches!(slots.poll_all(), Ok(status) if !status.all_ready()));
            assert!(senders[0].send(StreamChunk::Eof).is_ok());
            assert!(matches!(slots.poll_all(), Ok(status) if !status.all_ready()));
            assert!(senders[1].send(StreamChunk::Eof).is_ok());
            assert!(matches!(slots.poll_all(), Ok(status) if status.all_ready()));
        }
    }
}

mod os_process_control {
    use super::*;

    struct DefaultTraitChild;
    impl ManagedChildPort for DefaultTraitChild {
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

    struct FullTierDefaultChild;
    impl ManagedChildPort for FullTierDefaultChild {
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
        fn containment_tier(&self) -> ContainmentTier {
            ContainmentTier::FullContainment
        }
    }

    struct DefaultTraitControl;
    impl ProcessControlPort for DefaultTraitControl {
        type Child = DefaultTraitChild;
        fn spawn_child(
            &mut self,
            _spec: &CommandSpec,
            _env_policy: &ChildEnvPolicy,
        ) -> std::io::Result<Self::Child> {
            Ok(DefaultTraitChild)
        }
        fn start_stdin(
            &mut self,
            _child: &mut Self::Child,
            _stdin: &CommandStdin,
        ) -> std::io::Result<Option<ChildStdinStream>> {
            Ok(None)
        }
        fn start_stdout(
            &mut self,
            _child: &mut Self::Child,
        ) -> std::io::Result<Option<ChildOutputStream>> {
            Ok(None)
        }
        fn start_stderr(
            &mut self,
            _child: &mut Self::Child,
        ) -> std::io::Result<Option<ChildOutputStream>> {
            Ok(None)
        }
    }

    mod new {
        use super::*;

        #[test]
        fn constructs_default_os_process_control_without_cgroup_root() {
            let control = OsProcessControl::new();
            assert_eq!(control, OsProcessControl::new());
            assert_eq!(control.cgroup_v2_root(), None);
        }
    }

    mod with_cgroup_v2_root {
        use super::*;

        #[test]
        fn configures_explicit_cgroup_v2_root() {
            if let Ok(root) = crate::cgroup::CgroupV2Root::try_new("/sys/fs/cgroup/symbiote-test") {
                let with_root = OsProcessControl::with_cgroup_v2_root(root.clone());
                assert_eq!(with_root.cgroup_v2_root(), Some(&root));
            }
        }
    }

    mod cgroup_v2_root {
        use super::*;

        #[test]
        fn returns_none_by_default_and_some_when_configured() {
            assert_eq!(OsProcessControl::new().cgroup_v2_root(), None);
            if let Ok(root) = crate::cgroup::CgroupV2Root::try_new("/sys/fs/cgroup/symbiote-test") {
                let with_root = OsProcessControl::with_cgroup_v2_root(root.clone());
                assert_eq!(with_root.cgroup_v2_root(), Some(&root));
            }
        }
    }

    mod process_control_port {
        use super::*;

        mod containment_tier {
            use super::*;

            #[test]
            fn reports_process_group_only_without_active_linux_cgroup() {
                assert_eq!(
                    OsProcessControl::new().containment_tier(),
                    ContainmentTier::ProcessGroupOnly
                );
                if let Ok(root) =
                    crate::cgroup::CgroupV2Root::try_new("/sys/fs/cgroup/symbiote-test")
                {
                    let with_root = OsProcessControl::with_cgroup_v2_root(root);
                    assert_eq!(with_root.containment_tier(), ContainmentTier::ProcessGroupOnly);
                }
            }
        }

        mod spawn_child {
            use super::*;

            #[test]
            fn spawns_os_managed_child_and_reaps_cleanly() {
                let mut control = OsProcessControl::new();
                let checked = sample_spec("/bin/sh", &["-c", "printf ok"], "").map(|spec| {
                    let mut child = control.spawn_child(&spec, &ChildEnvPolicy::minimal())?;
                    assert!(format!("{child:?}").contains("OsManagedChild"));
                    let clock = ManualClock::new();
                    super::super::super::super::kill_and_reap(&mut child, &clock);
                    Ok::<(), std::io::Error>(())
                });
                assert!(matches!(checked, Some(Ok(()))));
            }
        }

        mod start_stdin {
            use super::*;

            #[test]
            fn returns_none_for_empty_stdin_idempotently() {
                let mut control = OsProcessControl::new();
                let checked = sample_spec("/bin/sh", &["-c", "printf ok"], "").map(|spec| {
                    let mut child = control.spawn_child(&spec, &ChildEnvPolicy::minimal())?;
                    assert!(control.start_stdin(&mut child, &spec.stdin)?.is_none());
                    assert!(control.start_stdin(&mut child, &spec.stdin)?.is_none());
                    let clock = ManualClock::new();
                    super::super::super::super::kill_and_reap(&mut child, &clock);
                    Ok::<(), std::io::Error>(())
                });
                assert!(matches!(checked, Some(Ok(()))));
            }
        }

        mod start_stdout {
            use super::*;

            #[test]
            fn takes_stdout_pipe_once_idempotently() {
                let mut control = OsProcessControl::new();
                let checked = sample_spec("/bin/sh", &["-c", "printf ok"], "").map(|spec| {
                    let mut child = control.spawn_child(&spec, &ChildEnvPolicy::minimal())?;
                    assert!(control.start_stdout(&mut child)?.is_some());
                    assert!(control.start_stdout(&mut child)?.is_none());
                    let clock = ManualClock::new();
                    super::super::super::super::kill_and_reap(&mut child, &clock);
                    Ok::<(), std::io::Error>(())
                });
                assert!(matches!(checked, Some(Ok(()))));
            }
        }

        mod start_stderr {
            use super::*;

            #[test]
            fn takes_stderr_pipe_once_idempotently() {
                let mut control = OsProcessControl::new();
                let checked = sample_spec("/bin/sh", &["-c", "printf ok"], "").map(|spec| {
                    let mut child = control.spawn_child(&spec, &ChildEnvPolicy::minimal())?;
                    assert!(control.start_stderr(&mut child)?.is_some());
                    assert!(control.start_stderr(&mut child)?.is_none());
                    let clock = ManualClock::new();
                    super::super::super::super::kill_and_reap(&mut child, &clock);
                    Ok::<(), std::io::Error>(())
                });
                assert!(matches!(checked, Some(Ok(()))));
            }
        }
    }

    #[test]
    fn spawns_child_and_takes_pipes_idempotently() {
        let mut control = OsProcessControl::new();
        assert_eq!(control, OsProcessControl::new());
        assert_eq!(control.cgroup_v2_root(), None);
        assert_eq!(control.containment_tier(), ContainmentTier::ProcessGroupOnly);

        let checked = sample_spec("/bin/sh", &["-c", "printf ok"], "").map(|spec| {
            let mut child = control.spawn_child(&spec, &ChildEnvPolicy::minimal())?;
            assert!(format!("{child:?}").contains("OsManagedChild"));
            assert!(child.adopt_orphan_on_drop());
            assert_eq!(child.containment_tier(), ContainmentTier::ProcessGroupOnly);
            assert_eq!(
                child.session_escape_status(),
                SessionEscapeStatus::UnverifiedProcessGroupOnly
            );
            assert!(control.start_stdin(&mut child, &spec.stdin)?.is_none());
            assert!(control.start_stdin(&mut child, &spec.stdin)?.is_none());
            assert!(control.start_stdout(&mut child)?.is_some());
            assert!(control.start_stdout(&mut child)?.is_none());
            assert!(control.start_stderr(&mut child)?.is_some());
            assert!(control.start_stderr(&mut child)?.is_none());
            let clock = ManualClock::new();
            super::super::kill_and_reap(&mut child, &clock);
            assert_eq!(child.probe_reaped_group_absent().ok(), Some(true));
            Ok::<(), std::io::Error>(())
        });
        assert!(matches!(checked, Some(Ok(()))));
    }

    #[test]
    fn default_port_and_child_methods_fail_closed_and_retain_cgroup_root() {
        assert_eq!(DefaultTraitControl.containment_tier(), ContainmentTier::ProcessGroupOnly);

        if let Ok(root) = crate::cgroup::CgroupV2Root::try_new("/sys/fs/cgroup/symbiote-test") {
            let with_root = OsProcessControl::with_cgroup_v2_root(root.clone());
            assert_eq!(with_root.cgroup_v2_root(), Some(&root));
            assert_eq!(with_root.containment_tier(), ContainmentTier::ProcessGroupOnly);
        }

        let mut default_child = DefaultTraitChild;
        assert_eq!(default_child.probe_group_has_only_zombies().ok(), Some(false));
        assert!(matches!(
            default_child.probe_group_stopped(),
            Err(ref err) if err.kind() == std::io::ErrorKind::Unsupported
        ));
        assert!(matches!(
            default_child.probe_reaped_group_absent(),
            Err(ref err) if err.kind() == std::io::ErrorKind::Unsupported
        ));
        assert!(default_child.adopt_orphan_on_drop());
        assert_eq!(default_child.containment_tier(), ContainmentTier::ProcessGroupOnly);
        assert_eq!(
            default_child.session_escape_status(),
            SessionEscapeStatus::UnverifiedProcessGroupOnly
        );
        assert!(default_child.finalize_containment().is_ok());

        let full_default = FullTierDefaultChild;
        assert_eq!(full_default.containment_tier(), ContainmentTier::FullContainment);
        assert_eq!(full_default.session_escape_status(), SessionEscapeStatus::Contained);
        assert_eq!(
            ToggleTierChild { full: true }.session_escape_status(),
            SessionEscapeStatus::Contained
        );
        assert_eq!(
            ToggleTierChild { full: false }.session_escape_status(),
            SessionEscapeStatus::UnverifiedProcessGroupOnly
        );
    }

    struct ToggleTierChild {
        full: bool,
    }

    impl ManagedChildPort for ToggleTierChild {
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
        fn containment_tier(&self) -> ContainmentTier {
            if self.full {
                ContainmentTier::FullContainment
            } else {
                ContainmentTier::ProcessGroupOnly
            }
        }
    }

    #[test]
    fn covers_process_group_parsers_and_safe_unix_error_paths() {
        #[cfg(target_os = "macos")]
        use super::super::process_group_has_only_zombies;
        use super::super::{
            parse_ps_group_has_only_zombies, parse_ps_group_stop_state, parse_ps_leader_is_zombie,
            parse_ps_linux_is_waitable_zombie,
        };
        #[cfg(unix)]
        use super::super::{
            probe_leader_is_zombie, probe_process_group_stopped,
            process_group_is_absent_via_kill_zero,
        };

        assert_eq!(parse_ps_group_has_only_zombies("\n  \n10 10 Z\n", 10), Some(true));
        assert_eq!(parse_ps_group_has_only_zombies("abc 10 Z\n", 10), None);
        assert_eq!(parse_ps_group_has_only_zombies("10\n", 10), None);
        assert_eq!(parse_ps_group_has_only_zombies("10 abc Z\n", 10), None);
        assert_eq!(parse_ps_group_has_only_zombies("10 10\n", 10), None);
        assert_eq!(parse_ps_group_has_only_zombies("10 10 Z extra\n", 10), None);

        assert_eq!(
            parse_ps_group_stop_state("\n  \n10 10 Z\n", 10),
            Some(GroupProbeStatus::NoLiveMembers)
        );
        assert_eq!(parse_ps_group_stop_state("abc 10 Z\n", 10), None);
        assert_eq!(parse_ps_group_stop_state("10\n", 10), None);
        assert_eq!(parse_ps_group_stop_state("10 abc Z\n", 10), None);
        assert_eq!(parse_ps_group_stop_state("10 10\n", 10), None);
        assert_eq!(parse_ps_group_stop_state("10 10 Z extra\n", 10), None);

        assert_eq!(parse_ps_leader_is_zombie("Z\nS\n"), None);
        assert_eq!(parse_ps_linux_is_waitable_zombie("\n  \nZ 1\n"), Some(true));
        assert_eq!(parse_ps_linux_is_waitable_zombie("Z 1\nS 1\n"), None);
        assert_eq!(parse_ps_linux_is_waitable_zombie("Z 1 extra\n"), None);

        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt as _;
            use std::process::{Command, Stdio};

            let nonexistent_pid = PosixPid::MAX;
            assert!(probe_leader_is_zombie(nonexistent_pid).is_err());
            assert_eq!(
                probe_process_group_stopped(nonexistent_pid).ok(),
                Some(GroupProbeStatus::NoLiveMembers)
            );
            #[cfg(target_os = "macos")]
            assert_eq!(process_group_has_only_zombies(nonexistent_pid).ok(), Some(false));

            let spawned = Command::new("/bin/sleep")
                .arg("5")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .process_group(0)
                .spawn();
            assert!(spawned.is_ok());
            if let Ok(mut child) = spawned {
                let pgid = PosixPid::try_from_u32(child.id());
                assert!(pgid.is_some());
                if let Some(pgid) = pgid {
                    assert_eq!(process_group_is_absent_via_kill_zero(pgid).ok(), Some(false));
                }
                drop(child.kill());
                drop(child.wait());
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn classifies_kill_outputs_and_validates_child_posix_pids() {
        assert_eq!(super::super::parse_child_posix_pid(42).ok(), Some(PosixPid::const_new::<42>()));
        assert_eq!(super::super::parse_child_posix_pid(MAX_POSIX_PID).ok(), Some(PosixPid::MAX));
        assert_eq!(
            super::super::parse_child_posix_pid(0).err().map(|err| err.kind()),
            Some(std::io::ErrorKind::InvalidInput)
        );
        assert_eq!(
            super::super::parse_child_posix_pid(u32::MAX).err().map(|err| err.kind()),
            Some(std::io::ErrorKind::InvalidInput)
        );

        assert_eq!(
            super::super::classify_kill_output(true, "").ok(),
            Some(GroupKillOutcome::Signaled)
        );
        assert_eq!(
            super::super::classify_kill_output(false, "kill: -99: No such process\n").ok(),
            Some(GroupKillOutcome::NoSuchProcessGroup)
        );
        assert_eq!(
            super::super::classify_kill_output(false, "kill: -1: Operation not permitted\n").ok(),
            Some(GroupKillOutcome::PermissionDenied)
        );
        assert!(super::super::classify_kill_output(false, "kill: invalid signal\n").is_err());

        assert_eq!(super::super::classify_kill_zero_output(true, "").ok(), Some(false));
        assert_eq!(
            super::super::classify_kill_zero_output(false, "kill: -99: No such process\n").ok(),
            Some(true)
        );
        assert!(
            super::super::classify_kill_zero_output(false, "kill: -1: Operation not permitted\n")
                .is_err()
        );
    }

    #[cfg(unix)]
    #[test]
    fn resolves_macos_group_probe_across_ps_and_kill_zero_outcomes() {
        use std::io;

        assert_eq!(
            super::super::resolve_macos_group_probe(true, "42 42 Z+\n", 42, &mut || Ok(false)).ok(),
            Some(GroupProbeStatus::NoLiveMembers)
        );
        assert_eq!(
            super::super::resolve_macos_group_probe(true, "42 42 S+\n", 42, &mut || Ok(true)).ok(),
            Some(GroupProbeStatus::LiveMembersRemain)
        );
        assert!(
            super::super::resolve_macos_group_probe(true, "malformed\n", 42, &mut || Ok(true))
                .is_err()
        );
        assert_eq!(
            super::super::resolve_macos_group_probe(false, "", 42, &mut || Ok(true)).ok(),
            Some(GroupProbeStatus::NoLiveMembers)
        );
        assert!(super::super::resolve_macos_group_probe(false, "", 42, &mut || Ok(false)).is_err());
        assert!(
            super::super::resolve_macos_group_probe(false, "", 42, &mut || {
                Err(io::Error::other("kill-zero-io-error"))
            })
            .is_err()
        );
    }

    #[test]
    fn posix_pid_accepts_signed_range_and_rejects_zero_or_overflow() {
        assert_eq!(PosixPid::try_from_u32(0), None);
        assert_eq!(PosixPid::try_from_u32(MAX_POSIX_PID + 1), None);
        assert_eq!(PosixPid::try_from_u32(u32::MAX), None);
        assert_eq!(PosixPid::try_from_u32(1).map(PosixPid::as_u32), Some(1));
        assert_eq!(PosixPid::const_new::<42>().as_u32(), 42);
        assert_eq!(
            PosixPid::try_from_u32(MAX_POSIX_PID).map(PosixPid::as_u32),
            Some(MAX_POSIX_PID)
        );
        assert_eq!(PosixPid::MAX.as_u32(), MAX_POSIX_PID);
    }
}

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

mod os_managed_child {
    use super::*;

    fn spawn_sleep_child() -> Option<crate::runner::OsManagedChild> {
        let mut control = OsProcessControl::new();
        let spec = sample_spec("/bin/sh", &["-c", "exec sleep 30"], "")?;
        control.spawn_child(&spec, &ChildEnvPolicy::minimal()).ok()
    }

    mod managed_child_port {
        use super::*;

        mod poll_leader_state {
            use super::*;

            #[test]
            fn observes_running_while_active_and_reaps_cleanly() {
                let child = spawn_sleep_child();
                assert!(child.is_some());
                if let Some(mut child) = child {
                    assert_eq!(child.poll_leader_state().ok(), Some(LeaderPollStatus::Running));
                    let clock = ManualClock::new();
                    super::super::super::super::kill_and_reap(&mut child, &clock);
                    assert_eq!(child.probe_reaped_group_absent().ok(), Some(true));
                }
            }
        }

        mod try_wait_exit {
            use super::*;

            #[test]
            fn returns_none_while_running_and_exit_after_kill() {
                let child = spawn_sleep_child();
                assert!(child.is_some());
                if let Some(mut child) = child {
                    assert_eq!(child.try_wait_exit().ok(), Some(None));
                    drop(child.kill_direct_child());
                    let deadline = Instant::now() + Duration::from_secs(5);
                    let mut exited = None;
                    while Instant::now() < deadline {
                        if let Ok(Some(exit)) = child.try_wait_exit() {
                            exited = Some(exit);
                            break;
                        }
                        thread::sleep(Duration::from_millis(5));
                    }
                    assert!(exited.is_some());
                }
            }
        }

        mod kill_process_group {
            use super::*;

            #[test]
            fn signals_active_process_group() {
                let child = spawn_sleep_child();
                assert!(child.is_some());
                if let Some(mut child) = child {
                    let outcome = child.kill_process_group();
                    assert!(outcome.is_ok());
                    let clock = ManualClock::new();
                    super::super::super::super::kill_and_reap(&mut child, &clock);
                }
            }
        }

        mod kill_direct_child {
            use super::*;

            #[test]
            fn kills_direct_child_without_error() {
                let child = spawn_sleep_child();
                assert!(child.is_some());
                if let Some(mut child) = child {
                    assert!(child.kill_direct_child().is_ok());
                    let clock = ManualClock::new();
                    super::super::super::super::kill_and_reap(&mut child, &clock);
                }
            }
        }

        mod probe_group_has_only_zombies {
            use super::*;

            #[test]
            fn probes_running_group_without_claiming_only_zombies() {
                let child = spawn_sleep_child();
                assert!(child.is_some());
                if let Some(mut child) = child {
                    assert_eq!(child.probe_group_has_only_zombies().ok(), Some(false));
                    let clock = ManualClock::new();
                    super::super::super::super::kill_and_reap(&mut child, &clock);
                }
            }
        }

        mod probe_group_stopped {
            use super::*;

            #[test]
            fn observes_live_members_then_no_live_members_after_reap() {
                let child = spawn_sleep_child();
                assert!(child.is_some());
                if let Some(mut child) = child {
                    assert_eq!(
                        child.probe_group_stopped().ok(),
                        Some(GroupProbeStatus::LiveMembersRemain)
                    );
                    let clock = ManualClock::new();
                    super::super::super::super::kill_and_reap(&mut child, &clock);
                    assert_eq!(
                        child.probe_group_stopped().ok(),
                        Some(GroupProbeStatus::NoLiveMembers)
                    );
                }
            }
        }

        mod probe_reaped_group_absent {
            use super::*;

            #[test]
            fn reports_present_while_running_and_absent_after_reap() {
                let child = spawn_sleep_child();
                assert!(child.is_some());
                if let Some(mut child) = child {
                    assert_eq!(child.probe_reaped_group_absent().ok(), Some(false));
                    let clock = ManualClock::new();
                    super::super::super::super::kill_and_reap(&mut child, &clock);
                    assert_eq!(child.probe_reaped_group_absent().ok(), Some(true));
                }
            }
        }

        mod containment_tier {
            use super::*;

            #[test]
            fn reports_process_group_only_without_cgroup_leaf() {
                let child = spawn_sleep_child();
                assert!(child.is_some());
                if let Some(mut child) = child {
                    assert_eq!(child.containment_tier(), ContainmentTier::ProcessGroupOnly);
                    let clock = ManualClock::new();
                    super::super::super::super::kill_and_reap(&mut child, &clock);
                }
            }
        }

        mod finalize_containment {
            use super::*;

            #[test]
            fn succeeds_for_process_group_only_child() {
                let child = spawn_sleep_child();
                assert!(child.is_some());
                if let Some(mut child) = child {
                    let clock = ManualClock::new();
                    super::super::super::super::kill_and_reap(&mut child, &clock);
                    assert!(child.finalize_containment().is_ok());
                }
            }
        }
    }
}

mod std_process_runner {
    use super::*;

    mod containment_tier {
        use std::collections::VecDeque;

        use super::*;

        struct ContainmentTestChild {
            tier: ContainmentTier,
            escape: SessionEscapeStatus,
            polls: VecDeque<std::io::Result<LeaderPollStatus>>,
            waits: VecDeque<std::io::Result<Option<ProcessExit>>>,
            probes: VecDeque<std::io::Result<GroupProbeStatus>>,
            absent: VecDeque<std::io::Result<bool>>,
            finalize: VecDeque<std::io::Result<()>>,
        }

        impl ManagedChildPort for ContainmentTestChild {
            fn poll_leader_state(&mut self) -> std::io::Result<LeaderPollStatus> {
                self.polls.pop_front().unwrap_or(Ok(LeaderPollStatus::Running))
            }
            fn try_wait_exit(&mut self) -> std::io::Result<Option<ProcessExit>> {
                self.waits.pop_front().unwrap_or(Ok(Some(ProcessExit::SUCCESS)))
            }
            fn kill_process_group(&mut self) -> std::io::Result<GroupKillOutcome> {
                Ok(GroupKillOutcome::Signaled)
            }
            fn kill_direct_child(&mut self) -> std::io::Result<()> {
                Ok(())
            }
            fn probe_group_stopped(&mut self) -> std::io::Result<GroupProbeStatus> {
                self.probes.pop_front().unwrap_or(Ok(GroupProbeStatus::NoLiveMembers))
            }
            fn probe_reaped_group_absent(&mut self) -> std::io::Result<bool> {
                self.absent.pop_front().unwrap_or(Ok(true))
            }
            fn adopt_orphan_on_drop(&self) -> bool {
                false
            }
            fn containment_tier(&self) -> ContainmentTier {
                self.tier
            }
            fn session_escape_status(&self) -> SessionEscapeStatus {
                self.escape
            }
            fn finalize_containment(&mut self) -> std::io::Result<()> {
                self.finalize.pop_front().unwrap_or(Ok(()))
            }
        }

        struct ContainmentTestControl {
            tier: ContainmentTier,
            children: VecDeque<ContainmentTestChild>,
        }

        impl ProcessControlPort for ContainmentTestControl {
            type Child = ContainmentTestChild;

            fn containment_tier(&self) -> ContainmentTier {
                self.tier
            }

            fn spawn_child(
                &mut self,
                _spec: &CommandSpec,
                _env_policy: &ChildEnvPolicy,
            ) -> std::io::Result<Self::Child> {
                self.children
                    .pop_front()
                    .ok_or_else(|| std::io::Error::other("no containment test child"))
            }

            fn start_stdin(
                &mut self,
                _child: &mut Self::Child,
                _stdin: &CommandStdin,
            ) -> std::io::Result<Option<ChildStdinStream>> {
                Ok(None)
            }

            fn start_stdout(
                &mut self,
                _child: &mut Self::Child,
            ) -> std::io::Result<Option<ChildOutputStream>> {
                Ok(Some(ChildOutputStream::ready(b"ok".to_vec())))
            }

            fn start_stderr(
                &mut self,
                _child: &mut Self::Child,
            ) -> std::io::Result<Option<ChildOutputStream>> {
                Ok(Some(ChildOutputStream::ready(Vec::new())))
            }
        }

        #[test]
        fn forwards_process_control_port_containment_tier_and_finalizes_full_containment() {
            let default_runner = StdProcessRunner::new();
            assert_eq!(default_runner.containment_tier(), ContainmentTier::ProcessGroupOnly);

            let Some(spec) = sample_spec("contained-cli", &[], "") else {
                return;
            };

            let c1 = ContainmentTestChild {
                tier: ContainmentTier::FullContainment,
                escape: SessionEscapeStatus::Contained,
                polls: VecDeque::from([Ok(LeaderPollStatus::Running)]),
                waits: VecDeque::from([Ok(Some(ProcessExit::Signaled))]),
                probes: VecDeque::from([Ok(GroupProbeStatus::NoLiveMembers)]),
                absent: VecDeque::new(),
                finalize: VecDeque::from([
                    Err(std::io::Error::other("leaf busy 1")),
                    Err(std::io::Error::other("leaf busy 2")),
                    Ok(()),
                ]),
            };
            let c2 = ContainmentTestChild {
                tier: ContainmentTier::FullContainment,
                escape: SessionEscapeStatus::Contained,
                polls: VecDeque::from([Ok(LeaderPollStatus::Reaped(ProcessExit::SUCCESS))]),
                waits: VecDeque::new(),
                probes: VecDeque::new(),
                absent: VecDeque::new(),
                finalize: VecDeque::from([Err(std::io::Error::other("cleanup busy")), Ok(())]),
            };
            let control = ContainmentTestControl {
                tier: ContainmentTier::FullContainment,
                children: VecDeque::from([c1, c2]),
            };
            let mut runner = StdProcessRunner::with_clock_control_and_timeout(
                Arc::new(ManualClock::new()),
                control,
                CliTimeoutSecs::const_new::<5>(),
            );
            assert_eq!(runner.containment_tier(), ContainmentTier::FullContainment);

            if let Ok(mut h1) = runner.spawn(&spec) {
                assert!(h1.kill().is_err());
                assert_eq!(h1.poll_stop_status(), ProcessStopStatus::Inconclusive);
                assert_eq!(
                    h1.poll_stop_status(),
                    ProcessStopStatus::ConfirmedStopped(
                        ConfirmedTermination::from_cgroup_v2_reaped()
                    )
                );
            }

            if let Ok(mut h2) = runner.spawn(&spec) {
                assert!(h2.try_wait().is_err());
                assert_eq!(
                    h2.try_wait(),
                    Ok(Some(
                        ProcessOutput::new(ProcessExit::SUCCESS, "ok", "")
                            .with_containment_tier(ContainmentTier::FullContainment)
                    ))
                );
            }
        }

        #[test]
        fn finalizes_restricted_and_post_reap_abort_paths_fail_closed() {
            let Some(spec) = sample_spec("contained-cli", &[], "") else {
                return;
            };

            let c3 = ContainmentTestChild {
                tier: ContainmentTier::ProcessGroupOnly,
                escape: SessionEscapeStatus::EscapeDetected,
                polls: VecDeque::from([Ok(LeaderPollStatus::Running)]),
                waits: VecDeque::from([Ok(Some(ProcessExit::Signaled))]),
                probes: VecDeque::from([Ok(GroupProbeStatus::RestrictedVisibility)]),
                absent: VecDeque::from([Ok(true), Ok(true), Ok(true)]),
                finalize: VecDeque::from([
                    Err(std::io::Error::other("absent cleanup busy 1")),
                    Err(std::io::Error::other("absent cleanup busy 2")),
                    Ok(()),
                ]),
            };
            let c4 = ContainmentTestChild {
                tier: ContainmentTier::FullContainment,
                escape: SessionEscapeStatus::Contained,
                polls: VecDeque::from([Ok(LeaderPollStatus::Reaped(ProcessExit::SUCCESS))]),
                waits: VecDeque::new(),
                probes: VecDeque::new(),
                absent: VecDeque::new(),
                finalize: VecDeque::from([
                    Err(std::io::Error::other("abort cleanup busy")),
                    Ok(()),
                ]),
            };
            let c5 = ContainmentTestChild {
                tier: ContainmentTier::FullContainment,
                escape: SessionEscapeStatus::Contained,
                polls: VecDeque::from([Ok(LeaderPollStatus::Running)]),
                waits: VecDeque::from([
                    Err(std::io::Error::other("transient reap err")),
                    Ok(Some(ProcessExit::Signaled)),
                ]),
                probes: VecDeque::from([
                    Ok(GroupProbeStatus::NoLiveMembers),
                    Ok(GroupProbeStatus::NoLiveMembers),
                ]),
                absent: VecDeque::new(),
                finalize: VecDeque::from([
                    Err(std::io::Error::other("busy after group kill")),
                    Ok(()),
                ]),
            };
            let control = ContainmentTestControl {
                tier: ContainmentTier::FullContainment,
                children: VecDeque::from([c3, c4, c5]),
            };
            let mut runner = StdProcessRunner::with_clock_control_and_timeout(
                Arc::new(ManualClock::new()),
                control,
                CliTimeoutSecs::const_new::<5>(),
            );

            if let Ok(mut h3) = runner.spawn(&spec) {
                assert!(h3.kill().is_err());
                assert_eq!(h3.poll_stop_status(), ProcessStopStatus::Inconclusive);
                let status = h3.poll_stop_status();
                assert_eq!(
                    status.termination().map(ConfirmedTermination::basis),
                    Some(TerminationProofBasis::LeaderReapedGroupAbsent)
                );
                assert_eq!(
                    status.termination().map(ConfirmedTermination::escape_status),
                    Some(SessionEscapeStatus::EscapeDetected)
                );
            }

            if let Ok(mut h4) = runner.spawn(&spec) {
                assert!(h4.try_wait().is_err());
                assert_eq!(h4.kill(), Ok(()));
                assert_eq!(
                    h4.poll_stop_status().termination().map(ConfirmedTermination::basis),
                    Some(TerminationProofBasis::CgroupV2Empty)
                );
            }

            if let Ok(mut h5) = runner.spawn(&spec) {
                assert!(h5.kill().is_err());
                assert!(h5.kill().is_err());
                assert_eq!(h5.kill(), Ok(()));
                assert_eq!(
                    h5.poll_stop_status().termination().map(ConfirmedTermination::basis),
                    Some(TerminationProofBasis::CgroupV2Empty)
                );
            }
        }
    }

    mod new {
        use super::*;

        #[test]
        fn constructs_default_runner() {
            let runner = StdProcessRunner::new();
            assert_eq!(runner, StdProcessRunner::new());
            assert_eq!(runner.timeout(), CliTimeoutSecs::DEFAULT);
            assert_eq!(runner.env_policy(), &ChildEnvPolicy::minimal());
        }
    }

    mod with_clock {
        use super::*;

        #[test]
        fn wires_custom_clock_with_default_timeout() {
            let runner = StdProcessRunner::with_clock(ManualClock::new());
            assert_eq!(runner.timeout(), CliTimeoutSecs::DEFAULT);
            assert_eq!(runner.clock().now(), MonotonicInstant::ZERO);
        }
    }

    mod with_clock_and_timeout {
        use super::*;

        #[test]
        fn wires_custom_clock_and_explicit_timeout() {
            let runner = StdProcessRunner::with_clock_and_timeout(
                ManualClock::new(),
                CliTimeoutSecs::const_new::<5>(),
            );
            assert_eq!(runner.timeout(), CliTimeoutSecs::const_new::<5>());
            assert_eq!(runner.clock().now(), MonotonicInstant::ZERO);
            assert_eq!(runner.env_policy(), &ChildEnvPolicy::minimal());
        }
    }

    mod with_timeout {
        use super::*;

        #[test]
        fn overrides_default_timeout() {
            let custom = StdProcessRunner::new().with_timeout(CliTimeoutSecs::const_new::<15>());
            assert_eq!(custom.timeout(), CliTimeoutSecs::const_new::<15>());
        }
    }

    mod timeout {
        use super::*;

        #[test]
        fn returns_configured_timeout() {
            let runner = StdProcessRunner::new().with_timeout(CliTimeoutSecs::const_new::<11>());
            assert_eq!(runner.timeout(), CliTimeoutSecs::const_new::<11>());
        }
    }

    mod clock {
        use super::*;

        #[test]
        fn borrows_configured_clock() {
            let clock = ManualClock::new();
            let _ = clock.advance_millis(99);
            let runner = StdProcessRunner::with_clock(clock);
            assert_eq!(runner.clock().now(), MonotonicInstant::from_millis(99));
        }
    }

    mod with_clock_and_control {
        use super::*;

        #[test]
        fn wires_custom_clock_and_control_with_default_timeout() {
            let runner = StdProcessRunner::with_clock_and_control(
                ManualClock::new(),
                OsProcessControl::new(),
            );
            assert_eq!(runner.timeout(), CliTimeoutSecs::DEFAULT);
            assert_eq!(runner.clock().now(), MonotonicInstant::ZERO);
            assert_eq!(runner.control(), &OsProcessControl::new());
        }
    }

    mod with_clock_control_and_timeout {
        use super::*;

        #[test]
        fn wires_custom_clock_control_and_explicit_timeout() {
            let timeout = CliTimeoutSecs::const_new::<7>();
            let runner = StdProcessRunner::with_clock_control_and_timeout(
                ManualClock::new(),
                OsProcessControl::new(),
                timeout,
            );
            assert_eq!(runner.timeout(), timeout);
            assert_eq!(runner.control(), &OsProcessControl::new());
        }
    }

    mod control {
        use super::*;

        #[test]
        fn borrows_configured_process_control_port() {
            let runner = StdProcessRunner::new();
            assert_eq!(runner.control(), &OsProcessControl::new());
        }
    }

    mod control_mut {
        use super::*;

        #[test]
        fn mutably_borrows_configured_process_control_port() {
            let mut runner = StdProcessRunner::new();
            let control: &mut OsProcessControl = runner.control_mut();
            assert_eq!(*control, OsProcessControl::new());
        }
    }

    mod with_env_policy {
        use super::*;

        #[test]
        fn updates_default_runner_env_policy() {
            let policy = ChildEnvPolicy::network_proxy_and_ca();
            let runner = StdProcessRunner::new().with_env_policy(policy.clone());
            assert_eq!(runner.env_policy(), &policy);
        }
    }

    mod env_policy {
        use super::*;

        #[test]
        fn defaults_to_minimal_zero_secret_policy() {
            let runner = StdProcessRunner::new();
            assert_eq!(runner.env_policy(), &ChildEnvPolicy::minimal());
            assert!(!runner.env_policy().allows_any_secret());
        }
    }

    mod process_runner {
        use super::*;

        mod run {
            use super::*;

            #[test]
            fn pipes_stdin_captures_stdout_stderr_working_dir_and_spawn_errors() {
                let mut runner = StdProcessRunner::new();

                let checked = sample_spec("/bin/sh", &["-c", "cat"], "hello-symbiote")
                    .zip(sample_spec("/bin/sh", &["-c", "printf ok"], ""))
                    .zip(sample_spec("/bin/sh", &["-c", "printf boom >&2; exit 7"], ""))
                    .zip(sample_spec("symbiote-nonexistent-binary-999999", &[], ""))
                    .zip(
                        ProgramName::from_str("/bin/sh")
                            .ok()
                            .zip(CommandArgs::try_new(vec!["-c".to_owned(), "pwd".to_owned()]).ok())
                            .zip(
                                WorkingDir::try_new(
                                    std::env::temp_dir().to_string_lossy().into_owned(),
                                )
                                .ok(),
                            ),
                    )
                    .map(
                        |(
                            (((echo_spec, empty_stdin_spec), fail_spec), missing_spec),
                            ((sh, pwd_args), dir),
                        )| {
                            assert_eq!(
                                runner.run(&echo_spec),
                                Ok(ProcessOutput::new(
                                    ProcessExit::SUCCESS,
                                    "hello-symbiote".to_owned(),
                                    String::new()
                                )
                                .with_stdin_delivery(StdinDeliveryState::Delivered))
                            );
                            assert_eq!(
                                runner.run(&empty_stdin_spec),
                                Ok(ProcessOutput::new(
                                    ProcessExit::SUCCESS,
                                    "ok".to_owned(),
                                    String::new()
                                ))
                            );

                            let dir_spec = CommandSpec {
                                program: sh,
                                args: pwd_args,
                                stdin: CommandStdin::empty(),
                                working_dir: Some(dir),
                            };
                            assert!(runner.run(&dir_spec).is_ok_and(|out| {
                                out.exit.is_success() && !out.stdout.is_empty()
                            }));

                            assert_eq!(
                                runner.run(&fail_spec),
                                Ok(ProcessOutput::new(
                                    ProcessExit::Exited(ExitCode::const_new::<7>()),
                                    String::new(),
                                    "boom".to_owned()
                                ))
                            );

                            assert!(matches!(
                                runner.run(&missing_spec),
                                Err(ProcessError::SpawnFailed { ref program, .. })
                                    if program == "symbiote-nonexistent-binary-999999"
                            ));
                        },
                    );
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn enforces_exact_output_limit_and_broken_pipe_stdin_parity_with_spawn() {
                let mut runner = StdProcessRunner::new();
                let big_stdin = "x".repeat(98_304);
                let setup = sample_spec(
                    "/bin/sh",
                    &[
                        "-c",
                        "cat >/dev/null; dd if=/dev/zero bs=65536 count=64 >&2 2>/dev/null; printf ok",
                    ],
                    &big_stdin,
                )
                .zip(sample_spec(
                    "/bin/sh",
                    &[
                        "-c",
                        "cat >/dev/null; dd if=/dev/zero bs=65536 count=64 >&2 2>/dev/null; printf x >&2",
                    ],
                    &big_stdin,
                ))
                .zip(sample_spec(
                    "/bin/sh",
                    &[
                        "-c",
                        "cat >/dev/null; dd if=/dev/zero bs=65536 count=64 2>/dev/null; printf x",
                    ],
                    &big_stdin,
                ))
                .zip(sample_spec(
                    "/bin/sh",
                    &["-c", "exec 0<&-; printf ok"],
                    &big_stdin,
                ));

                let checked =
                    setup.map(|(((exact_spec, stderr_over), stdout_over), closed_stdin)| {
                        let sync_exact = runner.run(&exact_spec);
                        assert!(sync_exact.as_ref().is_ok_and(|o| {
                            o.exit.is_success()
                                && o.stdout == "ok"
                                && o.stderr.len() == MAX_PROCESS_OUTPUT_BYTES
                        }));
                        let conc_exact = runner
                            .spawn(&exact_spec)
                            .and_then(|mut h| poll_until_done(&mut h, Duration::from_secs(10)));
                        assert_eq!(conc_exact, sync_exact);

                        for over_spec in [&stderr_over, &stdout_over] {
                            let sync_over = runner.run(over_spec);
                            assert!(matches!(
                                sync_over,
                                Err(ProcessError::IoFailed(ref detail))
                                    if detail.contains("byte limit")
                            ));
                            let conc_over = runner
                                .spawn(over_spec)
                                .and_then(|mut h| poll_until_done(&mut h, Duration::from_secs(10)));
                            assert!(matches!(
                                conc_over,
                                Err(ProcessError::IoFailed(ref detail))
                                    if detail.contains("byte limit")
                            ));
                        }

                        let sync_broken = runner.run(&closed_stdin);
                        assert_eq!(
                            sync_broken,
                            Ok(ProcessOutput::new(
                                ProcessExit::SUCCESS,
                                "ok".to_owned(),
                                String::new()
                            )
                            .with_stdin_delivery(StdinDeliveryState::ChildExitedEarly))
                        );
                        let conc_broken = runner
                            .spawn(&closed_stdin)
                            .and_then(|mut h| poll_until_done(&mut h, Duration::from_secs(10)));
                        assert_eq!(conc_broken, sync_broken);

                        // Non-zero exit with BrokenPipe preserves the child's exit code
                        // rather than masking it as a BrokenPipe stream failure.
                        if let Some(nonzero_broken) =
                            sample_spec("/bin/sh", &["-c", "exec 0<&-; exit 7"], &big_stdin)
                        {
                            let out = runner.run(&nonzero_broken);
                            assert_eq!(
                                out,
                                Ok(ProcessOutput::new(
                                    ProcessExit::Exited(ExitCode::const_new::<7>()),
                                    String::new(),
                                    String::new()
                                )
                                .with_stdin_delivery(StdinDeliveryState::ChildExitedEarly))
                            );
                        }
                    });
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn clears_parent_secrets_and_forwards_safe_allowlist_in_child_process() {
                use std::ffi::{OsStr, OsString};
                use std::process::Command;

                if std::env::var_os("SYMBIOTE_TEST_ENV_CHILD").is_some() {
                    assert!(std::env::var_os("OPENAI_API_KEY").is_some());
                    assert!(std::env::var_os("OPENRESPONSES_API_KEY").is_some());

                    let mut runner = StdProcessRunner::new();
                    let checked = sample_spec("sh", &["-c", "printenv"], "").map(|spec| {
                        let out = runner.run(&spec);
                        assert!(out.as_ref().is_ok_and(|o| {
                            o.exit.is_success()
                                && o.stdout.contains("PATH=")
                                && o.stdout.contains("HOME=")
                                && !o.stdout.contains("OPENAI_API_KEY")
                                && !o.stdout.contains("OPENRESPONSES_API_KEY")
                                && !o.stdout.contains("ANTHROPIC_API_KEY")
                                && !o.stdout.contains("GEMINI_API_KEY")
                                && !o.stdout.contains("GITHUB_TOKEN")
                                && !o.stdout.contains("AWS_SECRET_ACCESS_KEY")
                                && !o.stdout.contains("sk-parent-secret")
                                && !o.stdout.contains("sk-openresponses-secret")
                                && !o.stdout.contains("SYMBIOTE_TEST_ENV_CHILD")
                        }));
                    });
                    assert_eq!(checked, Some(()));
                    return;
                }

                // Re-exec this test in a child process whose OS environment carries
                // provider secrets, proving StdProcessRunner clears them end-to-end.
                let exe = std::env::current_exe();
                assert!(exe.is_ok());
                if let Ok(exe_path) = exe {
                    let status = Command::new(exe_path)
                        .args([
                            "--exact",
                            "runner::tests::std_process_runner::process_runner::run::clears_parent_secrets_and_forwards_safe_allowlist_in_child_process",
                        ])
                        .env("SYMBIOTE_TEST_ENV_CHILD", "1")
                        .env("OPENAI_API_KEY", "sk-parent-secret")
                        .env("OPENRESPONSES_API_KEY", "sk-openresponses-secret")
                        .env("ANTHROPIC_API_KEY", "sk-anthropic-secret")
                        .env("GEMINI_API_KEY", "sk-gemini-secret")
                        .env("GITHUB_TOKEN", "ghp-secret")
                        .env("AWS_SECRET_ACCESS_KEY", "aws-secret")
                        .status();
                    assert!(status.is_ok_and(|s| s.success()));
                }

                // Also exercise build_std_command_with_env across every allowlist prefix
                // and a non-UTF-8 Unix key.
                let minimal_policy = ChildEnvPolicy::minimal();
                #[cfg(unix)]
                {
                    use std::os::unix::ffi::OsStrExt as _;
                    assert!(!super::super::super::super::is_allowed_child_env_key(
                        OsStr::from_bytes(b"\xff"),
                        &minimal_policy,
                    ));
                }

                let real_path =
                    std::env::var_os("PATH").unwrap_or_else(|| OsString::from("/usr/bin:/bin"));
                let synthetic_env: Vec<(OsString, OsString)> = vec![
                    (OsString::from("PATH"), real_path),
                    (OsString::from("HOME"), OsString::from("/tmp/symbiote-test-home")),
                    (OsString::from("LC_ALL"), OsString::from("C")),
                    (OsString::from("XDG_CONFIG_HOME"), OsString::from("/tmp/symbiote-xdg")),
                    (OsString::from("CARGO_HOME"), OsString::from("/tmp/symbiote-cargo")),
                    (OsString::from("RUSTUP_HOME"), OsString::from("/tmp/symbiote-rustup")),
                    (OsString::from("OPENAI_API_KEY"), OsString::from("sk-must-not-leak")),
                    (
                        OsString::from("OPENRESPONSES_API_KEY"),
                        OsString::from("sk-or-must-not-leak"),
                    ),
                ];
                let checked = sample_spec("/bin/sh", &["-c", "printenv"], "").map(|spec| {
                    let mut cmd = super::super::super::super::build_std_command_with_env(
                        &spec,
                        &minimal_policy,
                        synthetic_env,
                    );
                    let out = cmd.output();
                    assert!(out.as_ref().is_ok_and(|o| {
                        let text = String::from_utf8_lossy(&o.stdout);
                        o.status.success()
                            && text.contains("PATH=")
                            && text.contains("HOME=/tmp/symbiote-test-home")
                            && text.contains("LC_ALL=C")
                            && text.contains("XDG_CONFIG_HOME=/tmp/symbiote-xdg")
                            && text.contains("CARGO_HOME=/tmp/symbiote-cargo")
                            && text.contains("RUSTUP_HOME=/tmp/symbiote-rustup")
                            && !text.contains("OPENAI_API_KEY")
                            && !text.contains("OPENRESPONSES_API_KEY")
                            && !text.contains("sk-must-not-leak")
                    }));
                });
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn strips_unlisted_lc_and_xdg_keys_while_forwarding_explicit_safe_list() {
                use std::ffi::OsString;

                let minimal_policy = ChildEnvPolicy::minimal();
                let real_path =
                    std::env::var_os("PATH").unwrap_or_else(|| OsString::from("/usr/bin:/bin"));
                let synthetic_env: Vec<(OsString, OsString)> = vec![
                    (OsString::from("PATH"), real_path),
                    (OsString::from("LC_ALL"), OsString::from("C")),
                    (OsString::from("LC_CTYPE"), OsString::from("UTF-8")),
                    (OsString::from("LC_MESSAGES"), OsString::from("C")),
                    (OsString::from("XDG_CONFIG_HOME"), OsString::from("/tmp/symbiote-cfg")),
                    (OsString::from("XDG_CACHE_HOME"), OsString::from("/tmp/symbiote-cache")),
                    (OsString::from("XDG_DATA_HOME"), OsString::from("/tmp/symbiote-data")),
                    (OsString::from("XDG_STATE_HOME"), OsString::from("/tmp/symbiote-state")),
                    (OsString::from("XDG_RUNTIME_DIR"), OsString::from("/tmp/symbiote-rt")),
                    (OsString::from("LC_API_KEY"), OsString::from("sk-lc-must-not-leak")),
                    (OsString::from("XDG_TOKEN"), OsString::from("sk-xdg-must-not-leak")),
                ];
                let checked = sample_spec("/bin/sh", &["-c", "printenv"], "").map(|spec| {
                    let mut cmd = super::super::super::super::build_std_command_with_env(
                        &spec,
                        &minimal_policy,
                        synthetic_env,
                    );
                    let out = cmd.output();
                    assert!(out.as_ref().is_ok_and(|o| {
                        let text = String::from_utf8_lossy(&o.stdout);
                        o.status.success()
                            && text.contains("LC_ALL=C")
                            && text.contains("LC_CTYPE=UTF-8")
                            && text.contains("LC_MESSAGES=C")
                            && text.contains("XDG_CONFIG_HOME=/tmp/symbiote-cfg")
                            && text.contains("XDG_CACHE_HOME=/tmp/symbiote-cache")
                            && text.contains("XDG_DATA_HOME=/tmp/symbiote-data")
                            && text.contains("XDG_STATE_HOME=/tmp/symbiote-state")
                            && text.contains("XDG_RUNTIME_DIR=/tmp/symbiote-rt")
                            && !text.contains("LC_API_KEY")
                            && !text.contains("XDG_TOKEN")
                            && !text.contains("sk-lc-must-not-leak")
                            && !text.contains("sk-xdg-must-not-leak")
                    }));
                });
                assert_eq!(checked, Some(()));
            }
        }

        mod run_with_env_policy {
            use super::*;

            #[test]
            fn forwards_scoped_proxy_ca_and_declared_secrets_without_leaking_values() {
                use std::ffi::OsString;

                const PROXY_CRED_CANARY: &str = "http://svc:PXY_CANARY_9821@proxy.local:8080";
                const OPENAI_CANARY: &str = "sk-openai-canary-4411";
                const GEMINI_CANARY: &str = "gm-gemini-canary-7733";
                const UNDECLARED_CANARY: &str = "aws-undeclared-canary-5509";

                let real_path =
                    std::env::var_os("PATH").unwrap_or_else(|| OsString::from("/usr/bin:/bin"));
                let parent_env: Vec<(OsString, OsString)> = vec![
                    (OsString::from("PATH"), real_path),
                    (OsString::from("HTTPS_PROXY"), OsString::from(PROXY_CRED_CANARY)),
                    (OsString::from("https_proxy"), OsString::from(PROXY_CRED_CANARY)),
                    (OsString::from("NO_PROXY"), OsString::from("localhost,127.0.0.1")),
                    (OsString::from("SSL_CERT_FILE"), OsString::from("/etc/ssl/corp.pem")),
                    (OsString::from("CURL_CA_BUNDLE"), OsString::from("/etc/ssl/curl.pem")),
                    (OsString::from("CODEX_HOME"), OsString::from("/tmp/codex-home")),
                    (OsString::from("NODE_EXTRA_CA_CERTS"), OsString::from("/tmp/node-ca.pem")),
                    (OsString::from("OPENAI_API_KEY"), OsString::from(OPENAI_CANARY)),
                    (OsString::from("GEMINI_API_KEY"), OsString::from(GEMINI_CANARY)),
                    (OsString::from("AWS_SECRET_ACCESS_KEY"), OsString::from(UNDECLARED_CANARY)),
                ];

                let checked = sample_spec("/bin/sh", &["-c", "printenv"], "")
                    .zip(OperationalEnvVarName::try_new("NODE_EXTRA_CA_CERTS").ok())
                    .zip(SecretEnvVarName::try_new("OPENAI_API_KEY").ok())
                    .map(|((spec, node_ca), openai_key)| {
                        let proxy_ca = ChildEnvPolicy::network_proxy_and_ca();
                        let out_proxy = super::super::super::super::build_std_command_with_env(
                            &spec,
                            &proxy_ca,
                            parent_env.clone(),
                        )
                        .output();
                        assert!(out_proxy.as_ref().is_ok_and(|o| {
                            let text = String::from_utf8_lossy(&o.stdout);
                            o.status.success()
                                && text.contains(&format!("HTTPS_PROXY={PROXY_CRED_CANARY}"))
                                && text.contains(&format!("https_proxy={PROXY_CRED_CANARY}"))
                                && text.contains("NO_PROXY=localhost,127.0.0.1")
                                && text.contains("SSL_CERT_FILE=/etc/ssl/corp.pem")
                                && text.contains("CURL_CA_BUNDLE=/etc/ssl/curl.pem")
                                && !text.contains("CODEX_HOME")
                                && !text.contains("OPENAI_API_KEY")
                                && !text.contains("GEMINI_API_KEY")
                                && !text.contains("AWS_SECRET_ACCESS_KEY")
                                && !text.contains(OPENAI_CANARY)
                                && !text.contains(GEMINI_CANARY)
                                && !text.contains(UNDECLARED_CANARY)
                        }));

                        let provider_a = ChildEnvPolicy::codex_operational()
                            .try_with_operational_var(node_ca)
                            .and_then(|p| p.try_with_secret_var(openai_key));
                        assert!(provider_a.is_ok());
                        let out_a = provider_a.as_ref().ok().and_then(|policy| {
                            // Debug/Display/CommandSpec must never contain parent secret or proxy values
                            let dbg_policy = format!("{policy:?}");
                            let dbg_spec = format!("{spec:?}");
                            assert!(!dbg_policy.contains(OPENAI_CANARY));
                            assert!(!dbg_policy.contains(PROXY_CRED_CANARY));
                            assert!(!dbg_spec.contains(OPENAI_CANARY));
                            assert!(!dbg_spec.contains(PROXY_CRED_CANARY));

                            super::super::super::super::build_std_command_with_env(
                                &spec,
                                policy,
                                parent_env.clone(),
                            )
                            .output()
                            .ok()
                        });
                        assert!(out_a.as_ref().is_some_and(|o| {
                            let text = String::from_utf8_lossy(&o.stdout);
                            o.status.success()
                                && text.contains("CODEX_HOME=/tmp/codex-home")
                                && text.contains("NODE_EXTRA_CA_CERTS=/tmp/node-ca.pem")
                                && text.contains(&format!("OPENAI_API_KEY={OPENAI_CANARY}"))
                                && !text.contains("GEMINI_API_KEY")
                                && !text.contains(GEMINI_CANARY)
                                && !text.contains(UNDECLARED_CANARY)
                        }));

                        let mut runner = StdProcessRunner::new();
                        let direct = runner.run_with_env_policy(
                            &spec,
                            &proxy_ca,
                            Some(CliTimeoutSecs::const_new::<5>()),
                            None,
                            None,
                        );
                        assert!(direct.as_ref().is_ok_and(|opt| {
                            opt.as_ref()
                                .is_some_and(|o| o.exit.is_success() && o.stdout.contains("PATH="))
                        }));
                        assert_eq!(runner.env_policy(), &ChildEnvPolicy::minimal());
                    });
                assert_eq!(checked, Some(()));
            }
        }

        mod max_timeout {
            use super::*;

            #[test]
            fn returns_configured_runner_timeout() {
                let runner =
                    StdProcessRunner::new().with_timeout(CliTimeoutSecs::const_new::<12>());
                assert_eq!(
                    ProcessRunner::max_timeout(&runner),
                    Some(CliTimeoutSecs::const_new::<12>())
                );
            }
        }

        mod run_with_timeout {
            use super::*;

            #[test]
            fn runs_command_under_explicit_timeout() {
                let mut runner = StdProcessRunner::new();
                let checked = sample_spec("/bin/sh", &["-c", "printf ok"], "").map(|spec| {
                    let out = runner.run_with_timeout(&spec, CliTimeoutSecs::const_new::<5>());
                    assert_eq!(out.as_ref().map(|o| o.stdout.as_str()), Ok("ok"));
                });
                assert_eq!(checked, Some(()));
            }
        }

        mod run_with_budget {
            use super::*;

            #[test]
            fn fails_closed_on_zero_budget_and_succeeds_within_budget() {
                let mut runner = StdProcessRunner::new();
                let checked = sample_spec("/bin/sh", &["-c", "printf ok"], "").map(|spec| {
                    assert!(matches!(
                        runner.run_with_budget(&spec, CliTimeoutSecs::const_new::<5>(), 0),
                        Err(ProcessError::TimedOut { .. })
                    ));
                    let out =
                        runner.run_with_budget(&spec, CliTimeoutSecs::const_new::<5>(), 5_000);
                    assert_eq!(out.as_ref().map(|o| o.stdout.as_str()), Ok("ok"));
                });
                assert_eq!(checked, Some(()));
            }
        }

        mod run_cancellable {
            use std::sync::atomic::AtomicBool;

            use super::*;

            #[test]
            fn skips_spawn_when_already_cancelled() {
                let mut runner = StdProcessRunner::new();
                let cancelled = AtomicBool::new(true);
                let checked = sample_spec("/bin/sh", &["-c", "printf ok"], "").map(|spec| {
                    assert_eq!(runner.run_cancellable(&spec, &cancelled), Ok(None));
                });
                assert_eq!(checked, Some(()));
            }
        }

        mod run_cancellable_with_timeout {
            use std::sync::atomic::AtomicBool;

            use super::*;

            #[test]
            fn runs_command_when_not_cancelled() {
                let mut runner = StdProcessRunner::new();
                let cancelled = AtomicBool::new(false);
                let checked = sample_spec("/bin/sh", &["-c", "printf ok"], "").map(|spec| {
                    let out = runner.run_cancellable_with_timeout(
                        &spec,
                        CliTimeoutSecs::const_new::<5>(),
                        &cancelled,
                    );
                    assert!(
                        out.as_ref()
                            .is_ok_and(|opt| opt.as_ref().is_some_and(|o| o.stdout == "ok"))
                    );
                });
                assert_eq!(checked, Some(()));
            }
        }

        mod run_cancellable_with_budget {
            use std::sync::atomic::AtomicBool;

            use super::*;

            #[test]
            fn skips_spawn_when_cancelled_and_enforces_zero_budget() {
                let mut runner = StdProcessRunner::new();
                let checked = sample_spec("/bin/sh", &["-c", "printf ok"], "").map(|spec| {
                    assert_eq!(
                        runner.run_cancellable_with_budget(
                            &spec,
                            CliTimeoutSecs::const_new::<5>(),
                            5_000,
                            &AtomicBool::new(true),
                        ),
                        Ok(None)
                    );
                    assert!(matches!(
                        runner.run_cancellable_with_budget(
                            &spec,
                            CliTimeoutSecs::const_new::<5>(),
                            0,
                            &AtomicBool::new(false),
                        ),
                        Err(ProcessError::TimedOut { .. })
                    ));
                });
                assert_eq!(checked, Some(()));
            }
        }

        mod run_with_stop_handle {
            use super::*;

            #[test]
            fn runs_command_and_returns_output_on_success() {
                let mut runner = StdProcessRunner::new();
                let checked = sample_spec("/bin/sh", &["-c", "printf ok"], "").map(|spec| {
                    let out = runner.run_with_stop_handle(
                        &spec,
                        Some(CliTimeoutSecs::const_new::<5>()),
                        Some(5_000),
                        None,
                    );
                    assert!(
                        out.as_ref()
                            .is_ok_and(|opt| opt.as_ref().is_some_and(|o| o.stdout == "ok"))
                    );
                });
                assert_eq!(checked, Some(()));
            }
        }
    }

    mod process_spawner {
        use crate::runner::ManagedLifecycle;

        use super::*;

        mod max_timeout {
            use super::*;

            #[test]
            fn returns_configured_spawner_timeout() {
                let spawner =
                    StdProcessRunner::new().with_timeout(CliTimeoutSecs::const_new::<14>());
                assert_eq!(
                    ProcessSpawner::max_timeout(&spawner),
                    Some(CliTimeoutSecs::const_new::<14>())
                );
            }
        }

        mod spawn {
            use super::*;

            #[test]
            fn spawns_non_blocking_handle_that_completes() {
                let mut spawner = StdProcessRunner::new();
                let checked = sample_spec("/bin/sh", &["-c", "printf ok"], "").map(|spec| {
                    let launched = spawner.spawn(&spec);
                    assert!(launched.is_ok());
                    if let Ok(mut handle) = launched {
                        let out = poll_until_done(&mut handle, Duration::from_secs(5));
                        assert_eq!(out.as_ref().map(|o| o.stdout.as_str()), Ok("ok"));
                    }
                });
                assert_eq!(checked, Some(()));
            }
        }

        mod spawn_with_timeout {
            use super::*;

            #[test]
            fn spawns_handle_under_explicit_timeout() {
                let mut spawner = StdProcessRunner::new();
                let checked = sample_spec("/bin/sh", &["-c", "printf ok"], "").map(|spec| {
                    let launched =
                        spawner.spawn_with_timeout(&spec, CliTimeoutSecs::const_new::<5>());
                    assert!(launched.is_ok());
                    if let Ok(mut handle) = launched {
                        let out = poll_until_done(&mut handle, Duration::from_secs(5));
                        assert_eq!(out.as_ref().map(|o| o.stdout.as_str()), Ok("ok"));
                    }
                });
                assert_eq!(checked, Some(()));
            }
        }

        mod spawn_with_budget {
            use super::*;

            #[test]
            fn rejects_zero_budget_and_spawns_within_budget() {
                let mut spawner = StdProcessRunner::new();
                let checked = sample_spec("/bin/sh", &["-c", "printf ok"], "").map(|spec| {
                    assert!(matches!(
                        spawner.spawn_with_budget(&spec, CliTimeoutSecs::const_new::<5>(), 0),
                        Err(ProcessError::TimedOut { .. })
                    ));
                    let launched =
                        spawner.spawn_with_budget(&spec, CliTimeoutSecs::const_new::<5>(), 5_000);
                    assert!(launched.is_ok());
                    if let Ok(mut handle) = launched {
                        let out = poll_until_done(&mut handle, Duration::from_secs(5));
                        assert_eq!(out.as_ref().map(|o| o.stdout.as_str()), Ok("ok"));
                    }
                });
                assert_eq!(checked, Some(()));
            }
        }

        mod spawn_with_stop_handle {
            use crate::ProcessFailure;

            use super::*;

            #[test]
            fn returns_process_failure_on_zero_budget_and_handle_otherwise() {
                let mut spawner = StdProcessRunner::new();
                let checked = sample_spec("/bin/sh", &["-c", "printf ok"], "").map(|spec| {
                    assert!(matches!(
                        spawner.spawn_with_stop_handle(
                            &spec,
                            Some(CliTimeoutSecs::const_new::<5>()),
                            Some(0),
                        ),
                        Err(ProcessFailure::Terminal(ProcessError::TimedOut { .. }))
                    ));
                    let launched = spawner.spawn_with_stop_handle(
                        &spec,
                        Some(CliTimeoutSecs::const_new::<5>()),
                        Some(5_000),
                    );
                    assert!(launched.is_ok());
                    if let Ok(mut handle) = launched {
                        let out = poll_until_done(&mut handle, Duration::from_secs(5));
                        assert_eq!(out.as_ref().map(|o| o.stdout.as_str()), Ok("ok"));
                    }
                });
                assert_eq!(checked, Some(()));
            }
        }

        #[test]
        fn spawns_non_blocking_children_captures_streams_and_kills_running_process() {
            let mut spawner = StdProcessRunner::new();

            let setup = sample_spec("/bin/sh", &["-c", "cat"], "spawn-stdin-payload")
                .zip(sample_spec("/bin/sh", &["-c", "printf err >&2; exit 9"], ""))
                .zip(sample_spec("/bin/sh", &["-c", "exec sleep 30"], ""))
                .zip(sample_spec("symbiote-nonexistent-spawn-999999", &[], ""))
                .zip(
                    ProgramName::from_str("/bin/sh")
                        .ok()
                        .zip(CommandArgs::try_new(vec!["-c".to_owned(), "pwd".to_owned()]).ok())
                        .zip(
                            WorkingDir::try_new(
                                std::env::temp_dir().to_string_lossy().into_owned(),
                            )
                            .ok(),
                        ),
                );

            let checked = setup.map(
                |((((echo_spec, fail_spec), sleep_spec), missing_spec), ((sh, pwd_args), dir))| {
                    let echo_handle = spawner.spawn(&echo_spec);
                    assert!(echo_handle.is_ok());
                    if let Ok(mut handle) = echo_handle {
                        assert!(format!("{handle:?}").contains("active: true"));
                        let out = poll_until_done(&mut handle, Duration::from_secs(5));
                        assert_eq!(
                            out,
                            Ok(ProcessOutput::new(
                                ProcessExit::SUCCESS,
                                "spawn-stdin-payload".to_owned(),
                                String::new()
                            )
                            .with_stdin_delivery(StdinDeliveryState::Delivered))
                        );
                        assert!(format!("{handle:?}").contains("active: false"));
                        assert!(handle.try_wait().is_err());
                        assert_eq!(handle.kill(), Ok(()));
                    }

                    let fail_handle = spawner.spawn(&fail_spec);
                    assert!(fail_handle.is_ok());
                    if let Ok(mut handle) = fail_handle {
                        let out = poll_until_done(&mut handle, Duration::from_secs(5));
                        assert_eq!(
                            out,
                            Ok(ProcessOutput::new(
                                ProcessExit::Exited(ExitCode::const_new::<9>()),
                                String::new(),
                                "err".to_owned()
                            ))
                        );
                    }

                    let dir_spec = CommandSpec {
                        program: sh,
                        args: pwd_args,
                        stdin: CommandStdin::empty(),
                        working_dir: Some(dir),
                    };
                    if let Ok(mut handle) = spawner.spawn(&dir_spec) {
                        let out = poll_until_done(&mut handle, Duration::from_secs(5));
                        assert!(out.is_ok_and(|o| o.exit.is_success() && !o.stdout.is_empty()));
                    }

                    // Real OS child stays non-blocking on try_wait and terminates promptly on kill.
                    let started = Instant::now();
                    let sleep_handle = spawner.spawn(&sleep_spec);
                    assert!(sleep_handle.is_ok());
                    if let Ok(mut handle) = sleep_handle {
                        assert_eq!(handle.try_wait(), Ok(None));
                        assert_eq!(handle.kill(), Ok(()));
                        assert!(started.elapsed() < Duration::from_secs(5));
                        assert!(handle.try_wait().is_err());
                    }

                    // Dropping an active handle reaps the child without hanging.
                    if let Ok(handle) = spawner.spawn(&sleep_spec) {
                        drop(handle);
                    }

                    assert!(matches!(
                        spawner.spawn(&missing_spec),
                        Err(ProcessError::SpawnFailed { ref program, .. })
                            if program == "symbiote-nonexistent-spawn-999999"
                    ));
                },
            );
            assert_eq!(checked, Some(()));
        }

        mod spawn_with_env_policy {
            use super::*;

            #[test]
            fn spawns_under_scoped_env_policy_without_mutating_default_policy() {
                let mut spawner = StdProcessRunner::new();
                let policy = ChildEnvPolicy::network_proxy_and_ca();
                let checked =
                    sample_spec("/bin/sh", &["-c", "printenv PATH"], "").map(|spec| {
                        let out = spawner
                            .spawn_with_env_policy(
                                &spec,
                                &policy,
                                Some(CliTimeoutSecs::const_new::<5>()),
                                None,
                            )
                            .ok()
                            .and_then(|mut handle| {
                                poll_until_done(&mut handle, Duration::from_secs(5)).ok()
                            });
                        assert!(out.as_ref().is_some_and(|o| {
                            o.exit.is_success() && !o.stdout.trim().is_empty()
                        }));
                        assert_eq!(spawner.env_policy(), &ChildEnvPolicy::minimal());
                    });
                assert_eq!(checked, Some(()));
            }
        }

        #[test]
        fn try_wait_stays_non_blocking_while_grandchild_holds_stdout_open() {
            let mut spawner = StdProcessRunner::new();
            let spec = sample_spec("/bin/sh", &["-c", "(sleep 0.35; printf done) & exit 0"], "");
            let checked = spec.map(|grandchild_spec| {
                let child_handle = spawner.spawn(&grandchild_spec);
                assert!(child_handle.is_ok());
                if let Ok(mut handle) = child_handle {
                    let deadline = Instant::now() + Duration::from_secs(5);
                    let mut max_poll = Duration::ZERO;
                    let mut observed_pending = 0usize;
                    let mut final_output = None;
                    while Instant::now() < deadline {
                        let poll_started = Instant::now();
                        let polled = handle.try_wait();
                        let elapsed = poll_started.elapsed();
                        if elapsed > max_poll {
                            max_poll = elapsed;
                        }
                        match polled {
                            Ok(None) => {
                                observed_pending += 1;
                                thread::sleep(Duration::from_millis(10));
                            }
                            Ok(Some(output)) => {
                                final_output = Some(output);
                                break;
                            }
                            Err(err) => {
                                assert_eq!(
                                    Err::<ProcessOutput, _>(err),
                                    Ok(ProcessOutput::new(
                                        ProcessExit::SUCCESS,
                                        String::new(),
                                        String::new()
                                    ))
                                );
                                break;
                            }
                        }
                    }
                    assert!(observed_pending >= 5, "expected multiple non-blocking polls");
                    assert!(
                        max_poll < Duration::from_millis(150),
                        "single try_wait blocked for {max_poll:?} while grandchild held stdout"
                    );
                    assert_eq!(
                        final_output,
                        Some(ProcessOutput::new(
                            ProcessExit::SUCCESS,
                            "done".to_owned(),
                            String::new()
                        ))
                    );
                }

                // Calling kill() while try_wait() is draining streams after leader exit
                // succeeds cleanly because the unreaped zombie leader still pins its PGID.
                let cancel_handle = spawner.spawn(&grandchild_spec);
                assert!(cancel_handle.is_ok());
                if let Ok(mut handle) = cancel_handle {
                    thread::sleep(Duration::from_millis(50));
                    assert_eq!(handle.try_wait(), Ok(None));
                    let kill_started = Instant::now();
                    let mut killed = handle.kill();
                    assert!(kill_started.elapsed() < Duration::from_secs(10));
                    // If the leader had ended by itself, the end of its output is waited for. It
                    // comes soon after the grandchild is dead.
                    while killed.is_err() && kill_started.elapsed() < Duration::from_secs(10) {
                        thread::sleep(Duration::from_millis(1));
                        killed = handle.kill();
                    }
                    assert_eq!(killed, Ok(()));
                    assert!(handle.poll_stop_status().is_confirmed());
                    assert!(handle.try_wait().is_err());
                }
            });
            assert_eq!(checked, Some(()));
        }

        #[cfg(unix)]
        #[test]
        fn kill_terminates_isolated_process_group_descendants() {
            use std::fs;
            use std::sync::atomic::{AtomicU64, Ordering};
            use std::time::{SystemTime, UNIX_EPOCH};

            static SEQ: AtomicU64 = AtomicU64::new(1);

            let unique = format!(
                "symbiote-pgid-test-{}-{}-{}",
                std::process::id(),
                SEQ.fetch_add(1, Ordering::Relaxed),
                SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos())
            );
            let dir = std::env::temp_dir().join(unique);
            assert!(fs::create_dir(&dir).is_ok());

            let ready_file = dir.join("ready");
            let sentinel_file = dir.join("sentinel");
            let script = format!(
                "(printf ready > '{}'; sleep 0.35; printf leaked > '{}') & wait",
                ready_file.display(),
                sentinel_file.display()
            );

            let mut runner = StdProcessRunner::new();
            let checked = sample_spec("/bin/sh", &["-c", &script], "").map(|spec| {
                let child_handle = runner.spawn(&spec);
                assert!(child_handle.is_ok());
                if let Ok(mut handle) = child_handle {
                    let ready_deadline = Instant::now() + Duration::from_secs(5);
                    while !ready_file.exists() {
                        assert!(
                            Instant::now() < ready_deadline,
                            "timed out waiting for descendant to start"
                        );
                        thread::sleep(Duration::from_millis(5));
                    }
                    assert_eq!(handle.kill(), Ok(()));
                    thread::sleep(Duration::from_millis(500));
                    assert!(
                        !sentinel_file.exists(),
                        "descendant survived process-group kill and wrote sentinel file"
                    );
                }
            });
            assert_eq!(checked, Some(()));

            // Killing a zombie leader BEFORE try_wait() reaps it still kills living
            // descendants in the pinned process group cleanly.
            let zombie_ready = dir.join("zombie-ready");
            let zombie_sentinel = dir.join("zombie-sentinel");
            let zombie_script = format!(
                "(printf ready > '{}'; sleep 0.35; printf leaked > '{}') & exit 0",
                zombie_ready.display(),
                zombie_sentinel.display()
            );
            if let Some(zombie_spec) = sample_spec("/bin/sh", &["-c", &zombie_script], "")
                && let Ok(mut zombie_handle) = runner.spawn(&zombie_spec)
            {
                let ready_deadline = Instant::now() + Duration::from_secs(5);
                while !zombie_ready.exists() {
                    assert!(
                        Instant::now() < ready_deadline,
                        "timed out waiting for zombie-leader descendant to start"
                    );
                    thread::sleep(Duration::from_millis(5));
                }
                // Give the direct shell leader time to become an unreaped zombie.
                thread::sleep(Duration::from_millis(50));
                assert_eq!(zombie_handle.kill(), Ok(()));
                thread::sleep(Duration::from_millis(450));
                assert!(
                    !zombie_sentinel.exists(),
                    "descendant survived process-group kill on unreaped zombie leader"
                );
            }

            // Also verify kill_process_group classifies a nonexistent group ID as ESRCH.
            assert_eq!(
                super::super::super::kill_process_group(PosixPid::const_new::<999_999_999>()).ok(),
                Some(super::super::super::GroupKillOutcome::NoSuchProcessGroup)
            );

            // Killing a child that already exited before try_wait succeeds cleanly once
            // the unreaped zombie leader is reaped with zero living descendants.
            if let Some(done_spec) = sample_spec("/bin/sh", &["-c", "exit 0"], "")
                && let Ok(mut done_handle) = runner.spawn(&done_spec)
            {
                // Its exit can take longer than one kill waits for, but the kill is never refused.
                let started = Instant::now();
                let mut killed = done_handle.kill();
                while let Err(error) = &killed
                    && !error.to_string().contains("not permitted")
                    && started.elapsed() < Duration::from_secs(10)
                {
                    killed = done_handle.kill();
                }
                assert_eq!(killed, Ok(()));
            }

            drop(fs::remove_file(&zombie_ready));
            drop(fs::remove_file(&zombie_sentinel));
            drop(fs::remove_file(&ready_file));
            drop(fs::remove_file(&sentinel_file));
            drop(fs::remove_dir(&dir));
        }

        /// The system keeps the child in its exit for about 600 ms, because nobody reads what it
        /// wrote to a terminal that only it has open.
        ///
        /// Returns what the kill of the product and its check for a stop said, or `None` if the
        /// child was not in its exit for all of that time.
        #[cfg(target_os = "macos")]
        fn kill_in_the_exit() -> Option<(Result<(), std::io::ErrorKind>, GroupProbeStatus)> {
            use std::os::unix::process::CommandExt as _;

            let terminal = nix::pty::openpty(None, None).expect("terminal");
            let child = std::process::Command::new("/bin/sh")
                .args(["-c", "printf unread"])
                .stdin(std::process::Stdio::null())
                .stdout(terminal.slave)
                .process_group(0)
                .spawn()
                .expect("child");
            let pid = PosixPid::try_from_u32(child.id()).expect("pid");
            let state = || {
                let id = pid.as_u32().to_string();
                let told = std::process::Command::new("/bin/ps")
                    .args(["-o", "stat=", "-p", &id])
                    .output()
                    .expect("ps");
                String::from_utf8(told.stdout).expect("text")
            };
            let started = Instant::now();
            let mut seen = state();
            while !seen.contains(['E', 'Z']) && started.elapsed() < Duration::from_secs(60) {
                thread::sleep(Duration::from_millis(1));
                seen = state();
            }
            let mut managed = super::super::super::OsManagedChild { child };
            let killed = super::super::super::execute_group_kill(&mut managed);
            let stopped = managed.probe_group_stopped().expect("ps");
            let was_exiting = seen.contains('E') && state().contains('E');
            drop(terminal.master);
            assert!(managed.child.wait().is_ok());
            was_exiting.then_some((killed.map_err(|error| error.kind()), stopped))
        }

        #[cfg(target_os = "macos")]
        #[test]
        fn a_kill_of_a_child_in_its_exit_is_not_refused_and_no_stop() {
            // On a busy machine the exit can be over before the last look.
            let said = (0..50).find_map(|_| kill_in_the_exit());
            assert_eq!(said, Some((Ok(()), GroupProbeStatus::LiveMembersRemain)));
        }

        #[test]
        fn rejects_child_output_exceeding_max_process_output_bytes() {
            let mut spawner = StdProcessRunner::new();
            // 65 * 64 KiB = 4_259_840 bytes > MAX_PROCESS_OUTPUT_BYTES (4_194_304).
            let spec = sample_spec(
                "/bin/sh",
                &["-c", "dd if=/dev/zero bs=65536 count=65 2>/dev/null"],
                "",
            );
            let checked = spec.map(|overflow_spec| {
                let child_handle = spawner.spawn(&overflow_spec);
                assert!(child_handle.is_ok());
                if let Ok(mut handle) = child_handle {
                    let outcome = poll_until_done(&mut handle, Duration::from_secs(5));
                    assert!(matches!(
                        outcome,
                        Err(ProcessError::IoFailed(ref detail)) if detail.contains("byte limit")
                    ));
                }
            });
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn rejects_running_child_stdout_and_stderr_overflow_while_ignoring_sigpipe() {
            let mut spawner = StdProcessRunner::new();
            let stdout_spec = sample_spec(
                "/bin/sh",
                &[
                    "-c",
                    "trap '' PIPE; dd if=/dev/zero bs=65536 count=65 2>/dev/null; exec sleep 30",
                ],
                "",
            );
            let stderr_spec = sample_spec(
                "/bin/sh",
                &[
                    "-c",
                    "trap '' PIPE; exec 3>&2; dd if=/dev/zero bs=65536 count=65 2>/dev/null >&3; exec 3>&-; exec sleep 30",
                ],
                "",
            );
            let checked = stdout_spec.zip(stderr_spec).map(|(out_spec, err_spec)| {
                for overflow_spec in [out_spec, err_spec] {
                    let started = Instant::now();
                    let child_handle = spawner.spawn(&overflow_spec);
                    assert!(child_handle.is_ok());
                    if let Ok(mut handle) = child_handle {
                        let outcome = poll_until_done(&mut handle, Duration::from_secs(5));
                        assert!(started.elapsed() < Duration::from_secs(5));
                        assert!(matches!(
                            outcome,
                            Err(ProcessError::IoFailed(ref detail)) if detail.contains("byte limit")
                        ));
                        assert!(handle.try_wait().is_err());
                    }
                }
            });
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn preserves_early_stdout_eof_buffered_before_child_exits() {
            let mut spawner = StdProcessRunner::new();
            let spec =
                sample_spec("/bin/sh", &["-c", "printf 'early-eof'; exec 1>&-; sleep 0.15"], "");
            let checked = spec.map(|eof_spec| {
                let child_handle = spawner.spawn(&eof_spec);
                assert!(child_handle.is_ok());
                if let Ok(mut handle) = child_handle {
                    let mut saw_pending = false;
                    let deadline = Instant::now() + Duration::from_secs(5);
                    let mut final_output = None;
                    while Instant::now() < deadline {
                        match handle.try_wait() {
                            Ok(None) => {
                                saw_pending = true;
                                thread::sleep(Duration::from_millis(10));
                            }
                            Ok(Some(output)) => {
                                final_output = Some(output);
                                break;
                            }
                            Err(err) => {
                                assert_eq!(
                                    Err::<ProcessOutput, _>(err),
                                    Ok(ProcessOutput::new(
                                        ProcessExit::SUCCESS,
                                        String::new(),
                                        String::new()
                                    ))
                                );
                                break;
                            }
                        }
                    }
                    assert!(saw_pending);
                    assert_eq!(
                        final_output,
                        Some(ProcessOutput::new(
                            ProcessExit::SUCCESS,
                            "early-eof".to_owned(),
                            String::new()
                        ))
                    );
                }
            });
            assert_eq!(checked, Some(()));
        }

        struct FakeManagedChild {
            leader_polls:
                std::collections::VecDeque<std::io::Result<super::super::super::LeaderPollStatus>>,
            try_wait_outcomes: std::collections::VecDeque<std::io::Result<Option<ProcessExit>>>,
            kill_outcomes: std::collections::VecDeque<std::io::Result<()>>,
            group_checks:
                std::collections::VecDeque<std::io::Result<super::super::super::GroupProbeStatus>>,
            reaped_group_absent_checks: std::collections::VecDeque<std::io::Result<bool>>,
            reap_calls: Arc<std::sync::atomic::AtomicUsize>,
            kill_calls: Arc<std::sync::atomic::AtomicUsize>,
        }

        impl FakeManagedChild {
            fn new(
                leader_polls: Vec<std::io::Result<super::super::super::LeaderPollStatus>>,
                try_wait_outcomes: Vec<std::io::Result<Option<ProcessExit>>>,
                kill_outcomes: Vec<std::io::Result<()>>,
                reap_calls: Arc<std::sync::atomic::AtomicUsize>,
            ) -> Self {
                Self {
                    leader_polls: std::collections::VecDeque::from(leader_polls),
                    try_wait_outcomes: std::collections::VecDeque::from(try_wait_outcomes),
                    kill_outcomes: std::collections::VecDeque::from(kill_outcomes),
                    group_checks: std::collections::VecDeque::new(),
                    reaped_group_absent_checks: std::collections::VecDeque::new(),
                    reap_calls,
                    kill_calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                }
            }

            fn with_group_checks(
                mut self,
                checks: Vec<std::io::Result<super::super::super::GroupProbeStatus>>,
            ) -> Self {
                self.group_checks = std::collections::VecDeque::from(checks);
                self
            }

            fn with_reaped_group_absent_checks(
                mut self,
                checks: Vec<std::io::Result<bool>>,
            ) -> Self {
                self.reaped_group_absent_checks = std::collections::VecDeque::from(checks);
                self
            }

            fn with_kill_counter(
                mut self,
                kill_calls: Arc<std::sync::atomic::AtomicUsize>,
            ) -> Self {
                self.kill_calls = kill_calls;
                self
            }
        }

        impl super::super::super::ManagedChildPort for FakeManagedChild {
            fn poll_leader_state(
                &mut self,
            ) -> std::io::Result<super::super::super::LeaderPollStatus> {
                self.leader_polls
                    .pop_front()
                    .unwrap_or(Ok(super::super::super::LeaderPollStatus::Running))
            }

            fn try_wait_exit(&mut self) -> std::io::Result<Option<ProcessExit>> {
                let out = self.try_wait_outcomes.pop_front().unwrap_or(Ok(None));
                if matches!(out, Ok(Some(_))) {
                    let _ = self.reap_calls.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                }
                out
            }

            fn kill_process_group(
                &mut self,
            ) -> std::io::Result<super::super::super::GroupKillOutcome> {
                Ok(super::super::super::GroupKillOutcome::Signaled)
            }

            fn kill_direct_child(&mut self) -> std::io::Result<()> {
                let _ = self.kill_calls.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                self.kill_outcomes.pop_front().unwrap_or(Ok(()))
            }

            fn probe_group_stopped(
                &mut self,
            ) -> std::io::Result<super::super::super::GroupProbeStatus> {
                self.group_checks
                    .pop_front()
                    .unwrap_or(Ok(super::super::super::GroupProbeStatus::NoLiveMembers))
            }

            fn probe_reaped_group_absent(&mut self) -> std::io::Result<bool> {
                self.reaped_group_absent_checks.pop_front().unwrap_or(Ok(true))
            }
        }

        #[test]
        fn failed_kill_preserves_running_state_streams_and_skips_wait_until_retry() {
            use std::io;
            use std::sync::atomic::{AtomicUsize, Ordering};

            use super::super::super::{
                ActiveChild, LeaderPollStatus, ManagedProcess, OutputStreamSlot,
                POST_EXIT_STREAM_DRAIN_GRACE_MS, StreamSlots,
            };

            let reap_calls = Arc::new(AtomicUsize::new(0));
            let child = FakeManagedChild::new(
                vec![Ok(LeaderPollStatus::Running)],
                vec![Ok(Some(ProcessExit::Signaled))],
                vec![Err(io::Error::new(io::ErrorKind::PermissionDenied, "EPERM")), Ok(())],
                Arc::clone(&reap_calls),
            );
            let mut managed = ManagedProcess {
                lifecycle: super::super::super::ManagedLifecycle::Active(ActiveChild::running(
                    child,
                )),
                streams: StreamSlots {
                    stdin: None,
                    stdout: Some(OutputStreamSlot::ready_ok(b"preserved-stdout".to_vec())),
                    stderr: Some(OutputStreamSlot::ready_ok(b"preserved-stderr".to_vec())),
                },
                clock: ManualClock::new(),
                deadline: MonotonicInstant::from_millis(60_000),
                timeout: CliTimeoutSecs::DEFAULT,
                post_exit_grace_ms: POST_EXIT_STREAM_DRAIN_GRACE_MS,
                leader_probe_interval_ms: 0,
                last_leader_probe: None,
            };

            assert!(matches!(
                managed.kill(),
                Err(ProcessError::IoFailed(ref detail)) if detail.contains("EPERM")
            ));
            assert!(managed.is_active());
            assert!(managed.streams.stdout.is_some());
            assert!(managed.streams.stderr.is_some());
            assert_eq!(reap_calls.load(Ordering::Acquire), 0);
            assert_eq!(managed.try_wait(), Ok(None));

            assert_eq!(managed.kill(), Ok(()));
            assert_eq!(reap_calls.load(Ordering::Acquire), 1);
            assert!(!managed.is_active());
            assert!(managed.streams.stdout.is_none());
            assert!(managed.streams.stderr.is_none());
            assert!(managed.try_wait().is_err());
        }

        #[test]
        fn failed_kill_allows_recovering_natural_exit_and_streams() {
            use std::io;
            use std::sync::atomic::{AtomicUsize, Ordering};

            use super::super::super::{
                ActiveChild, LeaderPollStatus, ManagedProcess, OutputStreamSlot,
                POST_EXIT_STREAM_DRAIN_GRACE_MS, StreamSlots,
            };

            let reap_calls = Arc::new(AtomicUsize::new(0));
            let child = FakeManagedChild::new(
                vec![
                    Ok(LeaderPollStatus::Running),
                    Ok(LeaderPollStatus::Running),
                    Ok(LeaderPollStatus::ExitedUnreaped),
                ],
                vec![Ok(Some(ProcessExit::SUCCESS))],
                vec![Err(io::Error::new(io::ErrorKind::PermissionDenied, "EPERM")), Ok(())],
                Arc::clone(&reap_calls),
            );
            let mut managed = ManagedProcess {
                lifecycle: super::super::super::ManagedLifecycle::Active(ActiveChild::running(
                    child,
                )),
                streams: StreamSlots {
                    stdin: None,
                    stdout: Some(OutputStreamSlot::ready_ok(b"real-stdout".to_vec())),
                    stderr: Some(OutputStreamSlot::ready_ok(b"real-stderr".to_vec())),
                },
                clock: ManualClock::new(),
                deadline: MonotonicInstant::from_millis(60_000),
                timeout: CliTimeoutSecs::DEFAULT,
                post_exit_grace_ms: POST_EXIT_STREAM_DRAIN_GRACE_MS,
                leader_probe_interval_ms: 0,
                last_leader_probe: None,
            };

            assert!(matches!(
                managed.kill(),
                Err(ProcessError::IoFailed(ref detail)) if detail.contains("EPERM")
            ));
            assert_eq!(reap_calls.load(Ordering::Acquire), 0);
            assert_eq!(managed.try_wait(), Ok(None));
            assert_eq!(
                managed.try_wait(),
                Ok(Some(ProcessOutput::new(
                    ProcessExit::SUCCESS,
                    "real-stdout".to_owned(),
                    "real-stderr".to_owned()
                )))
            );
            assert!(!managed.is_active());
        }

        mod output_at_a_kill {
            use std::sync::atomic::AtomicUsize;

            use super::super::super::super::{
                LeaderPollStatus, ManagedProcess, OutputStreamSlot, ProcessStopStatus, StreamSlots,
            };
            use super::*;

            const OUTPUT: &str = "answer";

            /// A child that the first question finds in the state `first`, and that exits with 0.
            fn child_with(
                first: LeaderPollStatus,
                stdout: OutputStreamSlot,
            ) -> ManagedProcess<FakeManagedChild, ManualClock> {
                let child = FakeManagedChild::new(
                    vec![Ok(first), Ok(LeaderPollStatus::ExitedUnreaped)],
                    vec![Ok(Some(ProcessExit::SUCCESS))],
                    vec![Ok(())],
                    Arc::new(AtomicUsize::new(0)),
                );
                let mut managed = managed_for_test(child);
                managed.streams = StreamSlots { stdin: None, stdout: Some(stdout), stderr: None };
                managed
            }

            fn answer() -> OutputStreamSlot {
                OutputStreamSlot::ready_ok(OUTPUT.as_bytes().to_vec())
            }

            #[test]
            fn counts_once_if_the_child_had_ended_by_itself() {
                for killed_first in [true, false] {
                    let mut managed = child_with(LeaderPollStatus::ExitedUnreaped, answer());
                    if killed_first {
                        assert_eq!(managed.kill(), Ok(()));
                    }
                    let output = managed.poll_stop_status().into_output();
                    assert_eq!(output.map(|output| output.stdout), Some(OUTPUT.to_owned()));
                    let again = managed.poll_stop_status();
                    assert!(matches!(again, ProcessStopStatus::ConfirmedStopped(_)));
                    assert!(managed.try_wait().is_err());
                }
            }

            /// The port doesn't say which signal it sends, so this child may have caught it.
            #[test]
            fn does_not_count_if_the_child_ended_after_the_kill() {
                let mut managed = child_with(LeaderPollStatus::Running, answer());
                assert_eq!(managed.kill(), Ok(()));
                let status = managed.poll_stop_status();
                assert!(matches!(status, ProcessStopStatus::ConfirmedStopped(_)));
                assert!(managed.try_wait().is_err());
            }

            #[test]
            fn does_not_count_after_the_time_limit() {
                let mut managed = child_with(LeaderPollStatus::ExitedUnreaped, answer());
                let _ = managed.clock.advance_millis(60_000);
                assert_eq!(managed.kill(), Ok(()));
                let status = managed.poll_stop_status();
                assert!(matches!(status, ProcessStopStatus::ConfirmedStopped(_)));
            }

            #[test]
            fn stays_an_error_if_it_was_too_much() {
                let too_much = OutputStreamSlot::ready_ok(vec![b'a'; MAX_PROCESS_OUTPUT_BYTES + 1]);
                let mut managed = child_with(LeaderPollStatus::ExitedUnreaped, too_much);
                assert_eq!(managed.kill(), Ok(()));
                let status = managed.poll_stop_status();
                assert!(matches!(status, ProcessStopStatus::ConfirmedStopped(_)));
                let error = managed.try_wait().err().map(|error| error.to_string());
                assert!(error.is_some_and(|error| error.contains("exceeded")));
            }

            /// Nobody knows whether the kill that failed had reached the child.
            #[test]
            fn does_not_count_if_the_child_ended_after_a_kill_that_failed() {
                let (_tx, stream) = ChildOutputStream::paired();
                let child = FakeManagedChild::new(
                    vec![Ok(LeaderPollStatus::Running), Ok(LeaderPollStatus::ExitedUnreaped)],
                    vec![Ok(Some(ProcessExit::SUCCESS))],
                    vec![Err(std::io::ErrorKind::PermissionDenied.into()), Ok(())],
                    Arc::new(AtomicUsize::new(0)),
                );
                let mut managed = managed_for_test(child);
                managed.streams =
                    StreamSlots { stdin: None, stdout: Some(stream.into_slot()), stderr: None };
                assert!(managed.kill().is_err());
                assert_eq!(managed.try_wait(), Ok(None));
                assert_eq!(managed.kill(), Ok(()));
                let status = managed.poll_stop_status();
                assert!(matches!(status, ProcessStopStatus::ConfirmedStopped(_)));
            }

            /// The state of a child that had ended by itself, and the sender of its output.
            fn waits_for_output(
                at_ms: u64,
                killed: bool,
            ) -> (crate::ChildOutputSender, ManagedProcess<FakeManagedChild, ManualClock>)
            {
                let (tx, stream) = ChildOutputStream::paired();
                let mut managed = child_with(LeaderPollStatus::ExitedUnreaped, stream.into_slot());
                let _ = managed.clock.advance_millis(at_ms);
                if killed {
                    assert!(managed.kill().is_err());
                }
                assert_eq!(managed.try_wait(), Ok(None));
                (tx, managed)
            }

            /// The limit is at 60 s. The exit is seen 10 ms before it.
            #[test]
            fn is_not_waited_for_after_the_time_limit() {
                for killed in [false, true] {
                    let (tx, mut managed) = waits_for_output(59_990, killed);
                    let _ = managed.clock.advance_millis(9);
                    assert_eq!(managed.try_wait(), Ok(None));
                    assert!(tx.send_bytes(OUTPUT.as_bytes().to_vec()));
                    tx.finish();
                    let output = managed.try_wait().ok().flatten();
                    assert_eq!(output.map(|output| output.stdout), Some(OUTPUT.to_owned()));

                    let (tx, mut managed) = waits_for_output(59_990, killed);
                    let _ = managed.clock.advance_millis(10);
                    // It is complete, but too late.
                    assert!(tx.send_bytes(OUTPUT.as_bytes().to_vec()));
                    tx.finish();
                    if killed {
                        assert_eq!(managed.kill(), Ok(()));
                        let status = managed.poll_stop_status();
                        assert!(matches!(status, ProcessStopStatus::ConfirmedStopped(_)));
                    }
                    assert!(matches!(managed.try_wait(), Err(ProcessError::TimedOut { .. })));
                }
            }

            /// A kill doesn't give the output more time than the poll before it.
            #[test]
            fn is_waited_for_from_the_first_sight_of_the_exit() {
                let grace_ms = super::super::super::super::POST_EXIT_STREAM_DRAIN_GRACE_MS;
                for arrives_in_time in [true, false] {
                    let (tx, mut managed) = waits_for_output(5, false);
                    let _ = managed.clock.advance_millis(grace_ms - 1);
                    assert!(managed.kill().is_err());
                    if arrives_in_time {
                        assert!(tx.send_bytes(OUTPUT.as_bytes().to_vec()));
                        tx.finish();
                    } else {
                        let _ = managed.clock.advance_millis(1);
                        #[cfg(unix)]
                        {
                            assert_eq!(managed.try_wait(), Ok(None));
                            assert!(tx.send_bytes(more_than_a_pipe_holds()));
                        }
                    }
                    assert_eq!(managed.kill(), Ok(()));
                    let output = managed.poll_stop_status().into_output();
                    let expected = arrives_in_time.then(|| OUTPUT.to_owned());
                    assert_eq!(output.map(|output| output.stdout), expected);
                    assert!(managed.try_wait().is_err());
                }
            }

            /// A descendant holds the stream open. The mark says that the leader's part is here.
            #[test]
            fn counts_at_the_end_of_its_time_only_if_all_of_the_leader_was_read() {
                let grace_ms = super::super::super::super::POST_EXIT_STREAM_DRAIN_GRACE_MS;
                for (killed, all_read) in
                    [(false, false), (false, true), (true, false), (true, true)]
                {
                    let (tx, mut managed) = waits_for_output(5, killed);
                    assert!(tx.send_bytes(OUTPUT.as_bytes().to_vec()));
                    if all_read {
                        assert!(tx.leader_output_was_read());
                    }
                    let _ = managed.clock.advance_millis(grace_ms - 1);
                    assert_eq!(managed.try_wait(), Ok(None));
                    let _ = managed.clock.advance_millis(1);
                    #[cfg(unix)]
                    if !all_read {
                        assert_eq!(managed.try_wait(), Ok(None));
                        assert!(tx.send_bytes(more_than_a_pipe_holds()));
                    }
                    let output = if killed {
                        assert_eq!(managed.kill(), Ok(()));
                        managed.poll_stop_status().into_output()
                    } else {
                        let end = managed.try_wait();
                        let incomplete = matches!(end, Err(ProcessError::IncompleteOutput(_)));
                        assert_eq!(incomplete, !all_read && cfg!(unix));
                        end.ok().flatten()
                    };
                    // Other systems have no reader that can tell.
                    let counts = all_read || !killed && !cfg!(unix);
                    let expected = counts.then(|| OUTPUT.to_owned());
                    assert_eq!(output.map(|output| output.stdout), expected, "{killed}");
                }
            }

            /// The exit is seen by a kill that fails until the time of the output is over, or by one
            /// question. That finds nothing left, or a descendant that still runs. The reader must
            /// have been told of the exit by then, or complete output would not count.
            #[test]
            fn counts_at_the_end_of_its_time_however_the_exit_was_seen() {
                use super::super::super::super::output_reader::{
                    LeaderExit, ReadyPipe, read_watched_stream_chunks,
                };
                use super::super::super::super::streams::StreamChunk;

                /// Nothing is there, and the stream stays open.
                struct Empty;

                impl std::io::Read for Empty {
                    fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
                        Err(std::io::Error::other("read without output"))
                    }
                }

                impl ReadyPipe for Empty {
                    fn is_ready(&self, wait_ms: u8) -> std::io::Result<bool> {
                        thread::sleep(Duration::from_millis(wait_ms.into()));
                        Ok(false)
                    }
                }

                for (killed, descendant_runs) in [(true, false), (false, false), (false, true)] {
                    let exit = LeaderExit::default();
                    let watch = exit.watch();
                    let (read, from_reader) = std::sync::mpsc::channel();
                    let reader = thread::spawn(move || {
                        read_watched_stream_chunks(Empty, 1_024, &read, &watch);
                    });
                    let (tx, rx) = std::sync::mpsc::channel();
                    let mut managed = child_with(
                        LeaderPollStatus::ExitedUnreaped,
                        OutputStreamSlot::watched(rx, exit),
                    );
                    assert!(tx.send(StreamChunk::Data(OUTPUT.as_bytes().to_vec())).is_ok());
                    if let super::super::super::super::ManagedLifecycle::Active(active) =
                        &mut managed.lifecycle
                    {
                        if killed {
                            let failed = std::io::Error::other("no kill yet");
                            active.child.kill_outcomes.push_front(Err(failed));
                        }
                        if descendant_runs {
                            let runs = Ok(GroupProbeStatus::LiveMembersRemain);
                            active.child.group_checks.push_front(runs);
                        }
                    }
                    if killed {
                        assert!(managed.kill().is_err());
                    } else {
                        assert!(!managed.poll_stop_status().is_confirmed());
                    }
                    assert_eq!(managed.is_active(), killed || descendant_runs);
                    let mark = from_reader.recv_timeout(Duration::from_secs(10));
                    assert!(matches!(mark, Ok(StreamChunk::LeaderOutputRead(_))));
                    assert!(mark.is_ok_and(|mark| tx.send(mark).is_ok()));
                    let grace_ms = super::super::super::super::POST_EXIT_STREAM_DRAIN_GRACE_MS;
                    let _ = managed.clock.advance_millis(grace_ms);
                    assert_eq!(managed.kill(), Ok(()));
                    let output = managed.poll_stop_status().into_output();
                    assert_eq!(output.map(|output| output.stdout), Some(OUTPUT.to_owned()));
                    // The stream is gone, so the reader ends.
                    let started = Instant::now();
                    while !reader.is_finished() {
                        assert!(
                            started.elapsed() < Duration::from_secs(10),
                            "the reader still runs"
                        );
                        thread::sleep(Duration::from_millis(1));
                    }
                }
            }

            #[test]
            fn is_waited_for_by_a_poll_too() {
                let (tx, stream) = ChildOutputStream::paired();
                let mut managed = child_with(LeaderPollStatus::ExitedUnreaped, stream.into_slot());
                assert!(managed.kill().is_err());
                assert!(!managed.is_active());
                assert_eq!(managed.try_wait(), Ok(None));
                assert!(tx.send_bytes(OUTPUT.as_bytes().to_vec()));
                tx.finish();
                let output = managed.try_wait().ok().flatten();
                assert_eq!(output.map(|output| output.stdout), Some(OUTPUT.to_owned()));
            }
        }

        #[test]
        fn kill_fails_closed_on_invalid_input_and_bounded_reap_without_blocking() {
            use std::io;
            use std::sync::atomic::{AtomicUsize, Ordering};

            use super::super::super::{
                ActiveChild, ManagedProcess, POST_EXIT_STREAM_DRAIN_GRACE_MS, StreamSlots,
                kill_and_reap,
            };

            // InvalidInput from send_kill MUST NOT bypass error handling or enter blocking wait.
            let reap_calls = Arc::new(AtomicUsize::new(0));
            let child = FakeManagedChild::new(
                vec![],
                vec![],
                vec![Err(io::Error::new(io::ErrorKind::InvalidInput, "missing process group"))],
                Arc::clone(&reap_calls),
            );
            let mut managed = ManagedProcess {
                lifecycle: super::super::super::ManagedLifecycle::Active(ActiveChild::running(
                    child,
                )),
                streams: StreamSlots { stdin: None, stdout: None, stderr: None },
                clock: ManualClock::new(),
                deadline: MonotonicInstant::from_millis(60_000),
                timeout: CliTimeoutSecs::DEFAULT,
                post_exit_grace_ms: POST_EXIT_STREAM_DRAIN_GRACE_MS,
                leader_probe_interval_ms: 0,
                last_leader_probe: None,
            };

            assert!(matches!(
                managed.kill(),
                Err(ProcessError::IoFailed(ref detail)) if detail.contains("missing process group")
            ));
            assert_eq!(reap_calls.load(Ordering::Acquire), 0);
            assert!(managed.is_active());

            // Bounded reap returns an error without blocking indefinitely if the child
            // never exits after send_kill succeeds.
            let stuck_clock = Arc::new(ManualClock::new());
            let stuck_reaps = Arc::new(AtomicUsize::new(0));
            let stuck_child =
                FakeManagedChild::new(vec![], vec![], vec![Ok(())], Arc::clone(&stuck_reaps));
            let mut stuck_managed = ManagedProcess {
                lifecycle: super::super::super::ManagedLifecycle::Active(ActiveChild::running(
                    stuck_child,
                )),
                streams: StreamSlots { stdin: None, stdout: None, stderr: None },
                clock: Arc::clone(&stuck_clock),
                deadline: MonotonicInstant::from_millis(60_000),
                timeout: CliTimeoutSecs::DEFAULT,
                post_exit_grace_ms: POST_EXIT_STREAM_DRAIN_GRACE_MS,
                leader_probe_interval_ms: 0,
                last_leader_probe: None,
            };
            assert!(matches!(
                stuck_managed.kill(),
                Err(ProcessError::IoFailed(ref detail)) if detail.contains("bounded reap window")
            ));
            assert!(stuck_managed.is_active());
            assert_eq!(stuck_reaps.load(Ordering::Acquire), 0);

            let unkillable_reaps = Arc::new(AtomicUsize::new(0));
            let mut unkillable = FakeManagedChild::new(
                vec![],
                vec![],
                vec![Err(io::Error::new(io::ErrorKind::PermissionDenied, "EPERM"))],
                Arc::clone(&unkillable_reaps),
            );
            kill_and_reap(&mut unkillable, &ManualClock::new());
            assert_eq!(unkillable_reaps.load(Ordering::Acquire), 0);
        }

        #[test]
        fn macos_eperm_group_parser_requires_zombie_leader_and_zero_living_members() {
            use super::super::super::{
                GroupProbeStatus, parse_proc_stat_pgid, parse_proc_status_is_waitable_zombie,
                parse_ps_group_has_only_zombies, parse_ps_group_stop_state,
                parse_ps_leader_is_zombie, parse_ps_linux_is_waitable_zombie,
            };

            assert_eq!(parse_ps_group_has_only_zombies("42 42 Z\n", 42), Some(true));
            assert_eq!(parse_ps_group_has_only_zombies("42 42 Z+\n43 42 Z\n", 42), Some(true));
            // Living descendant alongside zombie leader MUST NOT confirm empty group.
            assert_eq!(parse_ps_group_has_only_zombies("42 42 Z\n43 42 S\n", 42), Some(false));
            // A member that is exiting can't be signaled any more, so it doesn't count as living.
            assert_eq!(parse_ps_group_has_only_zombies("42 42 ?E\n", 42), Some(true));
            assert_eq!(parse_ps_group_has_only_zombies("42 42 Z\n43 42 ?Es\n", 42), Some(true));
            assert_eq!(parse_ps_group_has_only_zombies("42 42 ?E\n43 42 S\n", 42), Some(false));
            assert_eq!(parse_ps_group_has_only_zombies("43 42 ?E\n", 42), Some(false));
            // But it has not stopped yet.
            assert_eq!(
                parse_ps_group_stop_state("42 42 ?E\n", 42),
                Some(GroupProbeStatus::LiveMembersRemain)
            );
            // Living leader alone MUST NOT confirm empty group.
            assert_eq!(parse_ps_group_has_only_zombies("42 42 S\n", 42), Some(false));
            // Empty output or missing leader row fails closed.
            assert_eq!(parse_ps_group_has_only_zombies("", 42), Some(false));
            assert_eq!(parse_ps_group_has_only_zombies("43 42 Z\n", 42), Some(false));
            // Mismatched PGID or malformed rows return None (fail closed).
            assert_eq!(parse_ps_group_has_only_zombies("42 99 Z\n", 42), None);
            assert_eq!(parse_ps_group_has_only_zombies("bad row\n", 42), None);

            assert_eq!(parse_ps_leader_is_zombie("Z+\n"), Some(true));
            assert_eq!(parse_ps_leader_is_zombie("S\n"), Some(false));
            assert_eq!(parse_ps_leader_is_zombie(""), None);

            // Linux /proc/<pid>/status: zombie leader with live subthreads (Threads: 2)
            // MUST NOT report waitable exit (pthread_exit false positive prevention).
            assert_eq!(
                parse_proc_status_is_waitable_zombie(
                    "Name:\tworker\nState:\tZ (zombie)\nThreads:\t2\n"
                ),
                Some(false)
            );
            assert_eq!(
                parse_proc_status_is_waitable_zombie(
                    "Name:\tworker\nState:\tZ (zombie)\nThreads:\t1\n"
                ),
                Some(true)
            );
            assert_eq!(
                parse_proc_status_is_waitable_zombie(
                    "Name:\tworker\nState:\tX (dead)\nThreads:\t1\n"
                ),
                Some(true)
            );
            assert_eq!(
                parse_proc_status_is_waitable_zombie(
                    "Name:\tworker\nState:\tS (sleeping)\nThreads:\t1\n"
                ),
                Some(false)
            );
            assert_eq!(parse_proc_status_is_waitable_zombie("State:\tZ (zombie)\n"), None);
            assert_eq!(
                parse_proc_status_is_waitable_zombie("State:\tZ (zombie)\nThreads:\t0\n"),
                None
            );
            assert_eq!(parse_proc_status_is_waitable_zombie("malformed"), None);

            // Linux ps fallback also requires nlwp == 1 alongside Z state.
            assert_eq!(parse_ps_linux_is_waitable_zombie("Z 2\n"), Some(false));
            assert_eq!(parse_ps_linux_is_waitable_zombie("Z+ 1\n"), Some(true));
            assert_eq!(parse_ps_linux_is_waitable_zombie("S 1\n"), Some(false));
            assert_eq!(parse_ps_linux_is_waitable_zombie("Z 0\n"), None);
            assert_eq!(parse_ps_linux_is_waitable_zombie("Z\n"), None);
            assert_eq!(parse_ps_linux_is_waitable_zombie(""), None);

            // Post-kill group member parsers reject live descendants and malformed rows.
            assert_eq!(
                parse_ps_group_stop_state("42 42 Z\n", 42),
                Some(GroupProbeStatus::NoLiveMembers)
            );
            assert_eq!(
                parse_ps_group_stop_state("42 42 Z\n43 42 Z\n", 42),
                Some(GroupProbeStatus::NoLiveMembers)
            );
            assert_eq!(
                parse_ps_group_stop_state("42 42 Z\n43 42 S\n", 42),
                Some(GroupProbeStatus::LiveMembersRemain)
            );
            assert_eq!(parse_ps_group_stop_state("", 42), None);
            assert_eq!(parse_ps_group_stop_state("42 99 Z\n", 42), None);
            assert_eq!(parse_proc_stat_pgid(b"42 (my (cmd)) Z 1 42 42"), Some(42));
            assert_eq!(parse_proc_stat_pgid(b"99 (12345678901234\xc3) S 1 77 77"), Some(77));
            assert_eq!(parse_proc_stat_pgid(b"99 (bad\xff) \xff 1 77"), None);
            assert_eq!(parse_proc_stat_pgid(b"99 (ok)"), None);
            assert_eq!(parse_proc_stat_pgid(b"99 (ok) S"), None);
            assert_eq!(parse_proc_stat_pgid(b"99 (ok) S 1"), None);
            assert_eq!(parse_proc_stat_pgid(b"99 (ok) S 1 nope"), None);
            assert_eq!(parse_proc_stat_pgid(b"malformed"), None);
        }

        #[test]
        fn proc_mountinfo_parser_rejects_restricted_hidepid_mounts() {
            use super::super::super::proc_mountinfo_has_unrestricted_visibility;

            assert!(proc_mountinfo_has_unrestricted_visibility(
                "24 22 0:21 / /proc rw,nosuid,nodev,noexec,relatime shared:12 - proc proc rw\n"
            ));
            assert!(proc_mountinfo_has_unrestricted_visibility(
                "24 22 0:21 / /proc rw,relatime - proc proc rw,hidepid=0\n"
            ));
            assert!(proc_mountinfo_has_unrestricted_visibility(
                "24 22 0:21 / /proc rw,hidepid=off - proc proc rw\n"
            ));
            for restricted in [
                "hidepid=1",
                "hidepid=2",
                "hidepid=4",
                "hidepid=noaccess",
                "hidepid=invisible",
                "hidepid=ptraceable",
                "hidepid=",
            ] {
                let super_line =
                    format!("24 22 0:21 / /proc rw,relatime - proc proc rw,{restricted}\n");
                assert!(!proc_mountinfo_has_unrestricted_visibility(&super_line));
                let mount_line = format!("24 22 0:21 / /proc rw,{restricted} - proc proc rw\n");
                assert!(!proc_mountinfo_has_unrestricted_visibility(&mount_line));
            }
            // Stacked overmount takes precedence by parent_id regardless of row order.
            assert!(!proc_mountinfo_has_unrestricted_visibility(
                "24 22 0:21 / /proc rw - proc proc rw\n\
                 25 24 0:22 / /proc rw - proc proc rw,hidepid=2\n"
            ));
            assert!(!proc_mountinfo_has_unrestricted_visibility(
                "25 24 0:22 / /proc rw - proc proc rw,hidepid=2\n\
                 24 22 0:21 / /proc rw - proc proc rw\n"
            ));
            assert!(proc_mountinfo_has_unrestricted_visibility(
                "24 22 0:21 / /proc rw - proc proc rw,hidepid=2\n\
                 25 24 0:22 / /proc rw - proc proc rw,hidepid=0\n"
            ));
            assert!(proc_mountinfo_has_unrestricted_visibility(
                "25 24 0:22 / /proc rw - proc proc rw,hidepid=0\n\
                 24 22 0:21 / /proc rw - proc proc rw,hidepid=2\n"
            ));
            // Non-proc overmount stacked on /proc fails closed regardless of row order.
            assert!(!proc_mountinfo_has_unrestricted_visibility(
                "25 24 0:22 / /proc rw - tmpfs tmpfs rw\n\
                 24 22 0:21 / /proc rw - proc proc rw\n"
            ));
            // Ambiguous stacks, duplicate mount IDs, and cycles fail closed.
            assert!(!proc_mountinfo_has_unrestricted_visibility(
                "24 22 0:21 / /proc rw - proc proc rw\n\
                 25 23 0:22 / /proc rw - proc proc rw\n"
            ));
            assert!(!proc_mountinfo_has_unrestricted_visibility(
                "24 22 0:21 / /proc rw - proc proc rw\n\
                 24 22 0:22 / /proc rw - proc proc rw\n"
            ));
            assert!(!proc_mountinfo_has_unrestricted_visibility(
                "24 25 0:21 / /proc rw - proc proc rw\n\
                 25 24 0:22 / /proc rw - proc proc rw\n"
            ));
            assert!(!proc_mountinfo_has_unrestricted_visibility(
                "25 24 0:22 / /proc rw - proc proc rw\n\
                 24 26 0:21 / /proc rw - proc proc rw\n\
                 26 24 0:23 / /proc rw - proc proc rw\n"
            ));
            assert!(!proc_mountinfo_has_unrestricted_visibility(
                "25 24 0:22 / /proc rw - proc proc rw\n\
                 24 22 0:21 / /proc rw - proc proc rw\n\
                 30 31 0:23 / /proc rw - proc proc rw\n\
                 31 30 0:24 / /proc rw - proc proc rw\n"
            ));
            // Missing, malformed, or non-proc mounts fail closed.
            assert!(!proc_mountinfo_has_unrestricted_visibility(""));
            assert!(!proc_mountinfo_has_unrestricted_visibility("no-separator\n"));
            assert!(!proc_mountinfo_has_unrestricted_visibility(" - proc proc rw\n"));
            assert!(!proc_mountinfo_has_unrestricted_visibility("24 - proc proc rw\n"));
            assert!(!proc_mountinfo_has_unrestricted_visibility("24 22 0:21 / - proc proc rw\n"));
            assert!(!proc_mountinfo_has_unrestricted_visibility(
                "bad 22 0:21 / /proc rw - proc proc rw\n"
            ));
            assert!(!proc_mountinfo_has_unrestricted_visibility(
                "24 bad 0:21 / /proc rw - proc proc rw\n"
            ));
            assert!(!proc_mountinfo_has_unrestricted_visibility(
                "24 22 0:21 / /proc - proc proc rw\n"
            ));
            assert!(!proc_mountinfo_has_unrestricted_visibility(
                "24 22 0:21 / /sys rw - sysfs sysfs rw\n"
            ));
            assert!(!proc_mountinfo_has_unrestricted_visibility("24 22 0:21 / /proc rw - \n"));
            assert!(!proc_mountinfo_has_unrestricted_visibility(
                "24 22 0:21 / /proc rw - tmpfs tmpfs rw\n"
            ));
            assert!(!proc_mountinfo_has_unrestricted_visibility(
                "24 22 0:21 / /proc rw - proc proc\n"
            ));
        }

        #[test]
        fn reap_after_group_kill_refuses_to_reap_while_live_group_members_or_inconclusive_probe_remain()
         {
            use std::io;
            use std::sync::atomic::{AtomicUsize, Ordering};

            use super::super::super::{
                ActiveChild, BOUNDED_REAP_ATTEMPTS, GroupProbeStatus, LeaderPollStatus,
                ManagedProcess, POST_EXIT_STREAM_DRAIN_GRACE_MS, StreamSlots,
            };

            // Case 1: send_kill succeeds (mixed-permission group), but live descendant remains
            // throughout the bounded window -> fails without reaping leader or clearing lifecycle.
            let reaps_live = Arc::new(AtomicUsize::new(0));
            let live_child = FakeManagedChild::new(
                vec![Ok(LeaderPollStatus::ExitedUnreaped)],
                vec![Ok(Some(ProcessExit::Signaled))],
                vec![Ok(())],
                Arc::clone(&reaps_live),
            )
            .with_group_checks(
                (0..BOUNDED_REAP_ATTEMPTS)
                    .map(|_| Ok(GroupProbeStatus::LiveMembersRemain))
                    .collect(),
            );
            let mut live_managed = ManagedProcess {
                lifecycle: super::super::super::ManagedLifecycle::Active(ActiveChild::running(
                    live_child,
                )),
                streams: StreamSlots { stdin: None, stdout: None, stderr: None },
                clock: ManualClock::new(),
                deadline: MonotonicInstant::from_millis(60_000),
                timeout: CliTimeoutSecs::DEFAULT,
                post_exit_grace_ms: POST_EXIT_STREAM_DRAIN_GRACE_MS,
                leader_probe_interval_ms: 0,
                last_leader_probe: None,
            };
            assert!(matches!(
                live_managed.kill(),
                Err(ProcessError::IoFailed(ref detail)) if detail.contains("live process group members")
            ));
            assert!(live_managed.is_active());
            assert_eq!(reaps_live.load(Ordering::Acquire), 0);

            // Case 2: inconclusive group inspection fails conservatively without reaping.
            let reaps_inc = Arc::new(AtomicUsize::new(0));
            let inc_child = FakeManagedChild::new(
                vec![Ok(LeaderPollStatus::ExitedUnreaped)],
                vec![Ok(Some(ProcessExit::Signaled))],
                vec![Ok(())],
                Arc::clone(&reaps_inc),
            )
            .with_group_checks(vec![Err(io::Error::other("inconclusive ps"))]);
            let mut inc_managed = ManagedProcess {
                lifecycle: super::super::super::ManagedLifecycle::Active(ActiveChild::running(
                    inc_child,
                )),
                streams: StreamSlots { stdin: None, stdout: None, stderr: None },
                clock: ManualClock::new(),
                deadline: MonotonicInstant::from_millis(60_000),
                timeout: CliTimeoutSecs::DEFAULT,
                post_exit_grace_ms: POST_EXIT_STREAM_DRAIN_GRACE_MS,
                leader_probe_interval_ms: 0,
                last_leader_probe: None,
            };
            assert!(matches!(
                inc_managed.kill(),
                Err(ProcessError::IoFailed(ref detail)) if detail.contains("inconclusive ps")
            ));
            assert!(inc_managed.is_active());
            assert_eq!(reaps_inc.load(Ordering::Acquire), 0);

            // Case 3: transient live descendant exits on second check -> reaps and clears.
            let reaps_ok = Arc::new(AtomicUsize::new(0));
            let ok_child = FakeManagedChild::new(
                vec![Ok(LeaderPollStatus::ExitedUnreaped)],
                vec![Ok(Some(ProcessExit::Signaled))],
                vec![Ok(())],
                Arc::clone(&reaps_ok),
            )
            .with_group_checks(vec![
                Ok(GroupProbeStatus::LiveMembersRemain),
                Ok(GroupProbeStatus::NoLiveMembers),
            ]);
            let mut ok_managed = ManagedProcess {
                lifecycle: super::super::super::ManagedLifecycle::Active(ActiveChild::running(
                    ok_child,
                )),
                streams: StreamSlots { stdin: None, stdout: None, stderr: None },
                clock: ManualClock::new(),
                deadline: MonotonicInstant::from_millis(60_000),
                timeout: CliTimeoutSecs::DEFAULT,
                post_exit_grace_ms: POST_EXIT_STREAM_DRAIN_GRACE_MS,
                leader_probe_interval_ms: 0,
                last_leader_probe: None,
            };
            assert_eq!(ok_managed.kill(), Ok(()));
            assert!(!ok_managed.is_active());
            assert_eq!(reaps_ok.load(Ordering::Acquire), 1);
        }

        fn managed_for_test(
            child: FakeManagedChild,
        ) -> super::super::super::ManagedProcess<FakeManagedChild, ManualClock> {
            super::super::super::ManagedProcess {
                lifecycle: super::super::super::ManagedLifecycle::Active(
                    super::super::super::ActiveChild::running(child),
                ),
                streams: super::super::super::StreamSlots {
                    stdin: None,
                    stdout: None,
                    stderr: None,
                },
                clock: ManualClock::new(),
                deadline: MonotonicInstant::from_millis(60_000),
                timeout: CliTimeoutSecs::DEFAULT,
                post_exit_grace_ms: super::super::super::POST_EXIT_STREAM_DRAIN_GRACE_MS,
                leader_probe_interval_ms: 0,
                last_leader_probe: None,
            }
        }

        #[test]
        fn restricted_proc_visibility_reaps_exited_leader_and_awaits_group_absence() {
            use std::io;
            use std::sync::atomic::{AtomicUsize, Ordering};

            use super::super::super::{
                BOUNDED_REAP_ATTEMPTS, GroupProbeStatus, LeaderPollStatus, ProcessStopStatus,
            };

            // Case 1: Descendant-free child (e.g. /bin/true under Linux hidepid=2) reaps
            // immediately and confirms ESRCH via kill(-pgid, 0).
            let reaps_true = Arc::new(AtomicUsize::new(0));
            let true_child = FakeManagedChild::new(
                vec![Ok(LeaderPollStatus::ExitedUnreaped)],
                vec![Ok(Some(ProcessExit::SUCCESS))],
                vec![Ok(())],
                Arc::clone(&reaps_true),
            )
            .with_group_checks(vec![Ok(GroupProbeStatus::RestrictedVisibility)])
            .with_reaped_group_absent_checks(vec![Ok(true)]);
            let mut true_managed = managed_for_test(true_child);
            assert_eq!(
                true_managed.try_wait(),
                Ok(Some(ProcessOutput::new(ProcessExit::SUCCESS, String::new(), String::new())))
            );
            assert!(!true_managed.is_active());
            assert_eq!(reaps_true.load(Ordering::Acquire), 1);

            // Case 2: Hidden live descendant remains after leader reap -> kill() preserves
            // LeaderReapedAwaitingGroup without re-killing or double-reaping, and later
            // poll_stop_status() confirms stop once ESRCH arrives.
            let reaps_desc = Arc::new(AtomicUsize::new(0));
            let kills_desc = Arc::new(AtomicUsize::new(0));
            let mut absent_checks: Vec<io::Result<bool>> =
                (0..BOUNDED_REAP_ATTEMPTS).map(|_| Ok(false)).collect();
            absent_checks.push(Ok(false));
            absent_checks.push(Err(io::Error::new(io::ErrorKind::PermissionDenied, "EPERM")));
            absent_checks.push(Ok(true));
            let desc_child = FakeManagedChild::new(
                vec![Ok(LeaderPollStatus::ExitedUnreaped)],
                vec![Ok(Some(ProcessExit::Signaled))],
                vec![Ok(())],
                Arc::clone(&reaps_desc),
            )
            .with_kill_counter(Arc::clone(&kills_desc))
            .with_group_checks(vec![Ok(GroupProbeStatus::RestrictedVisibility)])
            .with_reaped_group_absent_checks(absent_checks);
            let mut desc_managed = managed_for_test(desc_child);
            assert!(desc_managed.kill().is_err());
            assert!(desc_managed.is_active());
            assert_eq!(reaps_desc.load(Ordering::Acquire), 1);
            assert_eq!(kills_desc.load(Ordering::Acquire), 1);

            assert_eq!(desc_managed.poll_stop_status(), ProcessStopStatus::StillRunning);
            assert_eq!(desc_managed.poll_stop_status(), ProcessStopStatus::Inconclusive);
            assert!(desc_managed.poll_stop_status().is_confirmed());
            assert!(!desc_managed.is_active());
            assert_eq!(reaps_desc.load(Ordering::Acquire), 1);
            assert_eq!(kills_desc.load(Ordering::Acquire), 1);

            // Case 3: reap_after_group_kill retries pending try_wait_exit and surfaces errors.
            let retry_child = FakeManagedChild::new(
                vec![Ok(LeaderPollStatus::ExitedUnreaped)],
                vec![Ok(None), Ok(Some(ProcessExit::SUCCESS))],
                vec![Ok(())],
                Arc::new(AtomicUsize::new(0)),
            )
            .with_group_checks(vec![
                Ok(GroupProbeStatus::RestrictedVisibility),
                Ok(GroupProbeStatus::RestrictedVisibility),
            ])
            .with_reaped_group_absent_checks(vec![Err(io::Error::other("eperm")), Ok(true)]);
            let mut retry_managed = managed_for_test(retry_child);
            assert!(retry_managed.kill().is_err());
            assert!(retry_managed.is_active());
            assert_eq!(retry_managed.kill(), Ok(()));

            let wait_err_child = FakeManagedChild::new(
                vec![Ok(LeaderPollStatus::ExitedUnreaped)],
                vec![Err(io::Error::other("waitpid failed"))],
                vec![Ok(())],
                Arc::new(AtomicUsize::new(0)),
            )
            .with_group_checks(vec![Ok(GroupProbeStatus::RestrictedVisibility)]);
            let mut wait_err_managed = managed_for_test(wait_err_child);
            assert!(matches!(
                wait_err_managed.kill(),
                Err(ProcessError::IoFailed(ref detail)) if detail.contains("waitpid failed")
            ));
        }

        #[test]
        fn restricted_proc_failed_kill_preserves_leader_for_confirm_managed_abort_retry() {
            use std::io;
            use std::sync::atomic::{AtomicUsize, Ordering};

            use super::super::super::{
                GroupProbeStatus, LeaderPollStatus, ProcessStopStatus, confirm_managed_abort,
            };

            // First kill fails with WouldBlock while leader has exited under restricted
            // /proc visibility and a descendant remains alive. confirm_managed_abort must
            // NOT reap the leader during poll_stop_status; it must retry send_kill() on
            // the pinned PGID and only reap once group signaling succeeds.
            let reaps = Arc::new(AtomicUsize::new(0));
            let kills = Arc::new(AtomicUsize::new(0));
            let child = FakeManagedChild::new(
                vec![Ok(LeaderPollStatus::ExitedUnreaped), Ok(LeaderPollStatus::ExitedUnreaped)],
                vec![Ok(Some(ProcessExit::Signaled))],
                vec![Err(io::Error::new(io::ErrorKind::WouldBlock, "EAGAIN")), Ok(())],
                Arc::clone(&reaps),
            )
            .with_kill_counter(Arc::clone(&kills))
            .with_group_checks(vec![
                Ok(GroupProbeStatus::RestrictedVisibility),
                Ok(GroupProbeStatus::RestrictedVisibility),
            ])
            .with_reaped_group_absent_checks(vec![Ok(false), Ok(true)]);
            let mut managed = managed_for_test(child);

            assert_eq!(confirm_managed_abort(&mut managed, None), Ok(()));
            assert!(!managed.is_active());
            assert_eq!(kills.load(Ordering::Acquire), 2);
            assert_eq!(reaps.load(Ordering::Acquire), 1);

            // Direct poll_stop_status before any successful kill must also preserve the
            // leader unreaped so a later kill() still signals the pinned PGID.
            let reaps_direct = Arc::new(AtomicUsize::new(0));
            let kills_direct = Arc::new(AtomicUsize::new(0));
            let direct_child = FakeManagedChild::new(
                vec![Ok(LeaderPollStatus::ExitedUnreaped), Ok(LeaderPollStatus::ExitedUnreaped)],
                vec![Ok(Some(ProcessExit::Signaled))],
                vec![Err(io::Error::new(io::ErrorKind::WouldBlock, "EAGAIN")), Ok(())],
                Arc::clone(&reaps_direct),
            )
            .with_kill_counter(Arc::clone(&kills_direct))
            .with_group_checks(vec![
                Ok(GroupProbeStatus::RestrictedVisibility),
                Ok(GroupProbeStatus::RestrictedVisibility),
            ])
            .with_reaped_group_absent_checks(vec![Ok(true)]);
            let mut direct_managed = managed_for_test(direct_child);
            assert!(direct_managed.kill().is_err());
            assert_eq!(direct_managed.poll_stop_status(), ProcessStopStatus::Inconclusive);
            assert_eq!(reaps_direct.load(Ordering::Acquire), 0);
            assert_eq!(direct_managed.kill(), Ok(()));
            assert_eq!(kills_direct.load(Ordering::Acquire), 2);
            assert_eq!(reaps_direct.load(Ordering::Acquire), 1);

            // When all MAX_SYNC_CLEANUP_RETRIES + 1 kill attempts fail under restricted
            // /proc while the leader already exited and descendants are gone, the final
            // post-exhaustion probe reaps the leader and confirms termination cleanly.
            let reaps_exhausted = Arc::new(AtomicUsize::new(0));
            let kills_exhausted = Arc::new(AtomicUsize::new(0));
            let total_attempts = super::super::super::MAX_SYNC_CLEANUP_RETRIES + 1;
            let exhausted_child = FakeManagedChild::new(
                (0..total_attempts + 2).map(|_| Ok(LeaderPollStatus::ExitedUnreaped)).collect(),
                vec![Ok(Some(ProcessExit::Signaled))],
                (0..total_attempts)
                    .map(|_| Err(io::Error::new(io::ErrorKind::PermissionDenied, "EPERM")))
                    .collect(),
                Arc::clone(&reaps_exhausted),
            )
            .with_kill_counter(Arc::clone(&kills_exhausted))
            .with_group_checks(
                (0..total_attempts + 2)
                    .map(|_| Ok(GroupProbeStatus::RestrictedVisibility))
                    .collect(),
            )
            .with_reaped_group_absent_checks(vec![Ok(true)]);
            let mut exhausted_managed = managed_for_test(exhausted_child);
            assert_eq!(confirm_managed_abort(&mut exhausted_managed, None), Ok(()));
            assert!(!exhausted_managed.is_active());
            assert_eq!(kills_exhausted.load(Ordering::Acquire), total_attempts);
            assert_eq!(reaps_exhausted.load(Ordering::Acquire), 1);
        }

        #[test]
        fn restricted_proc_visibility_poll_stop_status_tracks_reaped_leader_state() {
            use std::io;
            use std::sync::atomic::{AtomicUsize, Ordering};

            use super::super::super::{
                BOUNDED_REAP_ATTEMPTS, ChildReapState, ConfirmedTermination, GroupProbeStatus,
                LeaderPollStatus, ProcessStopStatus,
            };

            // Once send_kill() succeeded while the leader was still unreaped
            // (GroupKillSentUnreaped), poll_stop_status can reap the exited leader and
            // confirm ESRCH without re-signaling a potentially reused PGID.
            let reaps_poll = Arc::new(AtomicUsize::new(0));
            let kills_poll = Arc::new(AtomicUsize::new(0));
            let poll_ok_child = FakeManagedChild::new(
                vec![Ok(LeaderPollStatus::ExitedUnreaped)],
                vec![Ok(Some(ProcessExit::SUCCESS))],
                vec![],
                Arc::clone(&reaps_poll),
            )
            .with_kill_counter(Arc::clone(&kills_poll))
            .with_group_checks(vec![Ok(GroupProbeStatus::RestrictedVisibility)])
            .with_reaped_group_absent_checks(vec![Ok(true)]);
            let mut poll_ok_managed = managed_for_test(poll_ok_child);
            if let ManagedLifecycle::Active(active) = &mut poll_ok_managed.lifecycle {
                active.reap_state = ChildReapState::GroupKillSentUnreaped;
            }
            assert!(poll_ok_managed.poll_stop_status().is_confirmed());
            assert_eq!(reaps_poll.load(Ordering::Acquire), 1);
            assert_eq!(kills_poll.load(Ordering::Acquire), 0);

            // Exercise Running -> RunningAfterGroupKill via kill() when leader stays
            // unreaped through the bounded reap window, then poll_stop_status transitions
            // through Ok(None), Err, and Ok(Some) -> LeaderReapedAwaitingGroup.
            let kills_pending = Arc::new(AtomicUsize::new(0));
            let group_checks: Vec<io::Result<GroupProbeStatus>> = (0..BOUNDED_REAP_ATTEMPTS + 3)
                .map(|_| Ok(GroupProbeStatus::RestrictedVisibility))
                .collect();
            let mut wait_outcomes: Vec<io::Result<Option<ProcessExit>>> =
                (0..BOUNDED_REAP_ATTEMPTS).map(|_| Ok(None)).collect();
            wait_outcomes.push(Ok(None));
            wait_outcomes.push(Err(io::Error::other("wait err")));
            wait_outcomes.push(Ok(Some(ProcessExit::SUCCESS)));
            let poll_pending_child = FakeManagedChild::new(
                vec![
                    Ok(LeaderPollStatus::Running),
                    Ok(LeaderPollStatus::ExitedUnreaped),
                    Ok(LeaderPollStatus::ExitedUnreaped),
                    Ok(LeaderPollStatus::ExitedUnreaped),
                ],
                wait_outcomes,
                vec![Ok(())],
                Arc::new(AtomicUsize::new(0)),
            )
            .with_kill_counter(Arc::clone(&kills_pending))
            .with_group_checks(group_checks)
            .with_reaped_group_absent_checks(vec![
                Ok(false),
                Err(io::Error::other("eperm")),
                Ok(true),
            ]);
            let mut poll_pending_managed = managed_for_test(poll_pending_child);
            assert!(poll_pending_managed.kill().is_err());
            assert_eq!(kills_pending.load(Ordering::Acquire), 1);
            assert_eq!(poll_pending_managed.poll_stop_status(), ProcessStopStatus::StillRunning);
            assert_eq!(poll_pending_managed.poll_stop_status(), ProcessStopStatus::Inconclusive);
            assert_eq!(poll_pending_managed.poll_stop_status(), ProcessStopStatus::StillRunning);
            assert_eq!(poll_pending_managed.poll_stop_status(), ProcessStopStatus::Inconclusive);
            let confirmed = poll_pending_managed.poll_stop_status().termination();
            assert_eq!(
                confirmed.map(ConfirmedTermination::basis),
                Some(TerminationProofBasis::LeaderReapedGroupAbsent)
            );

            // After reaping in poll_stop_status under RunningAfterGroupKill, a subsequent
            // kill() checks confirm_reaped_group_absent() WITHOUT calling send_kill() again.
            let kills_eperm = Arc::new(AtomicUsize::new(0));
            let poll_eperm_child = FakeManagedChild::new(
                vec![Ok(LeaderPollStatus::ExitedUnreaped)],
                vec![Ok(Some(ProcessExit::SUCCESS))],
                vec![],
                Arc::new(AtomicUsize::new(0)),
            )
            .with_kill_counter(Arc::clone(&kills_eperm))
            .with_group_checks(vec![Ok(GroupProbeStatus::RestrictedVisibility)])
            .with_reaped_group_absent_checks(vec![Err(io::Error::other("eperm")), Ok(true)]);
            let mut poll_eperm_managed = managed_for_test(poll_eperm_child);
            if let ManagedLifecycle::Active(active) = &mut poll_eperm_managed.lifecycle {
                active.reap_state = ChildReapState::GroupKillSentUnreaped;
            }
            assert_eq!(poll_eperm_managed.poll_stop_status(), ProcessStopStatus::Inconclusive);
            assert_eq!(poll_eperm_managed.kill(), Ok(()));
            assert_eq!(kills_eperm.load(Ordering::Acquire), 0);
        }

        #[test]
        fn abort_or_adopt_on_drop_retains_ownership_until_child_is_reaped() {
            use std::io;
            use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
            use std::sync::mpsc;

            use super::super::super::{
                ActiveChild, GroupKillOutcome, GroupProbeStatus, LeaderPollStatus,
                ManagedChildPort, ManagedProcess, POST_EXIT_STREAM_DRAIN_GRACE_MS, StreamSlots,
            };

            struct SignalingChild {
                allow_reap: Arc<AtomicBool>,
                kill_calls: Arc<AtomicUsize>,
                reaped_tx: Option<mpsc::SyncSender<()>>,
            }

            impl ManagedChildPort for SignalingChild {
                fn poll_leader_state(&mut self) -> io::Result<LeaderPollStatus> {
                    Ok(LeaderPollStatus::Running)
                }

                fn try_wait_exit(&mut self) -> io::Result<Option<ProcessExit>> {
                    if self.allow_reap.load(Ordering::Acquire) {
                        if let Some(tx) = self.reaped_tx.take() {
                            let _ = tx.send(());
                        }
                        Ok(Some(ProcessExit::Signaled))
                    } else {
                        Ok(None)
                    }
                }

                fn kill_process_group(&mut self) -> io::Result<GroupKillOutcome> {
                    Ok(GroupKillOutcome::Signaled)
                }

                fn kill_direct_child(&mut self) -> io::Result<()> {
                    let _ = self.kill_calls.fetch_add(1, Ordering::AcqRel);
                    if self.allow_reap.load(Ordering::Acquire) {
                        Ok(())
                    } else {
                        Err(io::Error::new(io::ErrorKind::PermissionDenied, "EPERM"))
                    }
                }

                fn probe_group_stopped(&mut self) -> io::Result<GroupProbeStatus> {
                    Ok(GroupProbeStatus::NoLiveMembers)
                }
            }

            let allow_reap = Arc::new(AtomicBool::new(false));
            let kill_calls = Arc::new(AtomicUsize::new(0));
            let (reaped_tx, reaped_rx) = mpsc::sync_channel::<()>(1);
            let mut managed = ManagedProcess {
                lifecycle: super::super::super::ManagedLifecycle::Active(ActiveChild::running(
                    SignalingChild {
                        allow_reap: Arc::clone(&allow_reap),
                        kill_calls: Arc::clone(&kill_calls),
                        reaped_tx: Some(reaped_tx),
                    },
                )),
                streams: StreamSlots { stdin: None, stdout: None, stderr: None },
                clock: ManualClock::new(),
                deadline: MonotonicInstant::from_millis(60_000),
                timeout: CliTimeoutSecs::DEFAULT,
                post_exit_grace_ms: POST_EXIT_STREAM_DRAIN_GRACE_MS,
                leader_probe_interval_ms: 0,
                last_leader_probe: None,
            };

            // Initial drop kill fails; orphan reaper takes ownership instead of dropping child.
            managed.abort_or_adopt_on_drop();
            assert!(!managed.is_active());
            assert!(kill_calls.load(Ordering::Acquire) >= 1);

            // Release child later: orphan reaper keeps polling and reaps it cleanly.
            allow_reap.store(true, Ordering::Release);
            assert_eq!(reaped_rx.recv_timeout(Duration::from_secs(5)), Ok(()));
            assert!(kill_calls.load(Ordering::Acquire) >= 2);
        }

        #[test]
        fn cancel_during_post_exit_drain_kills_group_before_reaping_leader() {
            use std::sync::atomic::{AtomicUsize, Ordering};
            use std::sync::mpsc;

            use super::super::super::{
                ActiveChild, LeaderPollStatus, ManagedProcess, OutputStreamSlot,
                POST_EXIT_STREAM_DRAIN_GRACE_MS, ProcessStopStatus, StreamChunk, StreamSlots,
            };

            let (_tx, rx) = mpsc::channel::<StreamChunk>();
            let reap_calls = Arc::new(AtomicUsize::new(0));
            let child = FakeManagedChild::new(
                vec![Ok(LeaderPollStatus::ExitedUnreaped)],
                vec![Ok(Some(ProcessExit::SUCCESS))],
                vec![Ok(())],
                Arc::clone(&reap_calls),
            );
            let mut managed = ManagedProcess {
                lifecycle: super::super::super::ManagedLifecycle::Active(ActiveChild::running(
                    child,
                )),
                streams: StreamSlots {
                    stdin: None,
                    stdout: Some(OutputStreamSlot::pending(rx)),
                    stderr: None,
                },
                clock: ManualClock::new(),
                deadline: MonotonicInstant::from_millis(60_000),
                timeout: CliTimeoutSecs::DEFAULT,
                post_exit_grace_ms: POST_EXIT_STREAM_DRAIN_GRACE_MS,
                leader_probe_interval_ms: 0,
                last_leader_probe: None,
            };

            // Leader exits as unreaped zombie while descendant holds stdout open:
            // enters Draining without reaping leader.
            assert_eq!(managed.try_wait(), Ok(None));
            assert!(managed.is_active());
            assert_eq!(reap_calls.load(Ordering::Acquire), 0);

            // Cancellation during Draining kills the process group while PGID is
            // still pinned and reaps the leader cleanly.
            assert!(managed.kill().is_err());
            assert_eq!(reap_calls.load(Ordering::Acquire), 1);
            assert!(!managed.is_active());

            // The end of the output never comes, so it is given up after its time.
            assert_eq!(managed.poll_stop_status(), ProcessStopStatus::Inconclusive);
            let _ = managed.clock.advance_millis(POST_EXIT_STREAM_DRAIN_GRACE_MS - 1);
            assert!(managed.kill().is_err());
            let _ = managed.clock.advance_millis(1);
            assert_eq!(managed.kill(), Ok(()));
            assert!(matches!(managed.poll_stop_status(), ProcessStopStatus::ConfirmedStopped(_)));
        }

        #[test]
        fn stream_error_retains_running_child_when_cleanup_kill_fails() {
            use std::io;
            use std::sync::atomic::{AtomicUsize, Ordering};

            use super::super::super::{
                ActiveChild, ManagedProcess, OutputStreamSlot, POST_EXIT_STREAM_DRAIN_GRACE_MS,
                StreamSlots,
            };

            let reap_calls = Arc::new(AtomicUsize::new(0));
            let child = FakeManagedChild::new(
                vec![],
                vec![Ok(Some(ProcessExit::Signaled))],
                vec![Err(io::Error::new(io::ErrorKind::PermissionDenied, "EPERM")), Ok(())],
                Arc::clone(&reap_calls),
            );
            let mut managed = ManagedProcess {
                lifecycle: super::super::super::ManagedLifecycle::Active(ActiveChild::running(
                    child,
                )),
                streams: StreamSlots {
                    stdin: None,
                    stdout: Some(OutputStreamSlot::ready_err(
                        "process output stream exceeded byte limit".to_owned(),
                    )),
                    stderr: None,
                },
                clock: ManualClock::new(),
                deadline: MonotonicInstant::from_millis(60_000),
                timeout: CliTimeoutSecs::DEFAULT,
                post_exit_grace_ms: POST_EXIT_STREAM_DRAIN_GRACE_MS,
                leader_probe_interval_ms: 0,
                last_leader_probe: None,
            };

            // Stream overflow triggers cleanup kill, which fails -> handle MUST stay active.
            assert!(matches!(
                managed.try_wait(),
                Err(ProcessError::IoFailed(ref detail)) if detail.contains("byte limit")
            ));
            assert!(managed.is_active());
            assert_eq!(reap_calls.load(Ordering::Acquire), 0);

            // Retrying kill() succeeds, reaps child, and clears active state.
            assert_eq!(managed.kill(), Ok(()));
            assert_eq!(reap_calls.load(Ordering::Acquire), 1);
            assert!(!managed.is_active());
        }

        #[test]
        fn stdin_non_broken_pipe_error_fails_and_pending_stdin_fails_at_drain_deadline() {
            use std::io;
            use std::sync::atomic::AtomicUsize;
            use std::sync::mpsc;

            use super::super::super::{
                ActiveChild, LeaderPollStatus, ManagedProcess, OutputStreamSlot,
                POST_EXIT_STREAM_DRAIN_GRACE_MS, StreamSlot, StreamSlots,
            };

            // Genuine non-BrokenPipe stdin error fails closed immediately.
            let child_err = FakeManagedChild::new(
                vec![],
                vec![Ok(Some(ProcessExit::SUCCESS))],
                vec![Ok(())],
                Arc::new(AtomicUsize::new(0)),
            );
            let mut managed_err = ManagedProcess {
                lifecycle: super::super::super::ManagedLifecycle::Active(ActiveChild::running(
                    child_err,
                )),
                streams: StreamSlots {
                    stdin: Some(StreamSlot::Ready(Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "stdin EACCES",
                    )))),
                    stdout: Some(OutputStreamSlot::ready_ok(b"ok".to_vec())),
                    stderr: None,
                },
                clock: ManualClock::new(),
                deadline: MonotonicInstant::from_millis(60_000),
                timeout: CliTimeoutSecs::DEFAULT,
                post_exit_grace_ms: POST_EXIT_STREAM_DRAIN_GRACE_MS,
                leader_probe_interval_ms: 0,
                last_leader_probe: None,
            };
            assert!(matches!(
                managed_err.try_wait(),
                Err(ProcessError::IoFailed(ref detail)) if detail.contains("stdin EACCES")
            ));
            assert!(!managed_err.is_active());

            // Pending stdin held open past post-exit drain deadline fails closed instead of
            // discarding the incomplete write and returning success.
            let (_tx, rx) = mpsc::sync_channel::<io::Result<()>>(1);
            let child_pending = FakeManagedChild::new(
                vec![Ok(LeaderPollStatus::ExitedUnreaped)],
                vec![Ok(Some(ProcessExit::SUCCESS))],
                vec![Ok(())],
                Arc::new(AtomicUsize::new(0)),
            );
            let mut managed_pending = ManagedProcess {
                lifecycle: super::super::super::ManagedLifecycle::Active(ActiveChild::running(
                    child_pending,
                )),
                streams: StreamSlots {
                    stdin: Some(StreamSlot::Pending { rx, _wanted: None }),
                    stdout: Some(OutputStreamSlot::ready_ok(b"ok".to_vec())),
                    stderr: None,
                },
                clock: ManualClock::new(),
                deadline: MonotonicInstant::from_millis(60_000),
                timeout: CliTimeoutSecs::DEFAULT,
                post_exit_grace_ms: 0,
                leader_probe_interval_ms: 0,
                last_leader_probe: None,
            };
            assert!(matches!(
                managed_pending.try_wait(),
                Err(ProcessError::IoFailed(ref detail))
                    if detail.contains("stdin write did not complete")
            ));
            assert!(!managed_pending.is_active());
        }

        #[test]
        fn stream_error_unwedges_once_group_termination_is_confirmed() {
            use std::io;
            use std::sync::atomic::{AtomicUsize, Ordering};

            use super::super::super::{
                ActiveChild, ManagedProcess, OutputStreamSlot, POST_EXIT_STREAM_DRAIN_GRACE_MS,
                StreamSlots,
            };

            let reap_calls = Arc::new(AtomicUsize::new(0));
            let child = FakeManagedChild::new(
                vec![],
                vec![Ok(Some(ProcessExit::SUCCESS))],
                vec![Err(io::Error::new(io::ErrorKind::PermissionDenied, "EPERM")), Ok(())],
                Arc::clone(&reap_calls),
            );
            let mut managed = ManagedProcess {
                lifecycle: super::super::super::ManagedLifecycle::Active(ActiveChild::running(
                    child,
                )),
                streams: StreamSlots {
                    stdin: None,
                    stdout: Some(OutputStreamSlot::ready_err(
                        "process output stream exceeded byte limit".to_owned(),
                    )),
                    stderr: None,
                },
                clock: ManualClock::new(),
                deadline: MonotonicInstant::from_millis(60_000),
                timeout: CliTimeoutSecs::DEFAULT,
                post_exit_grace_ms: POST_EXIT_STREAM_DRAIN_GRACE_MS,
                leader_probe_interval_ms: 0,
                last_leader_probe: None,
            };

            // First try_wait fails stream + EPERM kill -> handle stays active without reaping.
            assert!(managed.try_wait().is_err());
            assert!(managed.is_active());
            assert_eq!(reap_calls.load(Ordering::Acquire), 0);

            // Once group termination is confirmed, next try_wait reaps and clears active state.
            assert!(managed.try_wait().is_err());
            assert!(!managed.is_active());
            assert_eq!(managed.kill(), Ok(()));
            assert_eq!(reap_calls.load(Ordering::Acquire), 1);
        }

        #[test]
        fn kill_preserves_running_child_when_reap_wait_fails() {
            use std::io;

            use super::super::super::{
                ActiveChild, GroupKillOutcome, LeaderPollStatus, ManagedChildPort, ManagedProcess,
                POST_EXIT_STREAM_DRAIN_GRACE_MS, StreamSlots,
            };

            struct ReapFailsOnce {
                reap_failed: bool,
            }
            impl ManagedChildPort for ReapFailsOnce {
                fn poll_leader_state(&mut self) -> io::Result<LeaderPollStatus> {
                    Ok(LeaderPollStatus::Running)
                }
                fn try_wait_exit(&mut self) -> io::Result<Option<ProcessExit>> {
                    if !self.reap_failed {
                        self.reap_failed = true;
                        return Err(io::Error::other("wait failed"));
                    }
                    Ok(Some(ProcessExit::Signaled))
                }
                fn kill_process_group(&mut self) -> io::Result<GroupKillOutcome> {
                    Ok(GroupKillOutcome::Signaled)
                }
                fn kill_direct_child(&mut self) -> io::Result<()> {
                    Ok(())
                }
                fn probe_group_stopped(&mut self) -> io::Result<GroupProbeStatus> {
                    Ok(GroupProbeStatus::NoLiveMembers)
                }
            }

            let mut managed = ManagedProcess {
                lifecycle: super::super::super::ManagedLifecycle::Active(ActiveChild::running(
                    ReapFailsOnce { reap_failed: false },
                )),
                streams: StreamSlots { stdin: None, stdout: None, stderr: None },
                clock: ManualClock::new(),
                deadline: MonotonicInstant::from_millis(60_000),
                timeout: CliTimeoutSecs::DEFAULT,
                post_exit_grace_ms: POST_EXIT_STREAM_DRAIN_GRACE_MS,
                leader_probe_interval_ms: 0,
                last_leader_probe: None,
            };
            assert!(matches!(
                managed.kill(),
                Err(ProcessError::IoFailed(ref detail)) if detail.contains("wait failed")
            ));
            assert!(managed.is_active());
            assert_eq!(managed.kill(), Ok(()));
            assert!(!managed.is_active());
        }

        #[test]
        fn manual_clock_enforces_exact_wall_clock_deadline_without_sleeping() {
            use std::io;
            use std::sync::atomic::{AtomicUsize, Ordering};

            use super::super::super::{
                ActiveChild, LeaderPollStatus, ManagedProcess, POST_EXIT_STREAM_DRAIN_GRACE_MS,
                StreamSlots,
            };

            let clock = Arc::new(ManualClock::new());
            let reap_calls = Arc::new(AtomicUsize::new(0));
            let timeout = CliTimeoutSecs::const_new::<2>();
            let child = FakeManagedChild::new(
                vec![Ok(LeaderPollStatus::Running), Ok(LeaderPollStatus::Running)],
                vec![Ok(Some(ProcessExit::Signaled))],
                vec![Ok(())],
                Arc::clone(&reap_calls),
            );
            let mut managed = ManagedProcess {
                lifecycle: super::super::super::ManagedLifecycle::Active(ActiveChild::running(
                    child,
                )),
                streams: StreamSlots { stdin: None, stdout: None, stderr: None },
                clock: Arc::clone(&clock),
                deadline: clock.now().saturating_add_millis(timeout.as_millis()),
                timeout,
                post_exit_grace_ms: POST_EXIT_STREAM_DRAIN_GRACE_MS,
                leader_probe_interval_ms: 0,
                last_leader_probe: None,
            };

            assert_eq!(clock.advance_millis(1_999), MonotonicInstant::from_millis(1_999));
            assert_eq!(managed.try_wait(), Ok(None));
            assert!(managed.is_active());
            assert_eq!(reap_calls.load(Ordering::Acquire), 0);

            assert_eq!(clock.advance_millis(1), MonotonicInstant::from_millis(2_000));
            assert_eq!(managed.try_wait(), Err(ProcessError::TimedOut { timeout }));
            assert!(!managed.is_active());
            assert_eq!(reap_calls.load(Ordering::Acquire), 1);

            // When timeout cleanup kill fails, try_wait propagates the termination
            // error (never TimedOut while still active) and preserves the handle so
            // callers never discard a failed group kill.
            let clock2 = Arc::new(ManualClock::new());
            let reap_calls2 = Arc::new(AtomicUsize::new(0));
            let child2 = FakeManagedChild::new(
                vec![Ok(LeaderPollStatus::Running)],
                vec![Ok(Some(ProcessExit::Signaled))],
                vec![Err(io::Error::new(io::ErrorKind::PermissionDenied, "EPERM")), Ok(())],
                Arc::clone(&reap_calls2),
            );
            let mut managed2 = ManagedProcess {
                lifecycle: ManagedLifecycle::Active(ActiveChild::running(child2)),
                streams: StreamSlots { stdin: None, stdout: None, stderr: None },
                clock: Arc::clone(&clock2),
                deadline: clock2.now().saturating_add_millis(timeout.as_millis()),
                timeout,
                post_exit_grace_ms: POST_EXIT_STREAM_DRAIN_GRACE_MS,
                leader_probe_interval_ms: 0,
                last_leader_probe: None,
            };
            assert_eq!(
                clock2.advance_millis(timeout.as_millis()),
                MonotonicInstant::from_millis(timeout.as_millis())
            );
            assert!(matches!(
                managed2.try_wait(),
                Err(ProcessError::IoFailed(ref detail)) if detail.contains("EPERM")
            ));
            assert!(managed2.is_active());
            assert_eq!(managed2.kill(), Ok(()));
            assert!(!managed2.is_active());
            assert_eq!(reap_calls2.load(Ordering::Acquire), 1);
        }

        #[test]
        fn hard_deadline_overrides_late_completion_and_post_exit_draining() {
            use std::sync::atomic::{AtomicUsize, Ordering};
            use std::sync::mpsc;

            use super::super::super::{
                ActiveChild, LeaderPollStatus, ManagedProcess, OutputStreamSlot,
                POST_EXIT_STREAM_DRAIN_GRACE_MS, StreamChunk, StreamSlots,
            };

            // Case 1: leader exited late with ready stdout, polled at/after deadline -> TimedOut.
            let timeout = CliTimeoutSecs::const_new::<2>();
            let clock = Arc::new(ManualClock::new());
            let reaps = Arc::new(AtomicUsize::new(0));
            let child = FakeManagedChild::new(
                vec![Ok(LeaderPollStatus::ExitedUnreaped)],
                vec![Ok(Some(ProcessExit::SUCCESS))],
                vec![Ok(())],
                Arc::clone(&reaps),
            );
            let mut managed = ManagedProcess {
                lifecycle: ManagedLifecycle::Active(ActiveChild::running(child)),
                streams: StreamSlots {
                    stdin: None,
                    stdout: Some(OutputStreamSlot::ready_ok(b"late-success".to_vec())),
                    stderr: None,
                },
                clock: Arc::clone(&clock),
                deadline: clock.now().saturating_add_millis(timeout.as_millis()),
                timeout,
                post_exit_grace_ms: POST_EXIT_STREAM_DRAIN_GRACE_MS,
                leader_probe_interval_ms: 0,
                last_leader_probe: None,
            };
            assert_eq!(clock.advance_millis(2_500), MonotonicInstant::from_millis(2_500));
            assert_eq!(managed.try_wait(), Err(ProcessError::TimedOut { timeout }));
            assert!(!managed.is_active());
            assert_eq!(reaps.load(Ordering::Acquire), 1);

            // Case 2: leader exits before deadline and enters post-exit drain, then
            // hard deadline expires before post_exit_grace_ms -> TimedOut even if
            // stream completes on the late poll.
            let (tx, rx) = mpsc::channel::<StreamChunk>();
            let clock2 = Arc::new(ManualClock::new());
            let reaps2 = Arc::new(AtomicUsize::new(0));
            let child2 = FakeManagedChild::new(
                vec![Ok(LeaderPollStatus::ExitedUnreaped)],
                vec![Ok(Some(ProcessExit::SUCCESS))],
                vec![Ok(())],
                Arc::clone(&reaps2),
            );
            let mut draining = ManagedProcess {
                lifecycle: ManagedLifecycle::Active(ActiveChild::running(child2)),
                streams: StreamSlots {
                    stdin: None,
                    stdout: Some(OutputStreamSlot::pending(rx)),
                    stderr: None,
                },
                clock: Arc::clone(&clock2),
                deadline: clock2.now().saturating_add_millis(timeout.as_millis()),
                timeout,
                post_exit_grace_ms: POST_EXIT_STREAM_DRAIN_GRACE_MS,
                leader_probe_interval_ms: 0,
                last_leader_probe: None,
            };
            assert_eq!(clock2.advance_millis(1_800), MonotonicInstant::from_millis(1_800));
            assert_eq!(draining.try_wait(), Ok(None));
            assert!(draining.is_active());

            // Send EOF after deadline passes (still within 750ms grace from 1800ms).
            assert!(tx.send(StreamChunk::Data(b"late-drain".to_vec())).is_ok());
            assert!(tx.send(StreamChunk::Eof).is_ok());
            assert_eq!(clock2.advance_millis(200), MonotonicInstant::from_millis(2_000));
            assert_eq!(draining.try_wait(), Err(ProcessError::TimedOut { timeout }));
            assert!(!draining.is_active());
            assert_eq!(reaps2.load(Ordering::Acquire), 1);

            // Case 3: poll starts 1ms before deadline, bounded reap sleeps across deadline
            // (1,999 ms -> 2,004 ms) -> classifies as TimedOut while preserving reaped state.
            let clock3 = Arc::new(ManualClock::new());
            let reaps3 = Arc::new(AtomicUsize::new(0));
            let child3 = FakeManagedChild::new(
                vec![Ok(LeaderPollStatus::ExitedUnreaped)],
                vec![
                    Ok(None),
                    Ok(None),
                    Ok(None),
                    Ok(None),
                    Ok(None),
                    Ok(Some(ProcessExit::SUCCESS)),
                ],
                vec![Ok(())],
                Arc::clone(&reaps3),
            );
            let mut crossing = ManagedProcess {
                lifecycle: ManagedLifecycle::Active(ActiveChild::running(child3)),
                streams: StreamSlots {
                    stdin: None,
                    stdout: Some(OutputStreamSlot::ready_ok(b"crossed-deadline".to_vec())),
                    stderr: None,
                },
                clock: Arc::clone(&clock3),
                deadline: clock3.now().saturating_add_millis(timeout.as_millis()),
                timeout,
                post_exit_grace_ms: POST_EXIT_STREAM_DRAIN_GRACE_MS,
                leader_probe_interval_ms: 0,
                last_leader_probe: None,
            };
            assert_eq!(clock3.advance_millis(1_999), MonotonicInstant::from_millis(1_999));
            assert_eq!(crossing.try_wait(), Err(ProcessError::TimedOut { timeout }));
            assert_eq!(clock3.now(), MonotonicInstant::from_millis(2_004));
            assert!(!crossing.is_active());
            assert_eq!(reaps3.load(Ordering::Acquire), 1);
        }

        #[test]
        fn poll_stop_status_confirms_exit_without_issuing_kills_even_past_deadline() {
            use std::io;
            use std::sync::atomic::{AtomicUsize, Ordering};

            use super::super::super::{
                ActiveChild, GroupKillOutcome, GroupProbeStatus, LeaderPollStatus,
                ManagedChildPort, ManagedProcess, POST_EXIT_STREAM_DRAIN_GRACE_MS,
                ProcessStopStatus, StreamSlots,
            };

            struct CountingKillChild {
                leader_polls: std::collections::VecDeque<io::Result<LeaderPollStatus>>,
                group_checks: std::collections::VecDeque<io::Result<GroupProbeStatus>>,
                try_wait_outcomes: std::collections::VecDeque<io::Result<Option<ProcessExit>>>,
                kill_calls: Arc<AtomicUsize>,
            }
            impl ManagedChildPort for CountingKillChild {
                fn poll_leader_state(&mut self) -> io::Result<LeaderPollStatus> {
                    self.leader_polls.pop_front().unwrap_or(Ok(LeaderPollStatus::Running))
                }
                fn try_wait_exit(&mut self) -> io::Result<Option<ProcessExit>> {
                    self.try_wait_outcomes.pop_front().unwrap_or(Ok(None))
                }
                fn kill_process_group(&mut self) -> io::Result<GroupKillOutcome> {
                    Ok(GroupKillOutcome::Signaled)
                }
                fn kill_direct_child(&mut self) -> io::Result<()> {
                    let _ = self.kill_calls.fetch_add(1, Ordering::AcqRel);
                    Err(io::Error::new(io::ErrorKind::PermissionDenied, "EPERM"))
                }
                fn probe_group_stopped(&mut self) -> io::Result<GroupProbeStatus> {
                    self.group_checks.pop_front().unwrap_or(Ok(GroupProbeStatus::NoLiveMembers))
                }
            }

            let timeout = CliTimeoutSecs::const_new::<2>();
            let clock = Arc::new(ManualClock::new());
            let kill_calls = Arc::new(AtomicUsize::new(0));
            let child = CountingKillChild {
                leader_polls: std::collections::VecDeque::from([
                    Ok(LeaderPollStatus::Running),
                    Err(io::Error::other("probe failed")),
                    Ok(LeaderPollStatus::ExitedUnreaped),
                    Ok(LeaderPollStatus::ExitedUnreaped),
                ]),
                group_checks: std::collections::VecDeque::from([
                    Ok(GroupProbeStatus::LiveMembersRemain),
                    Ok(GroupProbeStatus::NoLiveMembers),
                ]),
                try_wait_outcomes: std::collections::VecDeque::from([Ok(Some(
                    ProcessExit::Signaled,
                ))]),
                kill_calls: Arc::clone(&kill_calls),
            };
            let mut managed = ManagedProcess {
                lifecycle: super::super::super::ManagedLifecycle::Active(ActiveChild::running(
                    child,
                )),
                streams: StreamSlots { stdin: None, stdout: None, stderr: None },
                clock: Arc::clone(&clock),
                deadline: clock.now().saturating_add_millis(timeout.as_millis()),
                timeout,
                post_exit_grace_ms: POST_EXIT_STREAM_DRAIN_GRACE_MS,
                leader_probe_interval_ms: 0,
                last_leader_probe: None,
            };

            // Advance past runner deadline: poll_stop_status MUST NOT issue kill().
            assert_eq!(clock.advance_millis(5_000), MonotonicInstant::from_millis(5_000));
            assert_eq!(managed.poll_stop_status(), ProcessStopStatus::StillRunning);
            assert_eq!(managed.poll_stop_status(), ProcessStopStatus::Inconclusive);
            assert_eq!(managed.poll_stop_status(), ProcessStopStatus::StillRunning);
            assert!(managed.poll_stop_status().is_confirmed());
            assert!(!managed.is_active());
            assert_eq!(kill_calls.load(Ordering::Acquire), 0);
            // Subsequent polls continue reporting ConfirmedStopped (never "already completed").
            assert!(managed.poll_stop_status().is_confirmed());
        }

        #[test]
        fn sync_drive_preserves_managed_ownership_and_escalates_cleanup_retries() {
            use std::io;
            use std::sync::atomic::{AtomicUsize, Ordering};

            use super::super::super::{
                ActiveChild, LeaderPollStatus, MAX_SYNC_CLEANUP_RETRIES, ManagedProcess,
                POST_EXIT_STREAM_DRAIN_GRACE_MS, StreamSlots, drive_managed_to_completion,
            };

            // Case 1: Two consecutive EPERM kills on timeout followed by success ->
            // retains ownership across the error boundary, retries cleanup, reaps child,
            // and returns TimedOut (never dropping unconfirmed handle).
            let timeout = CliTimeoutSecs::const_new::<2>();
            let clock1 = Arc::new(ManualClock::new());
            let reaps1 = Arc::new(AtomicUsize::new(0));
            let child1 = FakeManagedChild::new(
                vec![Ok(LeaderPollStatus::Running)],
                vec![Ok(Some(ProcessExit::Signaled))],
                vec![
                    Err(io::Error::new(io::ErrorKind::PermissionDenied, "EPERM-1")),
                    Err(io::Error::new(io::ErrorKind::PermissionDenied, "EPERM-2")),
                    Ok(()),
                ],
                Arc::clone(&reaps1),
            );
            let mut managed1 = ManagedProcess {
                lifecycle: super::super::super::ManagedLifecycle::Active(ActiveChild::running(
                    child1,
                )),
                streams: StreamSlots { stdin: None, stdout: None, stderr: None },
                clock: Arc::clone(&clock1),
                deadline: clock1.now().saturating_add_millis(timeout.as_millis()),
                timeout,
                post_exit_grace_ms: POST_EXIT_STREAM_DRAIN_GRACE_MS,
                leader_probe_interval_ms: 0,
                last_leader_probe: None,
            };
            assert_eq!(clock1.advance_millis(2_000), MonotonicInstant::from_millis(2_000));
            assert_eq!(
                drive_managed_to_completion(&mut managed1, None),
                Err(ProcessError::TimedOut { timeout })
            );
            assert!(!managed1.is_active());
            assert_eq!(reaps1.load(Ordering::Acquire), 1);

            // Case 2: Persistent EPERM across all cleanup retries -> reports explicit
            // unconfirmed termination while keeping lifecycle active.
            let clock2 = Arc::new(ManualClock::new());
            let reaps2 = Arc::new(AtomicUsize::new(0));
            let child2 = FakeManagedChild::new(
                (0..MAX_SYNC_CLEANUP_RETRIES + 4).map(|_| Ok(LeaderPollStatus::Running)).collect(),
                vec![],
                (0..=MAX_SYNC_CLEANUP_RETRIES + 2)
                    .map(|_| Err(io::Error::new(io::ErrorKind::PermissionDenied, "EPERM")))
                    .collect(),
                Arc::clone(&reaps2),
            );
            let mut managed2 = ManagedProcess {
                lifecycle: ManagedLifecycle::Active(ActiveChild::running(child2)),
                streams: StreamSlots { stdin: None, stdout: None, stderr: None },
                clock: Arc::clone(&clock2),
                deadline: clock2.now().saturating_add_millis(timeout.as_millis()),
                timeout,
                post_exit_grace_ms: POST_EXIT_STREAM_DRAIN_GRACE_MS,
                leader_probe_interval_ms: 0,
                last_leader_probe: None,
            };
            assert_eq!(clock2.advance_millis(2_000), MonotonicInstant::from_millis(2_000));
            assert!(matches!(
                drive_managed_to_completion(&mut managed2, None),
                Err(ProcessError::UnconfirmedTermination(ref detail))
                    if detail.contains("cleanup retries exhausted")
            ));
            assert!(managed2.is_active());
            assert_eq!(reaps2.load(Ordering::Acquire), 0);
        }

        #[test]
        fn sync_drive_cancel_and_stream_init_cleanup_escalate_retries_without_swallowing() {
            use std::io;
            use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

            use super::super::super::{
                ActiveChild, LeaderPollStatus, MAX_SYNC_CLEANUP_RETRIES, ManagedProcess,
                POST_EXIT_STREAM_DRAIN_GRACE_MS, StreamSlots, cleanup_managed_on_init_error,
                drive_managed_to_completion,
            };

            let timeout = CliTimeoutSecs::const_new::<2>();
            // Case 1: Cancellation path with transient EPERM retries until confirmed stopped.
            let clock3 = Arc::new(ManualClock::new());
            let reaps3 = Arc::new(AtomicUsize::new(0));
            let child3 = FakeManagedChild::new(
                vec![Ok(LeaderPollStatus::Running)],
                vec![Ok(Some(ProcessExit::Signaled))],
                vec![Err(io::Error::new(io::ErrorKind::PermissionDenied, "EPERM-cancel")), Ok(())],
                Arc::clone(&reaps3),
            );
            let mut managed3 = ManagedProcess {
                lifecycle: ManagedLifecycle::Active(ActiveChild::running(child3)),
                streams: StreamSlots { stdin: None, stdout: None, stderr: None },
                clock: Arc::clone(&clock3),
                deadline: clock3.now().saturating_add_millis(timeout.as_millis()),
                timeout,
                post_exit_grace_ms: POST_EXIT_STREAM_DRAIN_GRACE_MS,
                leader_probe_interval_ms: 0,
                last_leader_probe: None,
            };
            let cancelled = AtomicBool::new(true);
            assert_eq!(drive_managed_to_completion(&mut managed3, Some(&cancelled)), Ok(None));
            assert!(!managed3.is_active());
            assert_eq!(reaps3.load(Ordering::Acquire), 1);

            // Case 4: Stream init cleanup retries and retains active managed ownership on failure.
            let init_err = io::Error::other("pipe thread spawn failed");
            let reaps4 = Arc::new(AtomicUsize::new(0));
            let init_child = FakeManagedChild::new(
                vec![],
                vec![Ok(Some(ProcessExit::Signaled))],
                vec![Err(io::Error::new(io::ErrorKind::PermissionDenied, "EPERM")), Ok(())],
                Arc::clone(&reaps4),
            );
            let mut managed4 = ManagedProcess {
                lifecycle: super::super::super::ManagedLifecycle::Active(ActiveChild::running(
                    init_child,
                )),
                streams: StreamSlots { stdin: None, stdout: None, stderr: None },
                clock: ManualClock::new(),
                deadline: MonotonicInstant::from_millis(2_000),
                timeout,
                post_exit_grace_ms: POST_EXIT_STREAM_DRAIN_GRACE_MS,
                leader_probe_interval_ms: 0,
                last_leader_probe: None,
            };
            assert_eq!(
                cleanup_managed_on_init_error(&mut managed4, &init_err),
                ProcessError::IoFailed("pipe thread spawn failed".to_owned())
            );
            assert!(!managed4.is_active());
            assert_eq!(reaps4.load(Ordering::Acquire), 1);

            let reaps5 = Arc::new(AtomicUsize::new(0));
            let stuck_init_child = FakeManagedChild::new(
                (0..MAX_SYNC_CLEANUP_RETRIES + 4).map(|_| Ok(LeaderPollStatus::Running)).collect(),
                vec![],
                (0..=MAX_SYNC_CLEANUP_RETRIES + 1)
                    .map(|_| Err(io::Error::new(io::ErrorKind::PermissionDenied, "EPERM")))
                    .collect(),
                Arc::clone(&reaps5),
            );
            let mut managed5 = ManagedProcess {
                lifecycle: super::super::super::ManagedLifecycle::Active(ActiveChild::running(
                    stuck_init_child,
                )),
                streams: StreamSlots { stdin: None, stdout: None, stderr: None },
                clock: ManualClock::new(),
                deadline: MonotonicInstant::from_millis(2_000),
                timeout,
                post_exit_grace_ms: POST_EXIT_STREAM_DRAIN_GRACE_MS,
                leader_probe_interval_ms: 0,
                last_leader_probe: None,
            };
            assert!(matches!(
                cleanup_managed_on_init_error(&mut managed5, &init_err),
                ProcessError::UnconfirmedTermination(ref detail)
                    if detail.contains("pipe thread spawn failed")
            ));
            assert!(managed5.is_active());
            assert_eq!(reaps5.load(Ordering::Acquire), 0);
        }

        #[test]
        fn run_cancellable_with_timeout_preserves_custom_run_cancellable_override() {
            use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

            #[derive(Clone, Default)]
            struct CustomCancellableRunner {
                run_calls: Arc<AtomicUsize>,
                cancellable_calls: Arc<AtomicUsize>,
            }

            impl ProcessRunner for CustomCancellableRunner {
                fn run(&mut self, _: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
                    let _ = self.run_calls.fetch_add(1, Ordering::AcqRel);
                    Ok(ProcessOutput::new(ProcessExit::SUCCESS, "ran".to_owned(), String::new()))
                }

                fn run_cancellable(
                    &mut self,
                    _: &CommandSpec,
                    cancelled: &AtomicBool,
                ) -> Result<Option<ProcessOutput>, ProcessError> {
                    let _ = self.cancellable_calls.fetch_add(1, Ordering::AcqRel);
                    // Simulate cancellation discovered after waiting for an internal resource.
                    cancelled.store(true, Ordering::Release);
                    if cancelled.load(Ordering::Acquire) {
                        return Ok(None);
                    }
                    Ok(None)
                }
            }

            let checked = sample_spec("/bin/sh", &["-c", "echo ok"], "").map(|spec| {
                let mut custom = CustomCancellableRunner::default();
                let flag = AtomicBool::new(false);
                assert_eq!(
                    custom.run_cancellable_with_timeout(
                        &spec,
                        CliTimeoutSecs::const_new::<5>(),
                        &flag,
                    ),
                    Ok(None)
                );
                assert_eq!(custom.cancellable_calls.load(Ordering::Acquire), 1);
                assert_eq!(custom.run_calls.load(Ordering::Acquire), 0);

                // StdProcessRunner::run_cancellable_with_timeout still enforces timeout and cancel.
                let mut std_runner = StdProcessRunner::new();
                let cancelled = AtomicBool::new(true);
                assert_eq!(
                    std_runner.run_cancellable_with_timeout(
                        &spec,
                        CliTimeoutSecs::const_new::<1>(),
                        &cancelled,
                    ),
                    Ok(None)
                );
                let live = AtomicBool::new(false);
                let out = std_runner.run_cancellable_with_timeout(
                    &spec,
                    CliTimeoutSecs::const_new::<5>(),
                    &live,
                );
                assert_eq!(
                    out,
                    Ok(Some(ProcessOutput::new(
                        ProcessExit::SUCCESS,
                        "ok\n".to_owned(),
                        String::new()
                    )))
                );
            });
            assert_eq!(checked, Some(()));
        }

        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        enum PidProbeOutcome {
            Alive,
            ConfirmedAbsent,
            Inconclusive,
        }

        fn classify_kill_zero_probe(success: bool, stderr: &str) -> PidProbeOutcome {
            if success {
                PidProbeOutcome::Alive
            } else if stderr.contains("No such process") {
                PidProbeOutcome::ConfirmedAbsent
            } else {
                PidProbeOutcome::Inconclusive
            }
        }

        fn parse_descendant_marker_pid(pid_text: &str) -> Option<u32> {
            pid_text.trim().parse::<u32>().ok().filter(|&pid| pid > 0)
        }

        fn assert_descendant_marker_dead(marker: &std::path::Path, context: &str) {
            use std::fs;
            use std::process::{Command, Stdio};

            let pid_text = fs::read_to_string(marker);
            assert!(
                pid_text.is_ok(),
                "missing descendant PID marker {} ({context}): {pid_text:?}",
                marker.display()
            );
            let parsed = pid_text.ok().and_then(|raw| parse_descendant_marker_pid(&raw));
            assert!(
                parsed.is_some(),
                "malformed descendant PID marker {} ({context})",
                marker.display()
            );
            if let Some(descendant_pid) = parsed {
                let deadline = Instant::now() + Duration::from_secs(2);
                let mut last_outcome = PidProbeOutcome::Alive;
                while Instant::now() < deadline {
                    let output = Command::new("/bin/kill")
                        .env_clear()
                        .args(["-0", &descendant_pid.to_string()])
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::piped())
                        .output();
                    last_outcome = match output {
                        Ok(out) => {
                            let stderr = String::from_utf8_lossy(&out.stderr);
                            classify_kill_zero_probe(out.status.success(), &stderr)
                        }
                        Err(_) => PidProbeOutcome::Inconclusive,
                    };
                    if last_outcome == PidProbeOutcome::ConfirmedAbsent {
                        break;
                    }
                    thread::sleep(Duration::from_millis(20));
                }
                assert_eq!(
                    last_outcome,
                    PidProbeOutcome::ConfirmedAbsent,
                    "descendant PID {descendant_pid} was not confirmed absent ({context})"
                );
            }
        }

        #[test]
        fn kills_hung_child_and_descendant_group_when_wall_clock_timeout_expires() {
            use std::fs;

            // Validate strict probe classification: EPERM and empty stderr are inconclusive,
            // never mistaken for confirmed absence.
            assert_eq!(classify_kill_zero_probe(true, ""), PidProbeOutcome::Alive);
            assert_eq!(
                classify_kill_zero_probe(false, "kill: 123: No such process\n"),
                PidProbeOutcome::ConfirmedAbsent
            );
            assert_eq!(
                classify_kill_zero_probe(false, "kill: 123: Operation not permitted\n"),
                PidProbeOutcome::Inconclusive
            );
            assert_eq!(classify_kill_zero_probe(false, ""), PidProbeOutcome::Inconclusive);
            assert_eq!(parse_descendant_marker_pid("42\n"), Some(42));
            assert_eq!(parse_descendant_marker_pid("0\n"), None);
            assert_eq!(parse_descendant_marker_pid(""), None);
            assert_eq!(parse_descendant_marker_pid("not-a-pid"), None);

            let timeout = CliTimeoutSecs::const_new::<1>();
            let mut runner = StdProcessRunner::new().with_timeout(timeout);
            let marker_file = std::env::temp_dir()
                .join(format!("symbiote-timeout-descendant-pid-{}", std::process::id()));
            drop(fs::remove_file(&marker_file));

            let script = format!("sleep 30 & echo $! > '{}'; wait", marker_file.display());
            let checked = sample_spec("/bin/sh", &["-c", &script], "").map(|spec| {
                let started = Instant::now();
                let run_out = runner.run(&spec);
                assert!(
                    started.elapsed() < Duration::from_secs(6),
                    "StdProcessRunner::run hung past wall-clock timeout"
                );
                assert_eq!(run_out, Err(ProcessError::TimedOut { timeout }));
                assert_descendant_marker_dead(&marker_file, "wall-clock timeout run");

                // Also verify spawn_with_timeout enforces the tighter per-call timeout.
                drop(fs::remove_file(&marker_file));
                let mut long_runner = StdProcessRunner::new();
                let spawned = long_runner.spawn_with_timeout(&spec, timeout);
                assert!(spawned.is_ok());
                if let Ok(mut handle) = spawned {
                    let poll_started = Instant::now();
                    let wait_out = poll_until_done(&mut handle, Duration::from_secs(6));
                    assert!(poll_started.elapsed() < Duration::from_secs(6));
                    assert_eq!(wait_out, Err(ProcessError::TimedOut { timeout }));
                    assert_descendant_marker_dead(
                        &marker_file,
                        "wall-clock timeout spawn_with_timeout",
                    );
                }
            });
            drop(fs::remove_file(&marker_file));
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn does_not_hang_when_background_descendant_holds_stdout_and_stderr_open() {
            use std::fs;

            let mut runner = StdProcessRunner::new();
            let marker_file = std::env::temp_dir()
                .join(format!("symbiote-drain-descendant-pid-{}", std::process::id()));
            drop(fs::remove_file(&marker_file));
            let script = format!("echo ok; sleep 30 & echo $! > '{}'", marker_file.display());
            let checked = sample_spec("/bin/sh", &["-c", &script], "").map(|spec| {
                let run_started = Instant::now();
                let run_out = runner.run(&spec);
                assert!(
                    run_started.elapsed() < Duration::from_secs(5),
                    "StdProcessRunner::run hung waiting for background pipe holder"
                );
                assert_eq!(
                    run_out,
                    Ok(ProcessOutput::new(ProcessExit::SUCCESS, "ok\n".to_owned(), String::new()))
                );
                assert_descendant_marker_dead(&marker_file, "completion drain run");

                drop(fs::remove_file(&marker_file));
                let spawn_started = Instant::now();
                let spawned = runner.spawn(&spec);
                assert!(spawned.is_ok());
                if let Ok(mut handle) = spawned {
                    let wait_out = poll_until_done(&mut handle, Duration::from_secs(5));
                    assert!(
                        spawn_started.elapsed() < Duration::from_secs(5),
                        "StdSpawnedProcess::try_wait hung waiting for background pipe holder"
                    );
                    assert_eq!(
                        wait_out,
                        Ok(ProcessOutput::new(
                            ProcessExit::SUCCESS,
                            "ok\n".to_owned(),
                            String::new()
                        ))
                    );
                    assert_descendant_marker_dead(&marker_file, "completion drain spawn");
                }
            });
            drop(fs::remove_file(&marker_file));
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn stream_reader_handles_interrupts_errors_disconnects_and_dropped_receiver() {
            use std::io;
            use std::sync::mpsc;

            use super::super::super::{OutputStreamSlot, StreamChunk, read_bounded_stream_chunks};

            struct ScriptedReader {
                steps: std::collections::VecDeque<io::Result<Vec<u8>>>,
            }
            impl io::Read for ScriptedReader {
                fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                    match self.steps.pop_front() {
                        Some(Ok(bytes)) => {
                            let n = bytes.len().min(buf.len());
                            buf[..n].copy_from_slice(&bytes[..n]);
                            Ok(n)
                        }
                        Some(Err(err)) => Err(err),
                        None => Ok(0),
                    }
                }
            }

            // Interrupted read retries and captures subsequent bytes until EOF.
            let (tx, rx) = mpsc::channel::<StreamChunk>();
            let reader = ScriptedReader {
                steps: std::collections::VecDeque::from([
                    Err(io::Error::new(io::ErrorKind::Interrupted, "EINTR")),
                    Ok(b"hi".to_vec()),
                ]),
            };
            read_bounded_stream_chunks(reader, 16, &tx);
            let mut slot = OutputStreamSlot::pending(rx);
            assert_eq!(slot.poll("stdout"), Ok(true));
            assert_eq!(slot.into_bytes(), b"hi");

            // Non-interrupted I/O error surfaces through OutputStreamSlot::poll.
            let (tx_err, rx_err) = mpsc::channel::<StreamChunk>();
            let err_reader = ScriptedReader {
                steps: std::collections::VecDeque::from([Err(io::Error::other("read boom"))]),
            };
            read_bounded_stream_chunks(err_reader, 16, &tx_err);
            let mut err_slot = OutputStreamSlot::pending(rx_err);
            assert!(matches!(
                err_slot.poll("stderr"),
                Err(ProcessError::IoFailed(ref detail)) if detail.contains("read boom")
            ));

            // An error of the question whether there is more names the stream, and it stays.
            let (tx_unknown, rx_unknown) = mpsc::channel::<StreamChunk>();
            assert!(
                tx_unknown.send(StreamChunk::CannotTell(io::Error::other("poll boom"))).is_ok()
            );
            let mut unknown_slot = OutputStreamSlot::pending(rx_unknown);
            for _ in 0..2 {
                let incomplete = ProcessError::IncompleteOutput("stdout: poll boom".to_owned());
                assert_eq!(unknown_slot.poll("stdout"), Err(incomplete));
            }

            // Dropping receiver causes reader to exit cleanly without panicking.
            let (tx_drop, rx_drop) = mpsc::channel::<StreamChunk>();
            drop(rx_drop);
            let drop_reader = ScriptedReader {
                steps: std::collections::VecDeque::from([Ok(b"ignored".to_vec())]),
            };
            read_bounded_stream_chunks(drop_reader, 16, &tx_drop);

            // Disconnected sender without Eof reports stream thread disconnected.
            let (tx_disc, rx_disc) = mpsc::channel::<StreamChunk>();
            drop(tx_disc);
            let mut disc_slot = OutputStreamSlot::pending(rx_disc);
            assert!(matches!(
                disc_slot.poll("stdout"),
                Err(ProcessError::IoFailed(ref detail)) if detail.contains("disconnected")
            ));
        }

        #[test]
        fn execute_group_kill_handles_esrch_and_permission_denied_branches() {
            use std::io;

            use super::super::super::{GroupKillOutcome, execute_group_kill};

            struct ScriptedKillChild {
                group_outcome: io::Result<GroupKillOutcome>,
                direct_outcome: io::Result<()>,
                zombie_probe: io::Result<bool>,
                direct_kills: usize,
                zombie_probes: usize,
            }

            impl ManagedChildPort for ScriptedKillChild {
                fn poll_leader_state(&mut self) -> io::Result<LeaderPollStatus> {
                    Ok(LeaderPollStatus::Running)
                }
                fn try_wait_exit(&mut self) -> io::Result<Option<ProcessExit>> {
                    Ok(Some(ProcessExit::Signaled))
                }
                fn kill_process_group(&mut self) -> io::Result<GroupKillOutcome> {
                    match &self.group_outcome {
                        Ok(outcome) => Ok(*outcome),
                        Err(err) => Err(io::Error::new(err.kind(), err.to_string())),
                    }
                }
                fn kill_direct_child(&mut self) -> io::Result<()> {
                    self.direct_kills += 1;
                    match &self.direct_outcome {
                        Ok(()) => Ok(()),
                        Err(err) => Err(io::Error::new(err.kind(), err.to_string())),
                    }
                }
                fn probe_group_has_only_zombies(&mut self) -> io::Result<bool> {
                    self.zombie_probes += 1;
                    match &self.zombie_probe {
                        Ok(val) => Ok(*val),
                        Err(err) => Err(io::Error::new(err.kind(), err.to_string())),
                    }
                }
                fn adopt_orphan_on_drop(&self) -> bool {
                    false
                }
            }

            // ESRCH must still invoke direct child kill.
            let mut esrch_child = ScriptedKillChild {
                group_outcome: Ok(GroupKillOutcome::NoSuchProcessGroup),
                direct_outcome: Ok(()),
                zombie_probe: Ok(false),
                direct_kills: 0,
                zombie_probes: 0,
            };
            assert!(execute_group_kill(&mut esrch_child).is_ok());
            assert_eq!(esrch_child.direct_kills, 1);
            assert_eq!(esrch_child.zombie_probes, 0);

            // EPERM with zombie-only probe returning Ok(true) succeeds without direct kill.
            let mut zombie_eperm = ScriptedKillChild {
                group_outcome: Ok(GroupKillOutcome::PermissionDenied),
                direct_outcome: Ok(()),
                zombie_probe: Ok(true),
                direct_kills: 0,
                zombie_probes: 0,
            };
            assert!(execute_group_kill(&mut zombie_eperm).is_ok());
            assert_eq!(zombie_eperm.direct_kills, 0);
            assert_eq!(zombie_eperm.zombie_probes, 1);

            // EPERM with live members (Ok(false)) or probe error fails closed.
            let mut live_eperm = ScriptedKillChild {
                group_outcome: Ok(GroupKillOutcome::PermissionDenied),
                direct_outcome: Ok(()),
                zombie_probe: Ok(false),
                direct_kills: 0,
                zombie_probes: 0,
            };
            assert_eq!(
                execute_group_kill(&mut live_eperm).err().map(|err| err.kind()),
                Some(io::ErrorKind::PermissionDenied)
            );

            let mut err_eperm = ScriptedKillChild {
                group_outcome: Ok(GroupKillOutcome::PermissionDenied),
                direct_outcome: Ok(()),
                zombie_probe: Err(io::Error::other("ps unavailable")),
                direct_kills: 0,
                zombie_probes: 0,
            };
            assert_eq!(
                execute_group_kill(&mut err_eperm).err().map(|err| err.kind()),
                Some(io::ErrorKind::PermissionDenied)
            );
        }

        /// Without that, a group that can't be seen would not count as stopped when it is gone.
        #[test]
        fn leader_reaped_by_a_poll_after_our_kill_keeps_that_the_kill_was_sent() {
            use super::super::super::{GroupProbeStatus, ManagedLifecycle, StreamSlots};

            let (_tx, stdout) = ChildOutputStream::paired();
            let child = FakeManagedChild::new(vec![], vec![], vec![], Arc::default())
                .with_group_checks(vec![
                    Err(std::io::Error::other("no answer")),
                    Ok(GroupProbeStatus::RestrictedVisibility),
                ]);
            let mut managed = managed_for_test(child);
            managed.streams =
                StreamSlots { stdin: None, stdout: Some(stdout.into_slot()), stderr: None };
            assert!(managed.kill().is_err());
            if let ManagedLifecycle::Active(active) = &mut managed.lifecycle {
                active.child.leader_polls =
                    [Ok(LeaderPollStatus::Reaped(ProcessExit::Signaled))].into();
            }
            assert_eq!(managed.try_wait(), Ok(None));
            assert!(managed.poll_stop_status().is_confirmed());
        }

        #[test]
        fn time_for_the_output_counts_from_the_first_sight_of_the_exit() {
            use super::super::super::{
                GroupProbeStatus, POST_EXIT_STREAM_DRAIN_GRACE_MS, StreamSlots,
            };

            for in_between in ["nothing", "a failed kill", "a stop probe"] {
                let (tx, stdout) = ChildOutputStream::paired();
                assert!(tx.leader_output_was_read());
                let refused = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
                let child = FakeManagedChild::new(
                    vec![Ok(LeaderPollStatus::Reaped(ProcessExit::SUCCESS))],
                    vec![],
                    if in_between == "a failed kill" { vec![Err(refused)] } else { vec![] },
                    Arc::default(),
                )
                .with_group_checks(if in_between == "a stop probe" {
                    vec![Ok(GroupProbeStatus::LiveMembersRemain)]
                } else {
                    vec![]
                });
                let mut managed = managed_for_test(child);
                managed.streams =
                    StreamSlots { stdin: None, stdout: Some(stdout.into_slot()), stderr: None };
                assert_eq!(managed.try_wait(), Ok(None));
                let _ = managed.clock.advance_millis(400);
                match in_between {
                    "a failed kill" => assert!(managed.kill().is_err()),
                    "a stop probe" => assert!(!managed.poll_stop_status().is_confirmed()),
                    _ => {}
                }
                let _ = managed.clock.advance_millis(POST_EXIT_STREAM_DRAIN_GRACE_MS - 401);
                assert_eq!(managed.try_wait(), Ok(None), "{in_between}");
                let _ = managed.clock.advance_millis(1);
                assert!(matches!(managed.try_wait(), Ok(Some(_))), "{in_between}");
            }
        }

        #[test]
        fn reaped_leader_state_completes_and_confirms_without_extra_reap() {
            use std::sync::atomic::AtomicUsize;

            use super::super::super::{
                ActiveChild, ChildReapState, ManagedLifecycle, ManagedProcess, OutputStreamSlot,
                POST_EXIT_STREAM_DRAIN_GRACE_MS, StreamSlots,
            };

            // 1. LeaderPollStatus::Reaped completes via try_wait with no extra reap call.
            let reap_calls = Arc::new(AtomicUsize::new(0));
            let child = FakeManagedChild::new(
                vec![Ok(LeaderPollStatus::Reaped(ProcessExit::SUCCESS))],
                vec![],
                vec![],
                Arc::clone(&reap_calls),
            );
            let mut managed = ManagedProcess {
                lifecycle: ManagedLifecycle::Active(ActiveChild::running(child)),
                streams: StreamSlots {
                    stdin: None,
                    stdout: Some(OutputStreamSlot::ready_ok(b"reaped-ok".to_vec())),
                    stderr: Some(OutputStreamSlot::ready_ok(Vec::new())),
                },
                clock: ManualClock::new(),
                deadline: MonotonicInstant::from_millis(60_000),
                timeout: CliTimeoutSecs::DEFAULT,
                post_exit_grace_ms: POST_EXIT_STREAM_DRAIN_GRACE_MS,
                leader_probe_interval_ms: 0,
                last_leader_probe: None,
            };
            assert_eq!(
                managed.try_wait(),
                Ok(Some(ProcessOutput::new(
                    ProcessExit::SUCCESS,
                    "reaped-ok".to_owned(),
                    String::new()
                )))
            );
            assert_eq!(reap_calls.load(std::sync::atomic::Ordering::Acquire), 0);

            // 2. poll_stop_status recognizes LeaderPollStatus::Reaped immediately.
            let child_poll = FakeManagedChild::new(
                vec![Ok(LeaderPollStatus::Reaped(ProcessExit::Signaled))],
                vec![],
                vec![],
                Arc::clone(&reap_calls),
            );
            let mut managed_poll = ManagedProcess {
                lifecycle: ManagedLifecycle::Active(ActiveChild::running(child_poll)),
                streams: StreamSlots::empty(),
                clock: ManualClock::new(),
                deadline: MonotonicInstant::from_millis(60_000),
                timeout: CliTimeoutSecs::DEFAULT,
                post_exit_grace_ms: POST_EXIT_STREAM_DRAIN_GRACE_MS,
                leader_probe_interval_ms: 0,
                last_leader_probe: None,
            };
            assert!(managed_poll.poll_stop_status().is_confirmed());

            // 3. FullyReaped draining state confirms on both kill() and poll_stop_status().
            let child_fully =
                FakeManagedChild::new(vec![], vec![], vec![], Arc::clone(&reap_calls));
            let mut managed_fully_kill = ManagedProcess {
                lifecycle: ManagedLifecycle::Active(ActiveChild {
                    child: child_fully,
                    exited_at: Some(MonotonicInstant::ZERO),
                    reap_state: ChildReapState::FullyReaped(ProcessExit::SUCCESS),
                    leader_end: crate::runner::lifecycle::LeaderEnd::Unknown,
                    kill_refused: false,
                }),
                streams: StreamSlots::empty(),
                clock: ManualClock::new(),
                deadline: MonotonicInstant::from_millis(60_000),
                timeout: CliTimeoutSecs::DEFAULT,
                post_exit_grace_ms: POST_EXIT_STREAM_DRAIN_GRACE_MS,
                leader_probe_interval_ms: 0,
                last_leader_probe: None,
            };
            assert_eq!(managed_fully_kill.kill(), Ok(()));

            let child_fully_poll =
                FakeManagedChild::new(vec![], vec![], vec![], Arc::clone(&reap_calls));
            let mut managed_fully_poll = ManagedProcess {
                lifecycle: ManagedLifecycle::Active(ActiveChild {
                    child: child_fully_poll,
                    exited_at: Some(MonotonicInstant::ZERO),
                    reap_state: ChildReapState::FullyReaped(ProcessExit::SUCCESS),
                    leader_end: crate::runner::lifecycle::LeaderEnd::Unknown,
                    kill_refused: false,
                }),
                streams: StreamSlots::empty(),
                clock: ManualClock::new(),
                deadline: MonotonicInstant::from_millis(60_000),
                timeout: CliTimeoutSecs::DEFAULT,
                post_exit_grace_ms: POST_EXIT_STREAM_DRAIN_GRACE_MS,
                leader_probe_interval_ms: 0,
                last_leader_probe: None,
            };
            assert!(managed_fully_poll.poll_stop_status().is_confirmed());
        }

        struct GroupCheckedReapedChild {
            polls: std::collections::VecDeque<std::io::Result<LeaderPollStatus>>,
            probes: std::collections::VecDeque<std::io::Result<GroupProbeStatus>>,
            absent: std::collections::VecDeque<std::io::Result<bool>>,
            group_kills: Arc<std::sync::atomic::AtomicUsize>,
        }

        impl ManagedChildPort for GroupCheckedReapedChild {
            fn poll_leader_state(&mut self) -> std::io::Result<LeaderPollStatus> {
                self.polls.pop_front().unwrap_or(Ok(LeaderPollStatus::Running))
            }
            fn try_wait_exit(&mut self) -> std::io::Result<Option<ProcessExit>> {
                Err(std::io::Error::other("leader was already reaped"))
            }
            fn kill_process_group(&mut self) -> std::io::Result<GroupKillOutcome> {
                let _ = self.group_kills.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                Ok(GroupKillOutcome::Signaled)
            }
            fn kill_direct_child(&mut self) -> std::io::Result<()> {
                Ok(())
            }
            fn probe_group_stopped(&mut self) -> std::io::Result<GroupProbeStatus> {
                self.probes.pop_front().unwrap_or(Ok(GroupProbeStatus::LiveMembersRemain))
            }
            fn probe_reaped_group_absent(&mut self) -> std::io::Result<bool> {
                self.absent.pop_front().unwrap_or(Ok(false))
            }
            fn adopt_orphan_on_drop(&self) -> bool {
                false
            }
        }

        const fn after_group_kill(
            child: GroupCheckedReapedChild,
        ) -> super::super::super::ActiveChild<GroupCheckedReapedChild> {
            super::super::super::ActiveChild {
                child,
                reap_state: super::super::super::ChildReapState::GroupKillSentUnreaped,
                leader_end: crate::runner::lifecycle::LeaderEnd::Unknown,
                exited_at: None,
                kill_refused: false,
            }
        }

        fn make_reaped_managed(
            active: super::super::super::ActiveChild<GroupCheckedReapedChild>,
            streams: super::super::super::StreamSlots,
        ) -> super::super::super::ManagedProcess<GroupCheckedReapedChild, ManualClock> {
            super::super::super::ManagedProcess {
                lifecycle: super::super::super::ManagedLifecycle::Active(active),
                streams,
                clock: ManualClock::new(),
                deadline: MonotonicInstant::from_millis(60_000),
                timeout: CliTimeoutSecs::DEFAULT,
                post_exit_grace_ms: super::super::super::POST_EXIT_STREAM_DRAIN_GRACE_MS,
                leader_probe_interval_ms: 0,
                last_leader_probe: None,
            }
        }

        #[test]
        fn leader_poll_reaped_requires_explicit_group_termination_confirmation() {
            use std::collections::VecDeque;
            use std::io;
            use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

            use super::super::super::{ActiveChild, ChildReapState, OutputStreamSlot, StreamSlots};

            // 1. poll_stop_status must NOT confirm LeaderPollStatus::Reaped while live members remain,
            //    or under RestrictedVisibility without prior group kill, or on probe error.
            let kills_1 = Arc::new(AtomicUsize::new(0));
            let mut managed_1 = make_reaped_managed(
                ActiveChild::running(GroupCheckedReapedChild {
                    polls: VecDeque::from([Ok(LeaderPollStatus::Reaped(ProcessExit::SUCCESS))]),
                    probes: VecDeque::from([
                        Ok(GroupProbeStatus::LiveMembersRemain),
                        Ok(GroupProbeStatus::RestrictedVisibility),
                        Err(io::Error::other("probe glitch")),
                        Ok(GroupProbeStatus::NoLiveMembers),
                    ]),
                    absent: VecDeque::new(),
                    group_kills: Arc::clone(&kills_1),
                }),
                StreamSlots::empty(),
            );
            assert_eq!(managed_1.poll_stop_status(), ProcessStopStatus::StillRunning);
            assert_eq!(managed_1.poll_stop_status(), ProcessStopStatus::Inconclusive);
            assert_eq!(managed_1.poll_stop_status(), ProcessStopStatus::Inconclusive);
            let confirmed_1 = managed_1.poll_stop_status();
            assert_eq!(
                confirmed_1.termination().map(ConfirmedTermination::basis),
                Some(TerminationProofBasis::LeaderAndGroupReaped)
            );
            assert_eq!(kills_1.load(AtomicOrdering::Acquire), 0);

            // 2. GroupKillSentUnreaped + LeaderPollStatus::Reaped honors RestrictedVisibility -> probe_reaped_group_absent.
            let kills_2 = Arc::new(AtomicUsize::new(0));
            let mut managed_2 = make_reaped_managed(
                after_group_kill(GroupCheckedReapedChild {
                    polls: VecDeque::from([Ok(LeaderPollStatus::Reaped(ProcessExit::Signaled))]),
                    probes: VecDeque::from([
                        Ok(GroupProbeStatus::LiveMembersRemain),
                        Ok(GroupProbeStatus::RestrictedVisibility),
                    ]),
                    absent: VecDeque::from([
                        Ok(false),
                        Err(io::Error::other("absent glitch")),
                        Ok(true),
                    ]),
                    group_kills: Arc::clone(&kills_2),
                }),
                StreamSlots::empty(),
            );
            assert_eq!(managed_2.poll_stop_status(), ProcessStopStatus::StillRunning);
            assert_eq!(managed_2.poll_stop_status(), ProcessStopStatus::StillRunning);
            assert_eq!(managed_2.poll_stop_status(), ProcessStopStatus::Inconclusive);
            let confirmed_2 = managed_2.poll_stop_status();
            assert_eq!(
                confirmed_2.termination().map(ConfirmedTermination::basis),
                Some(TerminationProofBasis::LeaderReapedGroupAbsent)
            );

            // 3. try_wait on LeaderPollStatus::Reaped sends group kill and refuses completion while members remain.
            let kills_3 = Arc::new(AtomicUsize::new(0));
            let mut managed_3 = make_reaped_managed(
                ActiveChild::running(GroupCheckedReapedChild {
                    polls: VecDeque::from([Ok(LeaderPollStatus::Reaped(ProcessExit::SUCCESS))]),
                    probes: VecDeque::from([
                        Ok(GroupProbeStatus::LiveMembersRemain),
                        Ok(GroupProbeStatus::RestrictedVisibility),
                    ]),
                    absent: VecDeque::from([Ok(false), Ok(true)]),
                    group_kills: Arc::clone(&kills_3),
                }),
                StreamSlots {
                    stdin: None,
                    stdout: Some(OutputStreamSlot::ready_ok(b"done".to_vec())),
                    stderr: Some(OutputStreamSlot::ready_ok(Vec::new())),
                },
            );
            assert_eq!(
                managed_3.try_wait(),
                Ok(Some(ProcessOutput::new(ProcessExit::SUCCESS, "done", "")))
            );
            assert_eq!(kills_3.load(AtomicOrdering::Acquire), 1);

            // 4. Live members across entire reap window fail try_wait instead of claiming confirmed.
            let kills_4 = Arc::new(AtomicUsize::new(0));
            let mut managed_4 = make_reaped_managed(
                after_group_kill(GroupCheckedReapedChild {
                    polls: VecDeque::from([Ok(LeaderPollStatus::Reaped(ProcessExit::SUCCESS))]),
                    probes: VecDeque::new(),
                    absent: VecDeque::new(),
                    group_kills: Arc::clone(&kills_4),
                }),
                StreamSlots {
                    stdin: None,
                    stdout: Some(OutputStreamSlot::ready_ok(Vec::new())),
                    stderr: Some(OutputStreamSlot::ready_ok(Vec::new())),
                },
            );
            assert!(matches!(managed_4.try_wait(), Err(ProcessError::IoFailed(_))));
            assert_eq!(kills_4.load(AtomicOrdering::Acquire), 1);
            assert!(matches!(
                managed_4.lifecycle,
                ManagedLifecycle::Active(ActiveChild {
                    reap_state: ChildReapState::LeaderReapedAfterGroupKill(ProcessExit::SUCCESS),
                    ..
                })
            ));
        }

        #[test]
        fn non_adopting_child_drop_transitions_to_orphan_adopted_without_spawning_thread() {
            use std::io;

            use super::super::super::{
                ActiveChild, ManagedLifecycle, ManagedProcess, POST_EXIT_STREAM_DRAIN_GRACE_MS,
                StreamSlots,
            };

            struct NonAdoptingUnkillableChild;

            impl ManagedChildPort for NonAdoptingUnkillableChild {
                fn poll_leader_state(&mut self) -> io::Result<LeaderPollStatus> {
                    Ok(LeaderPollStatus::Running)
                }
                fn try_wait_exit(&mut self) -> io::Result<Option<ProcessExit>> {
                    Ok(None)
                }
                fn kill_process_group(&mut self) -> io::Result<GroupKillOutcome> {
                    Err(io::Error::other("simulated permanent kill failure"))
                }
                fn kill_direct_child(&mut self) -> io::Result<()> {
                    Err(io::Error::other("simulated permanent kill failure"))
                }
                fn adopt_orphan_on_drop(&self) -> bool {
                    false
                }
            }

            let mut managed_drop = ManagedProcess {
                lifecycle: ManagedLifecycle::Active(ActiveChild::running(
                    NonAdoptingUnkillableChild,
                )),
                streams: StreamSlots::empty(),
                clock: ManualClock::new(),
                deadline: MonotonicInstant::from_millis(60_000),
                timeout: CliTimeoutSecs::DEFAULT,
                post_exit_grace_ms: POST_EXIT_STREAM_DRAIN_GRACE_MS,
                leader_probe_interval_ms: 0,
                last_leader_probe: None,
            };
            managed_drop.abort_or_adopt_on_drop();
            assert!(!managed_drop.is_active());
            assert_eq!(managed_drop.poll_stop_status(), ProcessStopStatus::Inconclusive);
        }

        struct MatrixChildState {
            clock: std::sync::Arc<symbiote_runtime::ManualClock>,
            leader_polls: std::collections::VecDeque<(
                u64,
                std::io::Result<super::super::super::LeaderPollStatus>,
            )>,
            on_leader_poll: std::collections::VecDeque<Option<Box<dyn FnOnce() + Send>>>,
            wait_exits: std::collections::VecDeque<(u64, std::io::Result<Option<ProcessExit>>)>,
            group_kills: std::collections::VecDeque<std::io::Result<GroupKillOutcome>>,
            direct_kills: std::collections::VecDeque<std::io::Result<()>>,
            group_probes: std::collections::VecDeque<std::io::Result<GroupProbeStatus>>,
            absent_probes: std::collections::VecDeque<std::io::Result<bool>>,
            finalize_results: std::collections::VecDeque<std::io::Result<()>>,
            adopt_on_drop: bool,
        }

        impl MatrixChildState {
            fn new(clock: std::sync::Arc<symbiote_runtime::ManualClock>) -> Self {
                Self {
                    clock,
                    leader_polls: std::collections::VecDeque::new(),
                    on_leader_poll: std::collections::VecDeque::new(),
                    wait_exits: std::collections::VecDeque::new(),
                    group_kills: std::collections::VecDeque::new(),
                    direct_kills: std::collections::VecDeque::new(),
                    group_probes: std::collections::VecDeque::new(),
                    absent_probes: std::collections::VecDeque::new(),
                    finalize_results: std::collections::VecDeque::new(),
                    adopt_on_drop: false,
                }
            }
        }

        struct MatrixManagedChild(std::sync::Arc<std::sync::Mutex<MatrixChildState>>);

        impl ManagedChildPort for MatrixManagedChild {
            fn poll_leader_state(
                &mut self,
            ) -> std::io::Result<super::super::super::LeaderPollStatus> {
                let (hook, step) = self.0.lock().map_or((None, None), |mut s| {
                    let hook = s.on_leader_poll.pop_front().flatten();
                    let next = s.leader_polls.pop_front().map(|(adv, res)| {
                        if adv > 0 {
                            let _ = s.clock.advance_millis(adv);
                        }
                        res
                    });
                    (hook, next)
                });
                if let Some(run_hook) = hook {
                    run_hook();
                }
                step.unwrap_or(Ok(super::super::super::LeaderPollStatus::Running))
            }

            fn try_wait_exit(&mut self) -> std::io::Result<Option<ProcessExit>> {
                let step = self.0.lock().ok().and_then(|mut s| {
                    let next = s.wait_exits.pop_front();
                    next.map(|(adv, res)| {
                        if adv > 0 {
                            let _ = s.clock.advance_millis(adv);
                        }
                        res
                    })
                });
                step.unwrap_or(Ok(Some(ProcessExit::SUCCESS)))
            }

            fn kill_process_group(&mut self) -> std::io::Result<GroupKillOutcome> {
                let step = self.0.lock().ok().and_then(|mut s| s.group_kills.pop_front());
                step.unwrap_or(Ok(GroupKillOutcome::Signaled))
            }

            fn kill_direct_child(&mut self) -> std::io::Result<()> {
                let step = self.0.lock().ok().and_then(|mut s| s.direct_kills.pop_front());
                step.unwrap_or(Ok(()))
            }

            fn probe_group_stopped(&mut self) -> std::io::Result<GroupProbeStatus> {
                let step = self.0.lock().ok().and_then(|mut s| s.group_probes.pop_front());
                step.unwrap_or(Ok(GroupProbeStatus::NoLiveMembers))
            }

            fn probe_reaped_group_absent(&mut self) -> std::io::Result<bool> {
                let step = self.0.lock().ok().and_then(|mut s| s.absent_probes.pop_front());
                step.unwrap_or(Ok(true))
            }

            fn adopt_orphan_on_drop(&self) -> bool {
                self.0.lock().is_ok_and(|s| s.adopt_on_drop)
            }

            fn finalize_containment(&mut self) -> std::io::Result<()> {
                let step = self.0.lock().ok().and_then(|mut s| s.finalize_results.pop_front());
                step.unwrap_or(Ok(()))
            }
        }

        struct MatrixSpawnStep {
            child: std::io::Result<MatrixManagedChild>,
            stdin: std::io::Result<Option<ChildStdinStream>>,
            stdout: std::io::Result<Option<ChildOutputStream>>,
            stderr: std::io::Result<Option<ChildOutputStream>>,
        }

        struct MatrixProcessControl {
            steps: std::collections::VecDeque<MatrixSpawnStep>,
            current: Option<MatrixSpawnStep>,
        }

        impl ProcessControlPort for MatrixProcessControl {
            type Child = MatrixManagedChild;

            fn spawn_child(
                &mut self,
                _spec: &CommandSpec,
                _env_policy: &ChildEnvPolicy,
            ) -> std::io::Result<Self::Child> {
                self.current = self.steps.pop_front();
                match self.current.as_mut() {
                    Some(step) => {
                        core::mem::replace(&mut step.child, Err(std::io::Error::other("consumed")))
                    }
                    None => Err(std::io::Error::other("no scripted spawn")),
                }
            }

            fn start_stdin(
                &mut self,
                _child: &mut Self::Child,
                _stdin: &CommandStdin,
            ) -> std::io::Result<Option<ChildStdinStream>> {
                match self.current.as_mut() {
                    Some(step) => core::mem::replace(&mut step.stdin, Ok(None)),
                    None => Ok(None),
                }
            }

            fn start_stdout(
                &mut self,
                _child: &mut Self::Child,
            ) -> std::io::Result<Option<ChildOutputStream>> {
                match self.current.as_mut() {
                    Some(step) => core::mem::replace(&mut step.stdout, Ok(None)),
                    None => Ok(None),
                }
            }

            fn start_stderr(
                &mut self,
                _child: &mut Self::Child,
            ) -> std::io::Result<Option<ChildOutputStream>> {
                match self.current.take() {
                    Some(step) => step.stderr,
                    None => Ok(None),
                }
            }
        }

        fn make_managed(
            child: MatrixManagedChild,
            streams: super::super::super::StreamSlots,
            clock: std::sync::Arc<symbiote_runtime::ManualClock>,
            deadline_ms: u64,
        ) -> super::super::super::ManagedProcess<
            MatrixManagedChild,
            std::sync::Arc<symbiote_runtime::ManualClock>,
        > {
            use symbiote_runtime::ClockPort as _;

            let now = clock.now();
            super::super::super::ManagedProcess {
                lifecycle: super::super::super::ManagedLifecycle::Active(
                    super::super::super::ActiveChild::running(child),
                ),
                streams,
                clock,
                deadline: now.saturating_add_millis(deadline_ms),
                timeout: CliTimeoutSecs::const_new::<2>(),
                post_exit_grace_ms: 100,
                leader_probe_interval_ms: 25,
                last_leader_probe: None,
            }
        }

        fn push_ok_matrix_child(
            runner: &mut StdProcessRunner<
                std::sync::Arc<symbiote_runtime::ManualClock>,
                MatrixProcessControl,
            >,
            clock: &std::sync::Arc<symbiote_runtime::ManualClock>,
        ) {
            let mut st = MatrixChildState::new(std::sync::Arc::clone(clock));
            st.leader_polls
                .push_back((0, Ok(super::super::super::LeaderPollStatus::ExitedUnreaped)));
            runner.control_mut().steps.push_back(MatrixSpawnStep {
                child: Ok(MatrixManagedChild(std::sync::Arc::new(std::sync::Mutex::new(st)))),
                stdin: Ok(Some(ChildStdinStream::ready(Ok(())))),
                stdout: Ok(Some(ChildOutputStream::ready(b"ok".to_vec()))),
                stderr: Ok(Some(ChildOutputStream::ready(Vec::new()))),
            });
        }

        #[test]
        fn covers_std_runner_run_and_spawn_env_policy_matrix() {
            use std::collections::VecDeque;
            use std::sync::atomic::AtomicBool;
            use std::sync::{Arc, Mutex};

            use symbiote_runtime::ManualClock;

            use super::super::super::{LeaderPollStatus, ProcessFailure};

            let checked = sample_spec("matrix-cli", &[], "hi").map(|spec| {
                let clock = Arc::new(ManualClock::new());
                let control = MatrixProcessControl { steps: VecDeque::new(), current: None };
                let mut runner = StdProcessRunner::with_clock_control_and_timeout(
                    Arc::clone(&clock),
                    control,
                    CliTimeoutSecs::const_new::<5>(),
                );
                assert_eq!(
                    ProcessSpawner::max_timeout(&runner),
                    Some(CliTimeoutSecs::const_new::<5>())
                );

                push_ok_matrix_child(&mut runner, &clock);
                assert!(runner.run(&spec).is_ok());
                push_ok_matrix_child(&mut runner, &clock);
                assert!(matches!(
                    runner.run_cancellable(&spec, &AtomicBool::new(false)),
                    Ok(Some(_))
                ));
                push_ok_matrix_child(&mut runner, &clock);
                assert!(matches!(
                    runner.run_cancellable_with_timeout(
                        &spec,
                        CliTimeoutSecs::const_new::<2>(),
                        &AtomicBool::new(false),
                    ),
                    Ok(Some(_))
                ));
                push_ok_matrix_child(&mut runner, &clock);
                assert!(matches!(
                    runner.run_cancellable_with_timeout(
                        &spec,
                        CliTimeoutSecs::const_new::<10>(),
                        &AtomicBool::new(false),
                    ),
                    Ok(Some(_))
                ));

                assert!(matches!(
                    runner.run_with_env_policy(
                        &spec,
                        &ChildEnvPolicy::minimal(),
                        None,
                        Some(0),
                        None,
                    ),
                    Err(ProcessFailure::Terminal(ProcessError::TimedOut { .. }))
                ));
                assert!(matches!(
                    runner.run_with_env_policy(
                        &spec,
                        &ChildEnvPolicy::minimal(),
                        None,
                        None,
                        Some(&AtomicBool::new(true)),
                    ),
                    Ok(None)
                ));
                assert!(matches!(
                    runner.run_with_env_policy(&spec, &ChildEnvPolicy::minimal(), None, None, None),
                    Err(ProcessFailure::Terminal(ProcessError::SpawnFailed { .. }))
                ));

                let mut st_late_confirm = MatrixChildState::new(Arc::clone(&clock));
                st_late_confirm.leader_polls.push_back((0, Ok(LeaderPollStatus::ExitedUnreaped)));
                st_late_confirm.wait_exits.push_back((6_000, Ok(Some(ProcessExit::SUCCESS))));
                runner.control_mut().steps.push_back(MatrixSpawnStep {
                    child: Ok(MatrixManagedChild(Arc::new(Mutex::new(st_late_confirm)))),
                    stdin: Ok(None),
                    stdout: Ok(None),
                    stderr: Ok(None),
                });
                assert!(matches!(
                    runner.run_with_env_policy(
                        &spec,
                        &ChildEnvPolicy::minimal(),
                        None,
                        Some(500),
                        None,
                    ),
                    Err(ProcessFailure::Terminal(ProcessError::TimedOut { .. }))
                ));
            });
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn covers_std_runner_init_errors() {
            use std::collections::VecDeque;
            use std::io;
            use std::sync::{Arc, Mutex};

            use symbiote_runtime::ManualClock;

            use super::super::super::{LeaderPollStatus, ProcessFailure};

            let checked = sample_spec("matrix-cli-init", &[], "hi").map(|spec| {
                let clock = Arc::new(ManualClock::new());
                let control = MatrixProcessControl { steps: VecDeque::new(), current: None };
                let mut runner = StdProcessRunner::with_clock_control_and_timeout(
                    Arc::clone(&clock),
                    control,
                    CliTimeoutSecs::const_new::<5>(),
                );

                assert!(matches!(
                    runner.spawn_with_env_policy(&spec, &ChildEnvPolicy::minimal(), None, Some(0)),
                    Err(ProcessFailure::Terminal(ProcessError::TimedOut { .. }))
                ));
                assert!(matches!(
                    runner.spawn_with_env_policy(
                        &spec,
                        &ChildEnvPolicy::minimal(),
                        None,
                        Some(500),
                    ),
                    Err(ProcessFailure::Terminal(ProcessError::SpawnFailed { .. }))
                ));

                let st_stdin = MatrixChildState::new(Arc::clone(&clock));
                runner.control_mut().steps.push_back(MatrixSpawnStep {
                    child: Ok(MatrixManagedChild(Arc::new(Mutex::new(st_stdin)))),
                    stdin: Err(io::Error::other("stdin-init-fail")),
                    stdout: Ok(None),
                    stderr: Ok(None),
                });
                assert!(matches!(
                    runner.spawn_with_env_policy(
                        &spec,
                        &ChildEnvPolicy::minimal(),
                        None,
                        Some(500),
                    ),
                    Err(ProcessFailure::Terminal(ProcessError::IoFailed(_)))
                ));

                let mut st_stdout = MatrixChildState::new(Arc::clone(&clock));
                for _ in 0..40 {
                    st_stdout.group_kills.push_back(Err(io::Error::other("eperm")));
                    st_stdout.leader_polls.push_back((0, Ok(LeaderPollStatus::Running)));
                }
                runner.control_mut().steps.push_back(MatrixSpawnStep {
                    child: Ok(MatrixManagedChild(Arc::new(Mutex::new(st_stdout)))),
                    stdin: Ok(None),
                    stdout: Err(io::Error::other("stdout-init-fail")),
                    stderr: Ok(None),
                });
                assert!(matches!(
                    runner.spawn_with_env_policy(
                        &spec,
                        &ChildEnvPolicy::minimal(),
                        None,
                        Some(500),
                    ),
                    Err(ProcessFailure::Unconfirmed { stop_handle: Some(_), .. })
                ));

                let st_stderr = MatrixChildState::new(Arc::clone(&clock));
                runner.control_mut().steps.push_back(MatrixSpawnStep {
                    child: Ok(MatrixManagedChild(Arc::new(Mutex::new(st_stderr)))),
                    stdin: Ok(None),
                    stdout: Ok(None),
                    stderr: Err(io::Error::other("stderr-init-fail")),
                });
                assert!(matches!(
                    runner.spawn_with_env_policy(
                        &spec,
                        &ChildEnvPolicy::minimal(),
                        None,
                        Some(500),
                    ),
                    Err(ProcessFailure::Terminal(ProcessError::IoFailed(_)))
                ));
            });
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn covers_std_runner_active_failure_and_drop_adoption() {
            use std::collections::VecDeque;
            use std::io;
            use std::sync::{Arc, Mutex};

            use symbiote_runtime::{ManualClock, MonotonicInstant, SystemClock};

            use super::super::super::{
                ActiveChild, LeaderPollStatus, ManagedLifecycle, ManagedProcess, ProcessFailure,
                StreamSlots,
            };

            let checked = sample_spec("matrix-cli-drop", &[], "hi").map(|spec| {
                let clock = Arc::new(ManualClock::new());
                let control = MatrixProcessControl { steps: VecDeque::new(), current: None };
                let mut runner = StdProcessRunner::with_clock_control_and_timeout(
                    Arc::clone(&clock),
                    control,
                    CliTimeoutSecs::const_new::<5>(),
                );

                let mut st_unconf = MatrixChildState::new(Arc::clone(&clock));
                for _ in 0..40 {
                    st_unconf.group_kills.push_back(Err(io::Error::other("eperm")));
                    st_unconf.leader_polls.push_back((0, Ok(LeaderPollStatus::Running)));
                }
                runner.control_mut().steps.push_back(MatrixSpawnStep {
                    child: Ok(MatrixManagedChild(Arc::new(Mutex::new(st_unconf)))),
                    stdin: Ok(None),
                    stdout: Ok(Some(ChildOutputStream::ready_error("broken-pipe"))),
                    stderr: Ok(None),
                });
                assert!(matches!(
                    runner.run_with_env_policy(
                        &spec,
                        &ChildEnvPolicy::minimal(),
                        None,
                        Some(500),
                        None,
                    ),
                    Err(ProcessFailure::Unconfirmed { stop_handle: Some(_), .. })
                ));

                push_ok_matrix_child(&mut runner, &clock);
                if let Ok(mut h) = runner.spawn(&spec) {
                    assert!(matches!(h.try_wait(), Ok(Some(_))));
                    drop(h);
                }
                let st_drop_ok = MatrixChildState::new(Arc::clone(&clock));
                runner.control_mut().steps.push_back(MatrixSpawnStep {
                    child: Ok(MatrixManagedChild(Arc::new(Mutex::new(st_drop_ok)))),
                    stdin: Ok(None),
                    stdout: Ok(None),
                    stderr: Ok(None),
                });
                if let Ok(h) = runner.spawn(&spec) {
                    drop(h);
                }
                let mut st_adopt = MatrixChildState::new(Arc::clone(&clock));
                st_adopt.adopt_on_drop = true;
                st_adopt.group_kills.push_back(Err(io::Error::other("eperm-once")));
                st_adopt.group_kills.push_back(Err(io::Error::other("eperm-twice")));
                st_adopt
                    .leader_polls
                    .push_back((0, Ok(LeaderPollStatus::Reaped(ProcessExit::SUCCESS))));
                runner.control_mut().steps.push_back(MatrixSpawnStep {
                    child: Ok(MatrixManagedChild(Arc::new(Mutex::new(st_adopt)))),
                    stdin: Ok(None),
                    stdout: Ok(None),
                    stderr: Ok(None),
                });
                if let Ok(h) = runner.spawn(&spec) {
                    drop(h);
                }
                let mut sys_state = MatrixChildState::new(Arc::clone(&clock));
                sys_state.group_kills.push_back(Err(std::io::Error::other("no kill yet")));
                let mut sys_managed = ManagedProcess {
                    lifecycle: ManagedLifecycle::Active(ActiveChild::running(MatrixManagedChild(
                        Arc::new(Mutex::new(sys_state)),
                    ))),
                    streams: StreamSlots::empty(),
                    clock: SystemClock::new(),
                    deadline: MonotonicInstant::ZERO,
                    timeout: CliTimeoutSecs::const_new::<1>(),
                    post_exit_grace_ms: 100,
                    leader_probe_interval_ms: 25,
                    last_leader_probe: None,
                };
                // Neither a kill that fails nor a status that can't be known is a stop.
                assert!(!crate::Orphan::try_confirm_stopped(
                    &mut sys_managed,
                    crate::FailedTries::Few
                ));
                assert!(crate::Orphan::try_confirm_stopped(
                    &mut sys_managed,
                    crate::FailedTries::Few
                ));
            });
            assert_eq!(checked, Some(()));
        }

        /// The system shows the group only as long as its leader isn't reaped, and no kill gets
        /// through. Then only the question for exhausted kills finds out that nothing runs.
        #[test]
        fn orphan_with_restricted_visibility_is_confirmed_after_many_tries() {
            use std::sync::{Arc, Mutex};

            use symbiote_runtime::{MonotonicInstant, SystemClock};

            use super::super::super::{
                ActiveChild, LeaderPollStatus, ManagedLifecycle, ManagedProcess, StreamSlots,
            };
            use crate::FailedTries;

            let clock = Arc::new(symbiote_runtime::ManualClock::new());
            let mut state = MatrixChildState::new(Arc::clone(&clock));
            for _ in 0..2 {
                state.group_kills.push_back(Err(std::io::ErrorKind::PermissionDenied.into()));
                state.leader_polls.push_back((0, Ok(LeaderPollStatus::ExitedUnreaped)));
                state.group_probes.push_back(Ok(GroupProbeStatus::RestrictedVisibility));
            }
            let mut orphan = ManagedProcess {
                lifecycle: ManagedLifecycle::Active(ActiveChild::running(MatrixManagedChild(
                    Arc::new(Mutex::new(state)),
                ))),
                streams: StreamSlots::empty(),
                clock: SystemClock::new(),
                deadline: MonotonicInstant::ZERO,
                timeout: CliTimeoutSecs::const_new::<1>(),
                post_exit_grace_ms: 100,
                leader_probe_interval_ms: 25,
                last_leader_probe: None,
            };
            assert!(!crate::Orphan::try_confirm_stopped(&mut orphan, FailedTries::Few));
            assert!(crate::Orphan::try_confirm_stopped(&mut orphan, FailedTries::Many));
        }

        /// Kills fail for a while, and not because they are refused. The leader must not be reaped
        /// then, or no kill could reach the descendant that is left once they get through.
        #[test]
        fn orphan_whose_kills_fail_is_killed_again_when_they_work() {
            use std::sync::{Arc, Mutex};

            use symbiote_runtime::{MonotonicInstant, SystemClock};

            use super::super::super::{
                ActiveChild, LeaderPollStatus, ManagedLifecycle, ManagedProcess, StreamSlots,
            };
            use crate::FailedTries;

            const FAILED_TRIES: usize = 3;
            let clock = Arc::new(symbiote_runtime::ManualClock::new());
            let mut state = MatrixChildState::new(Arc::clone(&clock));
            for _ in 0..FAILED_TRIES {
                state.group_kills.push_back(Err(std::io::ErrorKind::TimedOut.into()));
                state.leader_polls.push_back((0, Ok(LeaderPollStatus::ExitedUnreaped)));
                state.group_probes.push_back(Ok(GroupProbeStatus::RestrictedVisibility));
            }
            // The descendant lives until a kill gets through.
            state.absent_probes.push_back(Ok(false));
            let child = Arc::new(Mutex::new(state));
            let mut orphan = ManagedProcess {
                lifecycle: ManagedLifecycle::Active(ActiveChild::running(MatrixManagedChild(
                    Arc::clone(&child),
                ))),
                streams: StreamSlots::empty(),
                clock: SystemClock::new(),
                deadline: MonotonicInstant::ZERO,
                timeout: CliTimeoutSecs::const_new::<1>(),
                post_exit_grace_ms: 100,
                leader_probe_interval_ms: 25,
                last_leader_probe: None,
            };
            for _ in 0..FAILED_TRIES {
                assert!(!crate::Orphan::try_confirm_stopped(&mut orphan, FailedTries::Many));
            }
            // Now the kill gets through, and it must be sent.
            let marked = child.lock().map(|mut state| {
                state.group_kills.push_back(Ok(GroupKillOutcome::Signaled));
            });
            assert!(marked.is_ok());
            assert!(crate::Orphan::try_confirm_stopped(&mut orphan, FailedTries::Many));
            assert_eq!(child.lock().map(|state| state.group_kills.len()).ok(), Some(0));
        }

        /// A later time would give the output more than its own.
        #[test]
        fn first_sight_of_the_exit_stays() {
            use std::sync::{Arc, Mutex};

            use symbiote_runtime::{ManualClock, MonotonicInstant};

            use super::super::super::{LeaderPollStatus, ManagedLifecycle, StreamSlots};

            let clock = Arc::new(ManualClock::new());
            let mut state = MatrixChildState::new(Arc::clone(&clock));
            for _ in 0..2 {
                state.leader_polls.push_back((5, Ok(LeaderPollStatus::ExitedUnreaped)));
            }
            let child = MatrixManagedChild(Arc::new(Mutex::new(state)));
            let mut managed = make_managed(child, StreamSlots::empty(), Arc::clone(&clock), 500);
            let mut seen = Vec::new();
            if let ManagedLifecycle::Active(active) = &mut managed.lifecycle {
                for _ in 0..2 {
                    seen.push(active.poll_leader_exit(&clock).ok().flatten());
                }
            }
            assert_eq!(seen, [Some(MonotonicInstant::from_millis(5)); 2]);
        }

        /// The same child, whose output comes after it was killed, and whose exit is seen too late.
        #[test]
        fn output_is_taken_after_a_kill_but_not_after_the_time_limit() {
            use std::sync::{Arc, Mutex};

            use symbiote_runtime::ManualClock;

            use super::super::super::{LeaderPollStatus, StreamSlots};

            let start = |exit_after_ms: u64| {
                let clock = Arc::new(ManualClock::new());
                let mut state = MatrixChildState::new(Arc::clone(&clock));
                state.leader_polls.push_back((exit_after_ms, Ok(LeaderPollStatus::ExitedUnreaped)));
                let (tx, stream) = ChildOutputStream::paired();
                let streams =
                    StreamSlots { stdin: None, stdout: Some(stream.into_slot()), stderr: None };
                let child = MatrixManagedChild(Arc::new(Mutex::new(state)));
                (tx, make_managed(child, streams, clock, 500))
            };

            let (tx, mut managed) = start(0);
            assert_eq!(managed.try_wait(), Ok(None));
            assert!(managed.kill().is_err());
            assert_eq!(managed.try_wait(), Ok(None));
            assert!(tx.send_bytes(b"answer".to_vec()));
            tx.finish();
            let output = managed.try_wait().ok().flatten();
            assert_eq!(output.map(|output| output.stdout), Some("answer".to_owned()));
            assert!(matches!(managed.try_wait(), Err(ProcessError::IoFailed(_))));

            let (_tx, mut managed) = start(500);
            assert!(matches!(managed.try_wait(), Err(ProcessError::TimedOut { .. })));

            #[cfg_attr(not(unix), allow(unused_variables))]
            let (tx, mut managed) = start(0);
            assert_eq!(managed.try_wait(), Ok(None));
            let _ = managed.clock.advance_millis(100);
            #[cfg(unix)]
            {
                assert_eq!(managed.try_wait(), Ok(None));
                assert!(tx.send_bytes(more_than_a_pipe_holds()));
            }
            let incomplete = matches!(managed.try_wait(), Err(ProcessError::IncompleteOutput(_)));
            assert_eq!(incomplete, cfg!(unix));
        }

        #[test]
        fn covers_managed_try_wait_stream_leader_and_post_exit_paths() {
            use std::io;
            use std::sync::{Arc, Mutex};

            use symbiote_runtime::ManualClock;

            use super::super::super::{LeaderPollStatus, StreamSlots};

            let clock = Arc::new(ManualClock::new());
            let st_expired = Arc::new(Mutex::new(MatrixChildState::new(Arc::clone(&clock))));
            let mut m_expired = make_managed(
                MatrixManagedChild(st_expired),
                StreamSlots::empty(),
                Arc::clone(&clock),
                10,
            );
            let _ = clock.advance_millis(20);
            assert!(matches!(m_expired.try_wait(), Err(ProcessError::TimedOut { .. })));
            assert!(matches!(m_expired.try_wait(), Err(ProcessError::IoFailed(_))));
            assert_eq!(m_expired.kill(), Ok(()));

            let mut m_stream_ok = make_managed(
                MatrixManagedChild(Arc::new(Mutex::new(MatrixChildState::new(Arc::clone(&clock))))),
                StreamSlots {
                    stdin: None,
                    stdout: Some(ChildOutputStream::ready_error("entry-err").into_slot()),
                    stderr: None,
                },
                Arc::clone(&clock),
                500,
            );
            assert!(matches!(m_stream_ok.try_wait(), Err(ProcessError::IoFailed(_))));

            let mut st_stream_err = MatrixChildState::new(Arc::clone(&clock));
            st_stream_err.group_kills.push_back(Err(io::Error::other("abort-fail")));
            let mut m_stream_err = make_managed(
                MatrixManagedChild(Arc::new(Mutex::new(st_stream_err))),
                StreamSlots {
                    stdin: None,
                    stdout: Some(ChildOutputStream::ready_error("entry-err-2").into_slot()),
                    stderr: None,
                },
                Arc::clone(&clock),
                500,
            );
            assert!(matches!(m_stream_err.try_wait(), Err(ProcessError::IoFailed(_))));

            let mut st_poll_err = MatrixChildState::new(Arc::clone(&clock));
            st_poll_err.leader_polls.push_back((0, Err(io::Error::other("ps-fail"))));
            let mut m_poll_err = make_managed(
                MatrixManagedChild(Arc::new(Mutex::new(st_poll_err))),
                StreamSlots::empty(),
                Arc::clone(&clock),
                500,
            );
            assert!(matches!(m_poll_err.try_wait(), Err(ProcessError::IoFailed(_))));

            let (_tx_run, out_run) = ChildOutputStream::paired();
            let mut st_run = MatrixChildState::new(Arc::clone(&clock));
            st_run.leader_polls.push_back((0, Ok(LeaderPollStatus::Running)));
            st_run.leader_polls.push_back((500, Ok(LeaderPollStatus::Running)));
            let mut m_run = make_managed(
                MatrixManagedChild(Arc::new(Mutex::new(st_run))),
                StreamSlots { stdin: None, stdout: Some(out_run.into_slot()), stderr: None },
                Arc::clone(&clock),
                400,
            );
            assert_eq!(m_run.try_wait(), Ok(None));
            assert_eq!(m_run.try_wait(), Ok(None));
            let _ = clock.advance_millis(30);
            assert!(matches!(m_run.try_wait(), Err(ProcessError::TimedOut { .. })));

            let (tx_ragk, out_ragk) = ChildOutputStream::paired();
            let mut st_ragk = MatrixChildState::new(Arc::clone(&clock));
            st_ragk.group_kills.push_back(Ok(GroupKillOutcome::Signaled));
            st_ragk.group_probes.push_back(Err(io::Error::other("probe-fail-1")));
            st_ragk.group_kills.push_back(Ok(GroupKillOutcome::Signaled));
            st_ragk.group_probes.push_back(Err(io::Error::other("probe-fail-2")));
            st_ragk.leader_polls.push_back((500, Ok(LeaderPollStatus::ExitedUnreaped)));
            let mut m_ragk = make_managed(
                MatrixManagedChild(Arc::new(Mutex::new(st_ragk))),
                StreamSlots { stdin: None, stdout: Some(out_ragk.into_slot()), stderr: None },
                Arc::clone(&clock),
                400,
            );
            assert!(m_ragk.kill().is_err());
            assert!(m_ragk.kill().is_err());
            tx_ragk.finish();
            assert!(matches!(m_ragk.try_wait(), Err(ProcessError::TimedOut { .. })));
        }

        #[test]
        fn covers_managed_post_exit_repoll_and_draining() {
            use std::io;
            use std::sync::{Arc, Mutex, mpsc};

            use symbiote_runtime::ManualClock;

            use super::super::super::{LeaderPollStatus, StreamSlots};

            let clock = Arc::new(ManualClock::new());
            let (tx_ok, out_ok) = ChildOutputStream::paired();
            let mut st_ok = MatrixChildState::new(Arc::clone(&clock));
            st_ok.leader_polls.push_back((0, Ok(LeaderPollStatus::ExitedUnreaped)));
            st_ok.on_leader_poll.push_back(Some(Box::new(move || tx_ok.finish())));
            let mut m_ok = make_managed(
                MatrixManagedChild(Arc::new(Mutex::new(st_ok))),
                StreamSlots { stdin: None, stdout: Some(out_ok.into_slot()), stderr: None },
                Arc::clone(&clock),
                500,
            );
            assert!(matches!(m_ok.try_wait(), Ok(Some(_))));

            let (tx_fail, out_fail) = ChildOutputStream::paired();
            let mut st_fail = MatrixChildState::new(Arc::clone(&clock));
            st_fail.leader_polls.push_back((0, Ok(LeaderPollStatus::ExitedUnreaped)));
            st_fail.on_leader_poll.push_back(Some(Box::new(move || {
                tx_fail.fail(io::Error::other("post-exit-fail"));
            })));
            let mut m_fail = make_managed(
                MatrixManagedChild(Arc::new(Mutex::new(st_fail))),
                StreamSlots { stdin: None, stdout: Some(out_fail.into_slot()), stderr: None },
                Arc::clone(&clock),
                500,
            );
            assert!(matches!(m_fail.try_wait(), Err(ProcessError::IoFailed(_))));

            let (tx_abort, out_abort) = ChildOutputStream::paired();
            let mut st_abort = MatrixChildState::new(Arc::clone(&clock));
            st_abort.leader_polls.push_back((0, Ok(LeaderPollStatus::ExitedUnreaped)));
            st_abort.on_leader_poll.push_back(Some(Box::new(move || {
                tx_abort.fail(io::Error::other("post-exit-fail-2"));
            })));
            st_abort.group_kills.push_back(Err(io::Error::other("abort-err-post-exit")));
            let mut m_abort = make_managed(
                MatrixManagedChild(Arc::new(Mutex::new(st_abort))),
                StreamSlots { stdin: None, stdout: Some(out_abort.into_slot()), stderr: None },
                Arc::clone(&clock),
                500,
            );
            assert!(matches!(m_abort.try_wait(), Err(ProcessError::IoFailed(_))));

            #[cfg_attr(not(unix), allow(unused_variables))]
            let (tx_dr, out_dr) = ChildOutputStream::paired();
            let mut st_dr = MatrixChildState::new(Arc::clone(&clock));
            st_dr.leader_polls.push_back((0, Ok(LeaderPollStatus::ExitedUnreaped)));
            st_dr.group_kills.push_back(Err(io::Error::other("kill-while-draining")));
            st_dr.group_kills.push_back(Err(io::Error::other("reap-err-in-try-wait")));
            let mut m_dr = make_managed(
                MatrixManagedChild(Arc::new(Mutex::new(st_dr))),
                StreamSlots { stdin: None, stdout: Some(out_dr.into_slot()), stderr: None },
                Arc::clone(&clock),
                500,
            );
            assert_eq!(m_dr.try_wait(), Ok(None));
            assert_eq!(m_dr.try_wait(), Ok(None));
            assert!(m_dr.kill().is_err());
            let _ = clock.advance_millis(150);
            #[cfg(unix)]
            {
                assert_eq!(m_dr.try_wait(), Ok(None));
                assert!(tx_dr.send_bytes(more_than_a_pipe_holds()));
            }
            assert!(matches!(m_dr.try_wait(), Err(ProcessError::IoFailed(_))));

            let (_stdin_tx, stdin_rx) = mpsc::sync_channel::<io::Result<()>>(1);
            let mut st_stdin_pend = MatrixChildState::new(Arc::clone(&clock));
            st_stdin_pend.leader_polls.push_back((0, Ok(LeaderPollStatus::ExitedUnreaped)));
            let mut m_stdin_pend = make_managed(
                MatrixManagedChild(Arc::new(Mutex::new(st_stdin_pend))),
                StreamSlots {
                    stdin: Some(ChildStdinStream::pending(stdin_rx).into_slot()),
                    stdout: None,
                    stderr: None,
                },
                Arc::clone(&clock),
                500,
            );
            assert_eq!(m_stdin_pend.try_wait(), Ok(None));
            let _ = clock.advance_millis(150);
            assert!(matches!(m_stdin_pend.try_wait(), Err(ProcessError::IoFailed(_))));
        }

        #[test]
        fn covers_managed_reaped_finalization_and_late_reap() {
            use std::io;
            use std::sync::{Arc, Mutex};

            use symbiote_runtime::ManualClock;

            use super::super::super::{LeaderPollStatus, StreamSlots};

            let clock = Arc::new(ManualClock::new());
            let mut st_reaped_ok = MatrixChildState::new(Arc::clone(&clock));
            st_reaped_ok
                .leader_polls
                .push_back((0, Ok(LeaderPollStatus::Reaped(ProcessExit::SUCCESS))));
            let mut m_reaped_ok = make_managed(
                MatrixManagedChild(Arc::new(Mutex::new(st_reaped_ok))),
                StreamSlots::empty(),
                Arc::clone(&clock),
                500,
            );
            assert!(matches!(m_reaped_ok.try_wait(), Ok(Some(_))));

            let mut st_reaped_err = MatrixChildState::new(Arc::clone(&clock));
            st_reaped_err
                .leader_polls
                .push_back((0, Ok(LeaderPollStatus::Reaped(ProcessExit::SUCCESS))));
            st_reaped_err.finalize_results.push_back(Err(io::Error::other("rmdir-ebusy")));
            st_reaped_err.finalize_results.push_back(Err(io::Error::other("rmdir-ebusy-2")));
            let mut m_reaped_err = make_managed(
                MatrixManagedChild(Arc::new(Mutex::new(st_reaped_err))),
                StreamSlots::empty(),
                Arc::clone(&clock),
                500,
            );
            assert!(matches!(m_reaped_err.try_wait(), Err(ProcessError::IoFailed(_))));
            assert!(matches!(m_reaped_err.kill(), Err(ProcessError::IoFailed(_))));

            let mut st_late_reap = MatrixChildState::new(Arc::clone(&clock));
            st_late_reap.leader_polls.push_back((0, Ok(LeaderPollStatus::ExitedUnreaped)));
            st_late_reap.wait_exits.push_back((600, Ok(Some(ProcessExit::SUCCESS))));
            let mut m_late_reap = make_managed(
                MatrixManagedChild(Arc::new(Mutex::new(st_late_reap))),
                StreamSlots::empty(),
                Arc::clone(&clock),
                500,
            );
            assert!(matches!(m_late_reap.try_wait(), Err(ProcessError::TimedOut { .. })));
        }

        #[test]
        fn covers_managed_reap_after_group_kill_matrix() {
            use std::io;
            use std::sync::{Arc, Mutex};

            use symbiote_runtime::ManualClock;

            use super::super::super::StreamSlots;

            let clock = Arc::new(ManualClock::new());
            let mut st_rv_fin = MatrixChildState::new(Arc::clone(&clock));
            st_rv_fin.group_probes.push_back(Ok(GroupProbeStatus::RestrictedVisibility));
            st_rv_fin.wait_exits.push_back((0, Ok(Some(ProcessExit::SUCCESS))));
            st_rv_fin.absent_probes.push_back(Ok(true));
            st_rv_fin.finalize_results.push_back(Err(io::Error::other("fin-fail")));
            let mut m_rv_fin = make_managed(
                MatrixManagedChild(Arc::new(Mutex::new(st_rv_fin))),
                StreamSlots::empty(),
                Arc::clone(&clock),
                500,
            );
            assert!(matches!(m_rv_fin.kill(), Err(ProcessError::IoFailed(_))));

            let mut st_nl_fin = MatrixChildState::new(Arc::clone(&clock));
            st_nl_fin.group_probes.push_back(Ok(GroupProbeStatus::NoLiveMembers));
            st_nl_fin.wait_exits.push_back((0, Ok(Some(ProcessExit::SUCCESS))));
            st_nl_fin.finalize_results.push_back(Err(io::Error::other("fin-nl-fail")));
            let mut m_nl_fin = make_managed(
                MatrixManagedChild(Arc::new(Mutex::new(st_nl_fin))),
                StreamSlots::empty(),
                Arc::clone(&clock),
                500,
            );
            assert!(matches!(m_nl_fin.kill(), Err(ProcessError::IoFailed(_))));

            let mut st_wait_err = MatrixChildState::new(Arc::clone(&clock));
            st_wait_err.group_probes.push_back(Ok(GroupProbeStatus::NoLiveMembers));
            st_wait_err.wait_exits.push_back((0, Err(io::Error::other("wait-fail"))));
            let mut m_wait_err = make_managed(
                MatrixManagedChild(Arc::new(Mutex::new(st_wait_err))),
                StreamSlots::empty(),
                Arc::clone(&clock),
                500,
            );
            assert!(matches!(m_wait_err.kill(), Err(ProcessError::IoFailed(_))));

            let mut st_reap_window = MatrixChildState::new(Arc::clone(&clock));
            st_reap_window.group_probes.push_back(Ok(GroupProbeStatus::NoLiveMembers));
            for _ in 0..55 {
                st_reap_window.wait_exits.push_back((0, Ok(None)));
            }
            let mut m_reap_window = make_managed(
                MatrixManagedChild(Arc::new(Mutex::new(st_reap_window))),
                StreamSlots::empty(),
                Arc::clone(&clock),
                500,
            );
            assert!(matches!(m_reap_window.kill(), Err(ProcessError::IoFailed(_))));

            let mut st_live_exh = MatrixChildState::new(Arc::clone(&clock));
            for _ in 0..55 {
                st_live_exh.group_probes.push_back(Ok(GroupProbeStatus::LiveMembersRemain));
            }
            let mut m_live_exh = make_managed(
                MatrixManagedChild(Arc::new(Mutex::new(st_live_exh))),
                StreamSlots::empty(),
                Arc::clone(&clock),
                500,
            );
            assert!(matches!(m_live_exh.kill(), Err(ProcessError::IoFailed(_))));

            let mut st_rv_wait = MatrixChildState::new(Arc::clone(&clock));
            st_rv_wait.group_probes.push_back(Ok(GroupProbeStatus::RestrictedVisibility));
            st_rv_wait.wait_exits.push_back((0, Ok(None)));
            st_rv_wait.group_probes.push_back(Ok(GroupProbeStatus::RestrictedVisibility));
            st_rv_wait.wait_exits.push_back((0, Err(io::Error::other("rv-wait-err"))));
            let mut m_rv_wait = make_managed(
                MatrixManagedChild(Arc::new(Mutex::new(st_rv_wait))),
                StreamSlots::empty(),
                Arc::clone(&clock),
                500,
            );
            assert!(matches!(m_rv_wait.kill(), Err(ProcessError::IoFailed(_))));

            let mut st_abs_ok = MatrixChildState::new(Arc::clone(&clock));
            st_abs_ok.group_probes.push_back(Ok(GroupProbeStatus::RestrictedVisibility));
            st_abs_ok.wait_exits.push_back((0, Ok(Some(ProcessExit::SUCCESS))));
            st_abs_ok.absent_probes.push_back(Ok(false));
            st_abs_ok.absent_probes.push_back(Ok(true));
            let mut m_abs_ok = make_managed(
                MatrixManagedChild(Arc::new(Mutex::new(st_abs_ok))),
                StreamSlots::empty(),
                Arc::clone(&clock),
                500,
            );
            assert_eq!(m_abs_ok.kill(), Ok(()));

            let mut st_abs_err = MatrixChildState::new(Arc::clone(&clock));
            st_abs_err.group_probes.push_back(Ok(GroupProbeStatus::RestrictedVisibility));
            st_abs_err.wait_exits.push_back((0, Ok(Some(ProcessExit::SUCCESS))));
            st_abs_err.absent_probes.push_back(Err(io::Error::other("abs-err")));
            let mut m_abs_err = make_managed(
                MatrixManagedChild(Arc::new(Mutex::new(st_abs_err))),
                StreamSlots::empty(),
                Arc::clone(&clock),
                500,
            );
            assert!(matches!(m_abs_err.kill(), Err(ProcessError::IoFailed(_))));
        }

        #[test]
        fn covers_managed_poll_stop_status_basic_and_orphan() {
            use std::io;
            use std::sync::{Arc, Mutex};

            use symbiote_runtime::ManualClock;

            use super::super::super::{
                LeaderPollStatus, ManagedLifecycle, ProcessStopStatus, StreamSlots,
            };

            let clock = Arc::new(ManualClock::new());
            let mut st_basic = MatrixChildState::new(Arc::clone(&clock));
            st_basic.leader_polls.push_back((0, Err(io::Error::other("poll-err"))));
            st_basic.leader_polls.push_back((0, Ok(LeaderPollStatus::Running)));
            st_basic.leader_polls.push_back((0, Ok(LeaderPollStatus::ExitedUnreaped)));
            st_basic.group_probes.push_back(Err(io::Error::other("gp-err")));
            st_basic.leader_polls.push_back((0, Ok(LeaderPollStatus::ExitedUnreaped)));
            st_basic.group_probes.push_back(Ok(GroupProbeStatus::LiveMembersRemain));
            st_basic.leader_polls.push_back((0, Ok(LeaderPollStatus::ExitedUnreaped)));
            st_basic.group_probes.push_back(Ok(GroupProbeStatus::NoLiveMembers));
            st_basic.wait_exits.push_back((0, Ok(None)));
            st_basic.leader_polls.push_back((0, Ok(LeaderPollStatus::ExitedUnreaped)));
            st_basic.group_probes.push_back(Ok(GroupProbeStatus::NoLiveMembers));
            st_basic.wait_exits.push_back((0, Err(io::Error::other("wait-err"))));
            st_basic.leader_polls.push_back((0, Ok(LeaderPollStatus::ExitedUnreaped)));
            st_basic.group_probes.push_back(Ok(GroupProbeStatus::NoLiveMembers));
            st_basic.wait_exits.push_back((0, Ok(Some(ProcessExit::SUCCESS))));
            let mut m_basic = make_managed(
                MatrixManagedChild(Arc::new(Mutex::new(st_basic))),
                StreamSlots::empty(),
                Arc::clone(&clock),
                500,
            );
            assert_eq!(m_basic.poll_stop_status(), ProcessStopStatus::Inconclusive);
            assert_eq!(m_basic.poll_stop_status(), ProcessStopStatus::StillRunning);
            assert_eq!(m_basic.poll_stop_status(), ProcessStopStatus::Inconclusive);
            assert_eq!(m_basic.poll_stop_status(), ProcessStopStatus::StillRunning);
            assert_eq!(m_basic.poll_stop_status(), ProcessStopStatus::StillRunning);
            assert_eq!(m_basic.poll_stop_status(), ProcessStopStatus::Inconclusive);
            assert!(m_basic.poll_stop_status().is_confirmed());
            assert!(m_basic.poll_stop_status().is_confirmed());
            m_basic.lifecycle = ManagedLifecycle::OrphanAdopted;
            assert_eq!(m_basic.poll_stop_status(), ProcessStopStatus::Inconclusive);
        }

        #[test]
        fn covers_managed_poll_stop_status_restricted_and_finalization() {
            use std::io;
            use std::sync::{Arc, Mutex};

            use symbiote_runtime::ManualClock;

            use super::super::super::{LeaderPollStatus, ProcessStopStatus, StreamSlots};

            let clock = Arc::new(ManualClock::new());
            let mut st_rv = MatrixChildState::new(Arc::clone(&clock));
            st_rv.leader_polls.push_back((0, Ok(LeaderPollStatus::ExitedUnreaped)));
            st_rv.leader_polls.push_back((0, Ok(LeaderPollStatus::ExitedUnreaped)));
            st_rv.group_probes.push_back(Ok(GroupProbeStatus::RestrictedVisibility));
            st_rv.group_kills.push_back(Ok(GroupKillOutcome::Signaled));
            st_rv.group_probes.push_back(Err(io::Error::other("enter-ragk")));
            st_rv.leader_polls.push_back((0, Ok(LeaderPollStatus::ExitedUnreaped)));
            st_rv.group_probes.push_back(Ok(GroupProbeStatus::RestrictedVisibility));
            st_rv.wait_exits.push_back((0, Ok(None)));
            st_rv.leader_polls.push_back((0, Ok(LeaderPollStatus::ExitedUnreaped)));
            st_rv.group_probes.push_back(Ok(GroupProbeStatus::RestrictedVisibility));
            st_rv.wait_exits.push_back((0, Err(io::Error::other("wait-rv"))));
            st_rv.leader_polls.push_back((0, Ok(LeaderPollStatus::ExitedUnreaped)));
            st_rv.group_probes.push_back(Ok(GroupProbeStatus::RestrictedVisibility));
            st_rv.wait_exits.push_back((0, Ok(Some(ProcessExit::SUCCESS))));
            st_rv.absent_probes.push_back(Ok(false));
            st_rv.absent_probes.push_back(Ok(false));
            st_rv.absent_probes.push_back(Err(io::Error::other("abs-err")));
            st_rv.absent_probes.push_back(Ok(true));
            let mut m_rv = make_managed(
                MatrixManagedChild(Arc::new(Mutex::new(st_rv))),
                StreamSlots::empty(),
                Arc::clone(&clock),
                500,
            );
            assert_eq!(m_rv.poll_stop_status(), ProcessStopStatus::Inconclusive);
            assert!(m_rv.kill().is_err());
            assert_eq!(m_rv.poll_stop_status(), ProcessStopStatus::StillRunning);
            assert_eq!(m_rv.poll_stop_status(), ProcessStopStatus::Inconclusive);
            assert_eq!(m_rv.poll_stop_status(), ProcessStopStatus::StillRunning);
            assert_eq!(m_rv.poll_stop_status(), ProcessStopStatus::StillRunning);
            assert_eq!(m_rv.poll_stop_status(), ProcessStopStatus::Inconclusive);
            assert!(m_rv.poll_stop_status().is_confirmed());

            let mut st_dr_fin = MatrixChildState::new(Arc::clone(&clock));
            st_dr_fin
                .leader_polls
                .push_back((0, Ok(LeaderPollStatus::Reaped(ProcessExit::SUCCESS))));
            st_dr_fin.finalize_results.push_back(Err(io::Error::other("fin-pending")));
            st_dr_fin.finalize_results.push_back(Ok(()));
            let mut m_dr_fin = make_managed(
                MatrixManagedChild(Arc::new(Mutex::new(st_dr_fin))),
                StreamSlots::empty(),
                Arc::clone(&clock),
                500,
            );
            assert_eq!(m_dr_fin.poll_stop_status(), ProcessStopStatus::Inconclusive);
            assert!(m_dr_fin.poll_stop_status().is_confirmed());

            for immediate in [Ok(true), Err(io::Error::other("imm-err"))] {
                let mut st_imm = MatrixChildState::new(Arc::clone(&clock));
                st_imm.leader_polls.push_back((0, Ok(LeaderPollStatus::Running)));
                st_imm.group_kills.push_back(Ok(GroupKillOutcome::Signaled));
                st_imm.group_probes.push_back(Err(io::Error::other("enter-ragk")));
                st_imm.leader_polls.push_back((0, Ok(LeaderPollStatus::ExitedUnreaped)));
                st_imm.group_probes.push_back(Ok(GroupProbeStatus::RestrictedVisibility));
                st_imm.wait_exits.push_back((0, Ok(Some(ProcessExit::SUCCESS))));
                st_imm.absent_probes.push_back(immediate);
                let mut m_imm = make_managed(
                    MatrixManagedChild(Arc::new(Mutex::new(st_imm))),
                    StreamSlots::empty(),
                    Arc::clone(&clock),
                    500,
                );
                assert!(m_imm.kill().is_err());
                drop(m_imm.poll_stop_status());
            }
        }

        fn make_managed_after_group_kill(
            state: MatrixChildState,
            clock: std::sync::Arc<symbiote_runtime::ManualClock>,
        ) -> super::super::super::ManagedProcess<
            MatrixManagedChild,
            std::sync::Arc<symbiote_runtime::ManualClock>,
        > {
            use std::sync::{Arc, Mutex};

            use super::super::super::{ChildReapState, ManagedLifecycle, StreamSlots};

            let mut managed = make_managed(
                MatrixManagedChild(Arc::new(Mutex::new(state))),
                StreamSlots::empty(),
                clock,
                500,
            );
            if let ManagedLifecycle::Active(active) = &mut managed.lifecycle {
                active.reap_state = ChildReapState::GroupKillSentUnreaped;
            }
            managed
        }

        #[test]
        fn covers_managed_reaped_leader_poll_stop_status_matrix() {
            use std::io;
            use std::sync::{Arc, Mutex};

            use symbiote_runtime::ManualClock;

            use super::super::super::{
                ConfirmedTermination, LeaderPollStatus, ProcessStopStatus, StreamSlots,
                TerminationProofBasis,
            };

            let clock = Arc::new(ManualClock::new());

            // 1. Running -> LeaderPollStatus::Reaped -> LeaderReapedUnkilled probe matrix.
            let mut st_unkilled = MatrixChildState::new(Arc::clone(&clock));
            st_unkilled
                .leader_polls
                .push_back((0, Ok(LeaderPollStatus::Reaped(ProcessExit::SUCCESS))));
            st_unkilled.group_probes.push_back(Ok(GroupProbeStatus::LiveMembersRemain));
            st_unkilled.group_probes.push_back(Ok(GroupProbeStatus::RestrictedVisibility));
            st_unkilled.group_probes.push_back(Err(io::Error::other("unkilled-probe-err")));
            st_unkilled.group_probes.push_back(Ok(GroupProbeStatus::NoLiveMembers));
            let mut m_unkilled = make_managed(
                MatrixManagedChild(Arc::new(Mutex::new(st_unkilled))),
                StreamSlots::empty(),
                Arc::clone(&clock),
                500,
            );
            assert_eq!(m_unkilled.poll_stop_status(), ProcessStopStatus::StillRunning);
            assert_eq!(m_unkilled.poll_stop_status(), ProcessStopStatus::Inconclusive);
            assert_eq!(m_unkilled.poll_stop_status(), ProcessStopStatus::Inconclusive);
            assert_eq!(
                m_unkilled.poll_stop_status().termination().map(ConfirmedTermination::basis),
                Some(TerminationProofBasis::LeaderAndGroupReaped)
            );

            // 2. RunningAfterGroupKill -> LeaderPollStatus::Reaped -> LeaderReapedAfterGroupKill
            //    probe matrix including probe error, RestrictedVisibility -> absent false,
            //    and kill() entry from LeaderReapedAwaitingGroup.
            let mut st_after_kill = MatrixChildState::new(Arc::clone(&clock));
            st_after_kill
                .leader_polls
                .push_back((0, Ok(LeaderPollStatus::Reaped(ProcessExit::Signaled))));
            st_after_kill.group_probes.push_back(Ok(GroupProbeStatus::LiveMembersRemain));
            st_after_kill.group_probes.push_back(Err(io::Error::other("after-kill-probe-err")));
            st_after_kill.group_probes.push_back(Ok(GroupProbeStatus::RestrictedVisibility));
            st_after_kill.absent_probes.push_back(Ok(false));
            st_after_kill.absent_probes.push_back(Ok(true));
            let mut m_after_kill = make_managed_after_group_kill(st_after_kill, Arc::clone(&clock));
            assert_eq!(m_after_kill.poll_stop_status(), ProcessStopStatus::StillRunning);
            assert_eq!(m_after_kill.poll_stop_status(), ProcessStopStatus::Inconclusive);
            assert_eq!(m_after_kill.poll_stop_status(), ProcessStopStatus::StillRunning);
            assert_eq!(m_after_kill.kill(), Ok(()));

            // 3. RunningAfterGroupKill + RestrictedVisibility immediate Ok(true) and Err(_).
            for (absent_res, expect_confirmed) in
                [(Ok(true), true), (Err(io::Error::other("absent-imm-err")), false)]
            {
                let mut st_imm = MatrixChildState::new(Arc::clone(&clock));
                st_imm
                    .leader_polls
                    .push_back((0, Ok(LeaderPollStatus::Reaped(ProcessExit::SUCCESS))));
                st_imm.group_probes.push_back(Ok(GroupProbeStatus::RestrictedVisibility));
                st_imm.absent_probes.push_back(absent_res);
                let mut m_imm = make_managed_after_group_kill(st_imm, Arc::clone(&clock));
                let status = m_imm.poll_stop_status();
                assert_eq!(status.is_confirmed(), expect_confirmed);
            }
        }

        #[test]
        fn covers_managed_reaped_leader_try_wait_and_kill_matrix() {
            use std::io;
            use std::sync::{Arc, Mutex};

            use symbiote_runtime::ManualClock;

            use super::super::super::{
                ActiveChild, ChildReapState, LeaderPollStatus, ManagedLifecycle, ProcessStopStatus,
                StreamSlots,
            };

            let clock = Arc::new(ManualClock::new());

            // 1. RunningAfterGroupKill in try_wait: Running restores RunningAfterGroupKill,
            //    Reaped enters LeaderReapedAfterGroupKill, retries LiveMembersRemain,
            //    then transitions via RestrictedVisibility -> absent Ok(true).
            let mut st_ragk_reaped = MatrixChildState::new(Arc::clone(&clock));
            st_ragk_reaped.leader_polls.push_back((0, Ok(LeaderPollStatus::Running)));
            st_ragk_reaped
                .leader_polls
                .push_back((0, Ok(LeaderPollStatus::Reaped(ProcessExit::SUCCESS))));
            st_ragk_reaped.group_probes.push_back(Ok(GroupProbeStatus::LiveMembersRemain));
            st_ragk_reaped.group_probes.push_back(Ok(GroupProbeStatus::RestrictedVisibility));
            st_ragk_reaped.absent_probes.push_back(Ok(true));
            let mut m_ragk_reaped =
                make_managed_after_group_kill(st_ragk_reaped, Arc::clone(&clock));
            assert_eq!(m_ragk_reaped.try_wait(), Ok(None));
            let _ = clock.advance_millis(30);
            assert!(matches!(m_ragk_reaped.try_wait(), Ok(Some(_))));

            // 2. reap_after_group_kill on LeaderReapedUnkilled: execute_group_kill Err and
            //    probe_group_stopped Err branches.
            let mut st_reap_errs = MatrixChildState::new(Arc::clone(&clock));
            st_reap_errs
                .leader_polls
                .push_back((0, Ok(LeaderPollStatus::Reaped(ProcessExit::SUCCESS))));
            st_reap_errs.group_kills.push_back(Err(io::Error::other("reaped-group-kill-err")));
            st_reap_errs.group_kills.push_back(Ok(GroupKillOutcome::Signaled));
            st_reap_errs.group_probes.push_back(Err(io::Error::other("reaped-group-probe-err")));
            let mut m_reap_errs = make_managed(
                MatrixManagedChild(Arc::new(Mutex::new(st_reap_errs))),
                StreamSlots::empty(),
                Arc::clone(&clock),
                500,
            );
            assert!(matches!(m_reap_errs.try_wait(), Err(ProcessError::IoFailed(_))));
            assert!(matches!(m_reap_errs.try_wait(), Err(ProcessError::IoFailed(_))));

            // 3. FullyReaped in try_wait (finalize Err then Ok) and try_abort_active (finalize Ok).
            let mut st_full_tw = MatrixChildState::new(Arc::clone(&clock));
            st_full_tw
                .leader_polls
                .push_back((0, Ok(LeaderPollStatus::Reaped(ProcessExit::SUCCESS))));
            st_full_tw.finalize_results.push_back(Err(io::Error::other("fin-poll-err")));
            st_full_tw.finalize_results.push_back(Err(io::Error::other("fin-try-wait-err")));
            st_full_tw.finalize_results.push_back(Ok(()));
            let mut m_full_tw = make_managed(
                MatrixManagedChild(Arc::new(Mutex::new(st_full_tw))),
                StreamSlots::empty(),
                Arc::clone(&clock),
                500,
            );
            assert_eq!(m_full_tw.poll_stop_status(), ProcessStopStatus::Inconclusive);
            assert!(matches!(
                m_full_tw.lifecycle,
                ManagedLifecycle::Active(ActiveChild {
                    reap_state: ChildReapState::FullyReaped(ProcessExit::SUCCESS),
                    ..
                })
            ));
            assert!(matches!(m_full_tw.try_wait(), Err(ProcessError::IoFailed(_))));
            assert!(matches!(m_full_tw.try_wait(), Ok(Some(_))));

            let mut st_full_kill = MatrixChildState::new(Arc::clone(&clock));
            st_full_kill
                .leader_polls
                .push_back((0, Ok(LeaderPollStatus::Reaped(ProcessExit::SUCCESS))));
            st_full_kill.finalize_results.push_back(Err(io::Error::other("fin-poll-err-2")));
            st_full_kill.finalize_results.push_back(Ok(()));
            let mut m_full_kill = make_managed(
                MatrixManagedChild(Arc::new(Mutex::new(st_full_kill))),
                StreamSlots::empty(),
                Arc::clone(&clock),
                500,
            );
            assert_eq!(m_full_kill.poll_stop_status(), ProcessStopStatus::Inconclusive);
            assert_eq!(m_full_kill.kill(), Ok(()));
        }

        #[test]
        fn covers_confirm_managed_abort_and_drive_managed_to_completion_matrix() {
            use std::io;
            use std::sync::atomic::AtomicBool;
            use std::sync::{Arc, Mutex};

            use symbiote_runtime::ManualClock;

            use super::super::super::{
                LeaderPollStatus, ManagedLifecycle, StreamSlots, confirm_managed_abort,
                drive_managed_to_completion,
            };

            let clock = Arc::new(ManualClock::new());
            let mut m_inactive = make_managed(
                MatrixManagedChild(Arc::new(Mutex::new(MatrixChildState::new(Arc::clone(&clock))))),
                StreamSlots::empty(),
                Arc::clone(&clock),
                500,
            );
            m_inactive.lifecycle = ManagedLifecycle::OrphanAdopted;
            assert_eq!(confirm_managed_abort(&mut m_inactive, None), Ok(()));

            let mut st_confirm_poll = MatrixChildState::new(Arc::clone(&clock));
            st_confirm_poll.group_kills.push_back(Err(io::Error::other("eperm")));
            st_confirm_poll
                .leader_polls
                .push_back((0, Ok(LeaderPollStatus::Reaped(ProcessExit::SUCCESS))));
            let mut m_confirm_poll = make_managed(
                MatrixManagedChild(Arc::new(Mutex::new(st_confirm_poll))),
                StreamSlots::empty(),
                Arc::clone(&clock),
                500,
            );
            assert_eq!(confirm_managed_abort(&mut m_confirm_poll, None), Ok(()));

            let mut st_yield = MatrixChildState::new(Arc::clone(&clock));
            for _ in 0..10 {
                st_yield.leader_polls.push_back((0, Ok(LeaderPollStatus::Running)));
            }
            st_yield.leader_polls.push_back((0, Ok(LeaderPollStatus::ExitedUnreaped)));
            let mut m_yield = make_managed(
                MatrixManagedChild(Arc::new(Mutex::new(st_yield))),
                StreamSlots::empty(),
                Arc::clone(&clock),
                500,
            );
            assert!(matches!(drive_managed_to_completion(&mut m_yield, None), Ok(Some(_))));

            let mut st_io = MatrixChildState::new(Arc::clone(&clock));
            st_io.leader_polls.push_back((0, Err(io::Error::other("poll-io"))));
            let mut m_io = make_managed(
                MatrixManagedChild(Arc::new(Mutex::new(st_io))),
                StreamSlots::empty(),
                Arc::clone(&clock),
                500,
            );
            assert!(matches!(
                drive_managed_to_completion(&mut m_io, None),
                Err(ProcessError::IoFailed(_))
            ));

            let mut st_timeout = MatrixChildState::new(Arc::clone(&clock));
            st_timeout.leader_polls.push_back((600, Err(io::Error::other("poll-io-late"))));
            let mut m_timeout = make_managed(
                MatrixManagedChild(Arc::new(Mutex::new(st_timeout))),
                StreamSlots::empty(),
                Arc::clone(&clock),
                500,
            );
            assert!(matches!(
                drive_managed_to_completion(&mut m_timeout, None),
                Err(ProcessError::TimedOut { .. })
            ));
            assert!(matches!(
                drive_managed_to_completion(&mut m_timeout, None),
                Err(ProcessError::IoFailed(_))
            ));

            let mut m_cancel_ok = make_managed(
                MatrixManagedChild(Arc::new(Mutex::new(MatrixChildState::new(Arc::clone(&clock))))),
                StreamSlots::empty(),
                Arc::clone(&clock),
                500,
            );
            assert_eq!(
                drive_managed_to_completion(&mut m_cancel_ok, Some(&AtomicBool::new(true))),
                Ok(None)
            );

            let mut st_cancel_err = MatrixChildState::new(Arc::clone(&clock));
            for _ in 0..25 {
                st_cancel_err.group_kills.push_back(Err(io::Error::other("eperm")));
                st_cancel_err.leader_polls.push_back((0, Ok(LeaderPollStatus::Running)));
            }
            let mut m_cancel_err = make_managed(
                MatrixManagedChild(Arc::new(Mutex::new(st_cancel_err))),
                StreamSlots::empty(),
                Arc::clone(&clock),
                500,
            );
            assert!(matches!(
                drive_managed_to_completion(&mut m_cancel_err, Some(&AtomicBool::new(true))),
                Err(ProcessError::UnconfirmedTermination(_))
            ));
        }
    }
}

mod std_spawned_process {
    use super::*;

    mod spawned_process {
        use super::*;

        mod try_wait {
            use super::*;

            #[test]
            fn polls_non_blocking_until_output_is_ready() {
                let mut spawner = StdProcessRunner::new();
                let checked = sample_spec("/bin/sh", &["-c", "printf ok"], "").map(|spec| {
                    let launched = spawner.spawn(&spec);
                    assert!(launched.is_ok());
                    if let Ok(mut handle) = launched {
                        let out = poll_until_done(&mut handle, Duration::from_secs(5));
                        assert_eq!(out.as_ref().map(|o| o.stdout.as_str()), Ok("ok"));
                        assert!(handle.try_wait().is_err());
                    }
                });
                assert_eq!(checked, Some(()));
            }
        }

        mod kill {
            use super::*;

            #[test]
            fn terminates_running_child_and_is_idempotent() {
                let mut spawner = StdProcessRunner::new();
                let checked = sample_spec("/bin/sh", &["-c", "exec sleep 30"], "").map(|spec| {
                    let launched = spawner.spawn(&spec);
                    assert!(launched.is_ok());
                    if let Ok(mut handle) = launched {
                        assert_eq!(handle.kill(), Ok(()));
                        assert_eq!(handle.kill(), Ok(()));
                    }
                });
                assert_eq!(checked, Some(()));
            }
        }

        mod poll_stop_status {
            use super::*;

            #[test]
            fn reports_still_running_before_kill_and_confirmed_after_kill() {
                let mut spawner = StdProcessRunner::new();
                let checked = sample_spec("/bin/sh", &["-c", "exec sleep 30"], "").map(|spec| {
                    let launched = spawner.spawn(&spec);
                    assert!(launched.is_ok());
                    if let Ok(mut handle) = launched {
                        assert_eq!(handle.poll_stop_status(), ProcessStopStatus::StillRunning);
                        assert_eq!(handle.kill(), Ok(()));
                        assert!(handle.poll_stop_status().is_confirmed());
                    }
                });
                assert_eq!(checked, Some(()));
            }
        }

        mod poll_stop_status_after_kill_exhaustion {
            use std::io;
            use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

            use symbiote_runtime::ManualClock;

            use super::*;
            use crate::{
                ChildOutputStream, ChildStdinStream, GroupKillOutcome, GroupProbeStatus,
                LeaderPollStatus, ManagedChildPort, ProcessControlPort,
            };

            struct RestrictedProcChild {
                reaps: Arc<AtomicUsize>,
                kills: Arc<AtomicUsize>,
                descendant_alive: Arc<AtomicBool>,
                reaped: bool,
            }

            impl ManagedChildPort for RestrictedProcChild {
                fn poll_leader_state(&mut self) -> io::Result<LeaderPollStatus> {
                    if self.reaped {
                        Ok(LeaderPollStatus::Reaped(ProcessExit::Signaled))
                    } else {
                        Ok(LeaderPollStatus::ExitedUnreaped)
                    }
                }

                fn try_wait_exit(&mut self) -> io::Result<Option<ProcessExit>> {
                    self.reaps.fetch_add(1, Ordering::AcqRel);
                    self.reaped = true;
                    Ok(Some(ProcessExit::Signaled))
                }

                fn kill_process_group(&mut self) -> io::Result<GroupKillOutcome> {
                    self.kills.fetch_add(1, Ordering::AcqRel);
                    Err(io::Error::new(io::ErrorKind::PermissionDenied, "EPERM"))
                }

                fn kill_direct_child(&mut self) -> io::Result<()> {
                    Err(io::Error::new(io::ErrorKind::PermissionDenied, "EPERM"))
                }

                fn probe_group_stopped(&mut self) -> io::Result<GroupProbeStatus> {
                    Ok(GroupProbeStatus::RestrictedVisibility)
                }

                fn probe_reaped_group_absent(&mut self) -> io::Result<bool> {
                    Ok(!self.descendant_alive.load(Ordering::Acquire))
                }

                fn adopt_orphan_on_drop(&self) -> bool {
                    false
                }
            }

            struct RestrictedProcControl {
                reaps: Arc<AtomicUsize>,
                kills: Arc<AtomicUsize>,
                descendant_alive: Arc<AtomicBool>,
            }

            impl ProcessControlPort for RestrictedProcControl {
                type Child = RestrictedProcChild;

                fn spawn_child(
                    &mut self,
                    _spec: &CommandSpec,
                    _env_policy: &ChildEnvPolicy,
                ) -> io::Result<Self::Child> {
                    Ok(RestrictedProcChild {
                        reaps: Arc::clone(&self.reaps),
                        kills: Arc::clone(&self.kills),
                        descendant_alive: Arc::clone(&self.descendant_alive),
                        reaped: false,
                    })
                }

                fn start_stdin(
                    &mut self,
                    _child: &mut Self::Child,
                    _stdin: &CommandStdin,
                ) -> io::Result<Option<ChildStdinStream>> {
                    Ok(None)
                }

                fn start_stdout(
                    &mut self,
                    _child: &mut Self::Child,
                ) -> io::Result<Option<ChildOutputStream>> {
                    Ok(None)
                }

                fn start_stderr(
                    &mut self,
                    _child: &mut Self::Child,
                ) -> io::Result<Option<ChildOutputStream>> {
                    Ok(None)
                }
            }

            #[test]
            fn reaps_exited_leader_under_restricted_proc_and_confirms_once_descendants_exit() {
                let reaps = Arc::new(AtomicUsize::new(0));
                let kills = Arc::new(AtomicUsize::new(0));
                let descendant_alive = Arc::new(AtomicBool::new(true));
                let mut runner = StdProcessRunner::with_clock_and_control(
                    Arc::new(ManualClock::new()),
                    RestrictedProcControl {
                        reaps: Arc::clone(&reaps),
                        kills: Arc::clone(&kills),
                        descendant_alive: Arc::clone(&descendant_alive),
                    },
                );
                let checked = sample_spec("cli", &[], "").map(|spec| {
                    let launched = runner.spawn(&spec);
                    assert!(launched.is_ok());
                    if let Ok(mut handle) = launched {
                        assert!(handle.kill().is_err());
                        assert_eq!(kills.load(Ordering::Acquire), 1);
                        // Pre-exhaustion poll keeps leader unreaped for future kill retries.
                        assert_eq!(handle.poll_stop_status(), ProcessStopStatus::Inconclusive);
                        assert_eq!(reaps.load(Ordering::Acquire), 0);

                        // Post-exhaustion poll reaps the exited leader without extra kills,
                        // still reporting StillRunning while a descendant lives.
                        assert_eq!(
                            handle.poll_stop_status_after_kill_exhaustion(),
                            ProcessStopStatus::StillRunning
                        );
                        assert_eq!(reaps.load(Ordering::Acquire), 1);
                        assert_eq!(kills.load(Ordering::Acquire), 1);

                        // Once descendants exit (ESRCH), post-exhaustion poll confirms stop.
                        descendant_alive.store(false, Ordering::Release);
                        let confirmed = handle.poll_stop_status_after_kill_exhaustion();
                        assert!(confirmed.is_confirmed());
                        assert_eq!(kills.load(Ordering::Acquire), 1);
                    }
                });
                assert_eq!(checked, Some(()));
            }
        }

        mod adopt_orphan_on_drop {
            use super::*;

            #[test]
            fn forwards_child_orphan_adoption_preference() {
                let mut spawner = StdProcessRunner::new();
                let checked = sample_spec("/bin/sh", &["-c", "printf ok"], "").map(|spec| {
                    let launched = spawner.spawn(&spec);
                    assert!(launched.is_ok());
                    if let Ok(mut handle) = launched {
                        assert!(handle.adopt_orphan_on_drop());
                        drop(poll_until_done(&mut handle, Duration::from_secs(5)));
                    }
                });
                assert_eq!(checked, Some(()));
            }
        }
    }
}

mod threaded_process_handle {
    use std::sync::atomic::AtomicBool;
    use std::sync::mpsc;

    use crate::{ProcessFailure, ThreadedProcessHandle};

    use super::*;

    fn spawn_fast_threaded_handle() -> Option<ThreadedProcessHandle> {
        let mut fake = FakeProcessRunner::new();
        fake.push_stdout("threaded-ok");
        let mut spawner = ThreadedProcessSpawner::new(fake);
        let spec = sample_spec("cli", &[], "")?;
        spawner.spawn(&spec).ok()
    }

    #[derive(Clone)]
    struct GatedHandlelessUnconfirmedRunner {
        error: ProcessError,
        entered_tx: Option<mpsc::SyncSender<()>>,
        release_rx: Option<Arc<Mutex<Option<mpsc::Receiver<()>>>>>,
    }

    impl ProcessRunner for GatedHandlelessUnconfirmedRunner {
        fn run(&mut self, _spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
            Err(self.error.clone())
        }

        fn run_with_stop_handle(
            &mut self,
            _spec: &CommandSpec,
            _timeout: Option<CliTimeoutSecs>,
            _budget_ms: Option<u64>,
            _cancelled: Option<&AtomicBool>,
        ) -> Result<Option<ProcessOutput>, ProcessFailure> {
            if let Some(tx) = self.entered_tx.take() {
                let _ = tx.send(());
            }
            if let Some(rx_holder) = self.release_rx.take()
                && let Ok(mut guard) = rx_holder.lock()
                && let Some(rx) = guard.take()
            {
                let _ = rx.recv_timeout(Duration::from_secs(5));
            }
            Err(ProcessFailure::Unconfirmed { error: self.error.clone(), stop_handle: None })
        }
    }

    fn spawn_handleless_unconfirmed(
        error: ProcessError,
    ) -> Option<(ThreadedProcessHandle, mpsc::Receiver<()>, mpsc::SyncSender<()>)> {
        let (entered_tx, entered_rx) = mpsc::sync_channel::<()>(1);
        let (release_tx, release_rx) = mpsc::sync_channel::<()>(1);
        let runner = GatedHandlelessUnconfirmedRunner {
            error,
            entered_tx: Some(entered_tx),
            release_rx: Some(Arc::new(Mutex::new(Some(release_rx)))),
        };
        let mut spawner = ThreadedProcessSpawner::new(runner);
        let spec = sample_spec("cli", &[], "")?;
        let handle = spawner.spawn(&spec).ok()?;
        Some((handle, entered_rx, release_tx))
    }

    mod is_cancelled {
        use super::*;

        #[test]
        fn starts_false_and_turns_true_after_kill() {
            let handle = spawn_fast_threaded_handle();
            assert!(handle.is_some());
            if let Some(mut handle) = handle {
                assert!(!handle.is_cancelled());
                let deadline = Instant::now() + Duration::from_secs(5);
                while handle.kill().is_err() {
                    assert!(Instant::now() < deadline, "timed out waiting for kill");
                    thread::sleep(Duration::from_millis(1));
                }
                assert!(handle.is_cancelled());
            }
        }
    }

    mod spawned_process {
        use super::*;

        mod try_wait {
            use super::*;

            #[test]
            fn returns_output_once_and_errors_on_repoll() {
                let handle = spawn_fast_threaded_handle();
                assert!(handle.is_some());
                if let Some(mut handle) = handle {
                    let out = poll_until_done(&mut handle, Duration::from_secs(5));
                    assert_eq!(out.as_ref().map(|o| o.stdout.as_str()), Ok("threaded-ok"));
                    assert!(handle.try_wait().is_err());
                }
            }

            #[test]
            fn preserves_handleless_unconfirmed_non_unconfirmed_error_as_permanent() {
                #[derive(Clone)]
                struct SilentExitRunner;
                impl ProcessRunner for SilentExitRunner {
                    fn run(&mut self, _spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
                        Err(ProcessError::NoScriptedResponse)
                    }
                    fn run_with_stop_handle(
                        &mut self,
                        _spec: &CommandSpec,
                        _timeout: Option<CliTimeoutSecs>,
                        _budget_ms: Option<u64>,
                        _cancelled: Option<&AtomicBool>,
                    ) -> Result<Option<ProcessOutput>, ProcessFailure> {
                        Ok(None)
                    }
                }

                let timeout = CliTimeoutSecs::const_new::<3>();
                let spawned = spawn_handleless_unconfirmed(ProcessError::TimedOut { timeout });
                assert!(spawned.is_some());
                if let Some((mut handle, entered_rx, release_tx)) = spawned {
                    assert_eq!(entered_rx.recv_timeout(Duration::from_secs(5)), Ok(()));
                    assert_eq!(handle.try_wait(), Ok(None));
                    assert_eq!(release_tx.send(()), Ok(()));
                    let first = poll_until_done(&mut handle, Duration::from_secs(5));
                    assert_eq!(first, Err(ProcessError::TimedOut { timeout }));
                    assert!(matches!(
                        handle.try_wait(),
                        Err(ProcessError::UnconfirmedTermination(_))
                    ));
                    assert_eq!(handle.poll_stop_status(), ProcessStopStatus::Inconclusive);
                }

                if let Some(spec) = sample_spec("cli", &[], "") {
                    let mut silent_spawner = ThreadedProcessSpawner::new(SilentExitRunner);
                    if let Ok(mut silent) = silent_spawner.spawn(&spec) {
                        let out = poll_until_done(&mut silent, Duration::from_secs(5));
                        assert_eq!(
                            out,
                            Err(ProcessError::IoFailed(
                                "worker thread exited without output".to_owned()
                            ))
                        );
                    }
                }
            }
        }

        mod kill {
            use super::*;

            #[test]
            fn confirms_termination_once_worker_thread_exits() {
                let handle = spawn_fast_threaded_handle();
                assert!(handle.is_some());
                if let Some(mut handle) = handle {
                    let deadline = Instant::now() + Duration::from_secs(5);
                    while handle.kill().is_err() {
                        assert!(Instant::now() < deadline, "timed out waiting for kill");
                        thread::sleep(Duration::from_millis(1));
                    }
                    assert_eq!(handle.kill(), Ok(()));
                }
            }

            #[test]
            fn cancellation_never_converts_handleless_unconfirmed_into_confirmed_stopped() {
                let timeout = CliTimeoutSecs::const_new::<2>();
                let spawned = spawn_handleless_unconfirmed(ProcessError::TimedOut { timeout });
                assert!(spawned.is_some());
                if let Some((mut handle, entered_rx, release_tx)) = spawned {
                    assert_eq!(entered_rx.recv_timeout(Duration::from_secs(5)), Ok(()));
                    assert!(handle.kill().is_err());
                    assert!(handle.is_cancelled());
                    assert_eq!(release_tx.send(()), Ok(()));
                    let deadline = Instant::now() + Duration::from_secs(5);
                    while handle.poll_stop_status() == ProcessStopStatus::StillRunning {
                        assert!(Instant::now() < deadline, "timed out waiting for worker exit");
                        thread::sleep(Duration::from_millis(1));
                    }
                    assert_eq!(handle.poll_stop_status(), ProcessStopStatus::Inconclusive);
                    assert!(matches!(handle.kill(), Err(ProcessError::UnconfirmedTermination(_))));
                }
            }
        }

        mod poll_stop_status {
            use super::*;

            #[test]
            fn reports_confirmed_once_handle_completes_or_stops() {
                let handle = spawn_fast_threaded_handle();
                assert!(handle.is_some());
                if let Some(mut handle) = handle {
                    let out = poll_until_done(&mut handle, Duration::from_secs(5));
                    assert!(out.is_ok());
                    assert!(handle.poll_stop_status().is_confirmed());
                }
            }

            #[test]
            fn reports_inconclusive_after_cancelled_handleless_unconfirmed_io_failure() {
                let spawned = spawn_handleless_unconfirmed(ProcessError::IoFailed(
                    "pipe broken while child stayed alive".to_owned(),
                ));
                assert!(spawned.is_some());
                if let Some((mut handle, entered_rx, release_tx)) = spawned {
                    assert_eq!(entered_rx.recv_timeout(Duration::from_secs(5)), Ok(()));
                    assert!(handle.kill().is_err());
                    assert_eq!(release_tx.send(()), Ok(()));
                    let deadline = Instant::now() + Duration::from_secs(5);
                    while handle.poll_stop_status() == ProcessStopStatus::StillRunning {
                        assert!(Instant::now() < deadline, "timed out waiting for worker exit");
                        thread::sleep(Duration::from_millis(1));
                    }
                    assert_eq!(handle.poll_stop_status(), ProcessStopStatus::Inconclusive);
                    assert!(matches!(handle.kill(), Err(ProcessError::UnconfirmedTermination(_))));
                }
            }
        }

        mod poll_stop_status_after_kill_exhaustion {
            use crate::BoxedSpawnedProcess;

            use super::*;

            #[test]
            fn delegates_post_exhaustion_poll_to_retained_stop_handle() {
                #[derive(Clone)]
                struct ExhaustionConfirmingHandle;
                impl SpawnedProcess for ExhaustionConfirmingHandle {
                    fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
                        Ok(None)
                    }
                    fn kill(&mut self) -> Result<(), ProcessError> {
                        Err(ProcessError::IoFailed("EPERM".to_owned()))
                    }
                    fn poll_stop_status(&mut self) -> ProcessStopStatus {
                        ProcessStopStatus::Inconclusive
                    }
                    fn poll_stop_status_after_kill_exhaustion(&mut self) -> ProcessStopStatus {
                        ProcessStopStatus::ConfirmedStopped(
                            super::super::super::super::ConfirmedTermination::from_reaped_group(
                                ContainmentTier::ProcessGroupOnly,
                                SessionEscapeStatus::UnverifiedProcessGroupOnly,
                            ),
                        )
                    }
                    fn adopt_orphan_on_drop(&self) -> bool {
                        false
                    }
                }

                #[derive(Clone)]
                struct UnconfirmedWithStopHandleRunner;
                impl ProcessRunner for UnconfirmedWithStopHandleRunner {
                    fn run(&mut self, _spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
                        Err(ProcessError::UnconfirmedTermination("EPERM".to_owned()))
                    }
                    fn run_with_stop_handle(
                        &mut self,
                        _spec: &CommandSpec,
                        _timeout: Option<CliTimeoutSecs>,
                        _budget_ms: Option<u64>,
                        _cancelled: Option<&AtomicBool>,
                    ) -> Result<Option<ProcessOutput>, ProcessFailure> {
                        Err(ProcessFailure::with_unconfirmed_stop(
                            ProcessError::UnconfirmedTermination("EPERM".to_owned()),
                            BoxedSpawnedProcess::new(Box::new(ExhaustionConfirmingHandle)),
                        ))
                    }
                }

                if let Some(spec) = sample_spec("cli", &[], "") {
                    let mut spawner = ThreadedProcessSpawner::new(UnconfirmedWithStopHandleRunner);
                    if let Ok(mut handle) = spawner.spawn(&spec) {
                        let deadline = Instant::now() + Duration::from_secs(5);
                        while handle.poll_stop_status() == ProcessStopStatus::StillRunning {
                            assert!(Instant::now() < deadline, "timed out waiting for worker");
                            thread::sleep(Duration::from_millis(1));
                        }
                        assert_eq!(handle.poll_stop_status(), ProcessStopStatus::Inconclusive);
                        assert!(handle.poll_stop_status_after_kill_exhaustion().is_confirmed());
                    }
                }
            }
        }

        mod retain_resource {
            use super::*;

            #[test]
            fn returns_resource_after_worker_completion() {
                let handle = spawn_fast_threaded_handle();
                assert!(handle.is_some());
                if let Some(mut handle) = handle {
                    drop(poll_until_done(&mut handle, Duration::from_secs(5)));
                    let deadline = Instant::now() + Duration::from_secs(5);
                    while !handle.poll_stop_status().is_confirmed() {
                        assert!(Instant::now() < deadline, "timed out confirming stop");
                        thread::sleep(Duration::from_millis(1));
                    }
                    assert!(handle.retain_resource(Box::new(7u8)).is_some());
                }
            }
        }

        mod adopt_orphan_on_drop {
            use super::*;

            #[test]
            fn returns_true_while_worker_handle_is_running() {
                let handle = spawn_fast_threaded_handle();
                assert!(handle.is_some());
                if let Some(mut handle) = handle {
                    assert!(handle.adopt_orphan_on_drop());
                    drop(poll_until_done(&mut handle, Duration::from_secs(5)));
                }
            }
        }
    }
}

mod threaded_process_spawner {
    use super::*;

    mod new {
        use super::*;

        #[test]
        fn wraps_runner_with_system_clock() {
            let fake = FakeProcessRunner::new();
            let spawner = ThreadedProcessSpawner::new(fake);
            assert_eq!(spawner.runner().recorded(), []);
        }
    }

    mod with_clock {
        use super::*;

        #[test]
        fn deducts_worker_scheduling_budget_from_injected_clock() {
            let clock = Arc::new(ManualClock::new());
            let mut fake = FakeProcessRunner::new();
            fake.push_stdout("ok");
            let spawner = ThreadedProcessSpawner::with_clock(fake, Arc::clone(&clock));
            assert_eq!(spawner.clock().now(), MonotonicInstant::ZERO);
        }
    }

    mod runner {
        use super::*;

        #[test]
        fn borrows_underlying_runner() {
            let mut fake = FakeProcessRunner::new();
            fake.push_stdout("borrowed");
            let spawner = ThreadedProcessSpawner::new(fake);
            assert_eq!(spawner.runner().recorded(), []);
        }
    }

    mod runner_mut {
        use super::*;

        #[test]
        fn mutably_borrows_underlying_runner() {
            let mut spawner = ThreadedProcessSpawner::new(FakeProcessRunner::new());
            spawner.runner_mut().push_stdout("mutated");
            let checked = sample_spec("cli", &[], "").map(|spec| {
                let launched = spawner.spawn(&spec);
                assert!(launched.is_ok());
                if let Ok(mut handle) = launched {
                    let out = poll_until_done(&mut handle, Duration::from_secs(5));
                    assert_eq!(out.as_ref().map(|o| o.stdout.as_str()), Ok("mutated"));
                }
            });
            assert_eq!(checked, Some(()));
        }
    }

    mod clock {
        use super::*;

        #[test]
        fn borrows_injected_clock() {
            let clock = Arc::new(ManualClock::new());
            let _ = clock.advance_millis(42);
            let spawner =
                ThreadedProcessSpawner::with_clock(FakeProcessRunner::new(), Arc::clone(&clock));
            assert_eq!(spawner.clock().now(), MonotonicInstant::from_millis(42));
        }
    }

    mod process_spawner {
        use super::*;

        mod max_timeout {
            use super::*;

            #[test]
            fn delegates_max_timeout_to_inner_runner() {
                let spawner = ThreadedProcessSpawner::new(FakeProcessRunner::new());
                assert_eq!(spawner.max_timeout(), None);
            }
        }

        mod spawn {
            use super::*;

            #[test]
            fn spawns_worker_thread_and_returns_output() {
                let mut fake = FakeProcessRunner::new();
                fake.push_stdout("spawned");
                let mut spawner = ThreadedProcessSpawner::new(fake);
                let checked = sample_spec("cli", &[], "").map(|spec| {
                    let launched = spawner.spawn(&spec);
                    assert!(launched.is_ok());
                    if let Ok(mut handle) = launched {
                        let out = poll_until_done(&mut handle, Duration::from_secs(5));
                        assert_eq!(out.as_ref().map(|o| o.stdout.as_str()), Ok("spawned"));
                    }
                });
                assert_eq!(checked, Some(()));
            }
        }

        mod spawn_with_timeout {
            use super::*;

            #[test]
            fn spawns_worker_with_explicit_timeout() {
                let mut fake = FakeProcessRunner::new();
                fake.push_stdout("timed");
                let mut spawner = ThreadedProcessSpawner::new(fake);
                let checked = sample_spec("cli", &[], "").map(|spec| {
                    let launched =
                        spawner.spawn_with_timeout(&spec, CliTimeoutSecs::const_new::<5>());
                    assert!(launched.is_ok());
                    if let Ok(mut handle) = launched {
                        let out = poll_until_done(&mut handle, Duration::from_secs(5));
                        assert_eq!(out.as_ref().map(|o| o.stdout.as_str()), Ok("timed"));
                    }
                });
                assert_eq!(checked, Some(()));
            }
        }

        mod spawn_with_budget {
            use crate::SharedProcessRunner;

            use super::*;

            #[test]
            fn times_out_zero_budget_and_succeeds_on_positive_budget() {
                let mut fake = FakeProcessRunner::new();
                fake.push_stdout("budgeted");
                let mut spawner = ThreadedProcessSpawner::new(SharedProcessRunner::new(fake));
                let checked = sample_spec("cli", &[], "").map(|spec| {
                    let zero =
                        spawner.spawn_with_budget(&spec, CliTimeoutSecs::const_new::<5>(), 0);
                    assert!(zero.is_ok());
                    if let Ok(mut handle) = zero {
                        assert!(matches!(
                            poll_until_done(&mut handle, Duration::from_secs(5)),
                            Err(ProcessError::TimedOut { .. })
                        ));
                    }
                    let launched =
                        spawner.spawn_with_budget(&spec, CliTimeoutSecs::const_new::<5>(), 5_000);
                    assert!(launched.is_ok());
                    if let Ok(mut handle) = launched {
                        let out = poll_until_done(&mut handle, Duration::from_secs(5));
                        assert_eq!(out.as_ref().map(|o| o.stdout.as_str()), Ok("budgeted"));
                    }
                });
                assert_eq!(checked, Some(()));
            }
        }

        mod spawn_with_stop_handle {
            use crate::SharedProcessRunner;

            use super::*;

            #[test]
            fn times_out_zero_budget_and_succeeds_otherwise() {
                let mut fake = FakeProcessRunner::new();
                fake.push_stdout("stop-handle");
                let mut spawner = ThreadedProcessSpawner::new(SharedProcessRunner::new(fake));
                let checked = sample_spec("cli", &[], "").map(|spec| {
                    let zero = spawner.spawn_with_stop_handle(
                        &spec,
                        Some(CliTimeoutSecs::const_new::<5>()),
                        Some(0),
                    );
                    assert!(zero.is_ok());
                    if let Ok(mut handle) = zero {
                        assert!(matches!(
                            poll_until_done(&mut handle, Duration::from_secs(5)),
                            Err(ProcessError::TimedOut { .. })
                        ));
                    }
                    let launched = spawner.spawn_with_stop_handle(
                        &spec,
                        Some(CliTimeoutSecs::const_new::<5>()),
                        Some(5_000),
                    );
                    assert!(launched.is_ok());
                    if let Ok(mut handle) = launched {
                        let out = poll_until_done(&mut handle, Duration::from_secs(5));
                        assert_eq!(out.as_ref().map(|o| o.stdout.as_str()), Ok("stop-handle"));
                    }
                });
                assert_eq!(checked, Some(()));
            }
        }

        mod spawn_with_env_policy {
            use crate::SharedProcessRunner;

            use super::*;

            #[test]
            fn forwards_env_policy_to_inner_runner() {
                let mut fake = FakeProcessRunner::new();
                fake.push_stdout("env-ok");
                let shared = SharedProcessRunner::new(fake);
                let mut spawner = ThreadedProcessSpawner::new(shared.clone());
                let policy = ChildEnvPolicy::network_proxy_and_ca();
                let checked = sample_spec("cli", &[], "").map(|spec| {
                    let launched = spawner.spawn_with_env_policy(
                        &spec,
                        &policy,
                        Some(CliTimeoutSecs::const_new::<5>()),
                        Some(5_000),
                    );
                    assert!(launched.is_ok());
                    if let Ok(mut handle) = launched {
                        let out = poll_until_done(&mut handle, Duration::from_secs(5));
                        assert_eq!(out.as_ref().map(|o| o.stdout.as_str()), Ok("env-ok"));
                    }
                });
                assert_eq!(checked, Some(()));
                assert_eq!(
                    shared.inspect(|r| r.recorded_env_policies().to_vec()),
                    Ok(vec![policy])
                );
            }
        }
    }

    #[derive(Clone)]
    struct BarrierRunner {
        barrier: Arc<Barrier>,
        gate_rx: Arc<Mutex<Option<std::sync::mpsc::Receiver<()>>>>,
        recorded: Arc<Mutex<Vec<String>>>,
    }

    impl ProcessRunner for BarrierRunner {
        fn run(&mut self, spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
            if let Ok(mut guard) = self.recorded.lock() {
                guard.push(spec.program.as_str().to_owned());
            }
            let _ = self.barrier.wait();
            if let Ok(guard) = self.gate_rx.lock()
                && let Some(rx) = guard.as_ref()
            {
                let _ = rx.recv();
            }
            Ok(ProcessOutput::new(
                ProcessExit::SUCCESS,
                spec.stdin.as_str().to_owned(),
                String::new(),
            ))
        }
    }

    #[test]
    fn runs_two_commands_concurrently_stays_non_blocking_and_supports_kill() {
        let barrier = Arc::new(Barrier::new(2));
        let (gate_tx, gate_rx) = std::sync::mpsc::channel::<()>();
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let runner = BarrierRunner {
            barrier,
            gate_rx: Arc::new(Mutex::new(Some(gate_rx))),
            recorded: Arc::clone(&recorded),
        };

        let mut spawner = ThreadedProcessSpawner::new(runner);
        let _ = spawner.runner();
        let _ = spawner.runner_mut();

        let checked = sample_spec("cli-a", &[], "payload-a")
            .zip(sample_spec("cli-b", &[], "payload-b"))
            .map(|(spec_a, spec_b)| {
                let h1 = spawner.spawn(&spec_a);
                let h2 = spawner.spawn(&spec_b);
                assert!(h1.is_ok());
                assert!(h2.is_ok());

                if let (Ok(mut handle_a), Ok(mut handle_b)) = (h1, h2) {
                    assert!(!handle_a.is_cancelled());
                    // Both threads are still gated until we release gate_tx.
                    assert_eq!(handle_a.try_wait(), Ok(None));
                    assert_eq!(handle_b.try_wait(), Ok(None));

                    // Release the gate so both threads can complete after passing the barrier.
                    drop(gate_tx);

                    let out_a = poll_until_done(&mut handle_a, Duration::from_secs(5));
                    let out_b = poll_until_done(&mut handle_b, Duration::from_secs(5));
                    assert_eq!(out_a.as_ref().map(|o| o.stdout.as_str()), Ok("payload-a"));
                    assert_eq!(out_b.as_ref().map(|o| o.stdout.as_str()), Ok("payload-b"));
                    assert!(handle_a.try_wait().is_err());
                }

                // Verify kill marks handle cancelled and only confirms stopped once
                // the worker thread has actually exited.
                let mut single_spawner = ThreadedProcessSpawner::new(FakeProcessRunner::new());
                if let Ok(mut handle) = single_spawner.spawn(&spec_a) {
                    let deadline = Instant::now() + Duration::from_secs(5);
                    while handle.kill().is_err() {
                        assert!(
                            Instant::now() < deadline,
                            "timed out waiting for cancelled worker thread to exit"
                        );
                        thread::sleep(Duration::from_millis(1));
                    }
                    assert!(handle.is_cancelled());
                    assert!(handle.poll_stop_status().is_confirmed());
                    assert!(handle.try_wait().is_err());
                    assert!(handle.retain_resource(Box::new(42u8)).is_some());
                }
            });
        assert_eq!(checked, Some(()));
        assert_eq!(recorded.lock().map(|g| g.len()).ok(), Some(2));
    }

    #[test]
    fn advances_fake_process_runner_queue_and_records_specs_without_aliasing_clones() {
        let mut base_fake = FakeProcessRunner::new();
        base_fake.push_stdout("A");
        base_fake.push_stdout("B");
        let mut sync_clone = base_fake.clone();

        let mut spawner = ThreadedProcessSpawner::new(base_fake);
        let checked = sample_spec("cli-1", &[], "first")
            .zip(sample_spec("cli-2", &[], "second"))
            .map(|(spec_1, spec_2)| {
                if let Ok(mut handle_1) = spawner.spawn(&spec_1) {
                    assert_eq!(
                        poll_until_done(&mut handle_1, Duration::from_secs(5))
                            .as_ref()
                            .map(|o| o.stdout.as_str()),
                        Ok("A")
                    );
                }
                if let Ok(mut handle_2) = spawner.spawn(&spec_2) {
                    assert_eq!(
                        poll_until_done(&mut handle_2, Duration::from_secs(5))
                            .as_ref()
                            .map(|o| o.stdout.as_str()),
                        Ok("B")
                    );
                }
                assert_eq!(spawner.runner().remaining(), 0);
                assert_eq!(spawner.runner().recorded(), &[spec_1.clone(), spec_2.clone()]);

                // Deep-copied clone remains completely independent of the threaded spawner.
                assert_eq!(sync_clone.remaining(), 2);
                assert_eq!(sync_clone.recorded(), &[]);
                assert_eq!(sync_clone.run(&spec_1).as_ref().map(|o| o.stdout.as_str()), Ok("A"));
                assert_eq!(sync_clone.run(&spec_2).as_ref().map(|o| o.stdout.as_str()), Ok("B"));
            });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn shares_scripted_queue_and_recorded_specs_through_shared_runner() {
        let mut fake = FakeProcessRunner::new();
        fake.push_stdout("first-out");
        fake.push_stdout("second-out");
        let shared = super::super::SharedProcessRunner::new(fake);
        let mut spawner = ThreadedProcessSpawner::new(shared.clone());

        let checked = sample_spec("cli-1", &[], "a").zip(sample_spec("cli-2", &[], "b")).map(
            |(spec_1, spec_2)| {
                let h1 = spawner.spawn(&spec_1);
                let h2 = spawner.spawn(&spec_2);
                assert!(h1.is_ok());
                assert!(h2.is_ok());
                if let (Ok(mut handle_1), Ok(mut handle_2)) = (h1, h2) {
                    let out_1 = poll_until_done(&mut handle_1, Duration::from_secs(5));
                    let out_2 = poll_until_done(&mut handle_2, Duration::from_secs(5));
                    let mut stdouts = vec![
                        out_1.map_or_default(|o| o.stdout),
                        out_2.map_or_default(|o| o.stdout),
                    ];
                    stdouts.sort();
                    assert_eq!(stdouts, vec!["first-out".to_owned(), "second-out".to_owned()]);
                }
            },
        );
        assert_eq!(checked, Some(()));
        assert_eq!(shared.inspect(FakeProcessRunner::remaining), Ok(0));
        assert_eq!(shared.inspect(|runner| runner.recorded().len()), Ok(2));
    }

    #[test]
    fn returns_io_failed_when_shared_runner_lock_is_poisoned() {
        let shared = super::super::SharedProcessRunner::new(FakeProcessRunner::new());
        let poison_ref = shared.clone();
        drop(
            thread::spawn(move || {
                drop(poison_ref.inspect(|runner| {
                    assert_eq!(runner.remaining(), usize::MAX);
                }));
            })
            .join(),
        );

        let mut shared_runner = shared;
        let checked = sample_spec("cli-poison", &[], "").map(|spec| {
            assert!(matches!(
                shared_runner.inspect(FakeProcessRunner::remaining),
                Err(ProcessError::IoFailed(ref detail)) if detail.contains("poisoned")
            ));
            assert!(matches!(
                shared_runner.run(&spec),
                Err(ProcessError::IoFailed(ref detail)) if detail.contains("poisoned")
            ));
            let not_cancelled = std::sync::atomic::AtomicBool::new(false);
            assert!(matches!(
                shared_runner.run_cancellable(&spec, &not_cancelled),
                Err(ProcessError::IoFailed(ref detail)) if detail.contains("poisoned")
            ));
        });
        assert_eq!(checked, Some(()));
    }

    struct GatedSharedRunner {
        inner: FakeProcessRunner,
        gate: Option<(std::sync::mpsc::SyncSender<()>, std::sync::mpsc::Receiver<()>)>,
    }

    impl ProcessRunner for GatedSharedRunner {
        fn run(&mut self, spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
            if let Some((entered_tx, release_rx)) = self.gate.take() {
                let _ = entered_tx.send(());
                let _ = release_rx.recv();
            }
            self.inner.run(spec)
        }
    }

    #[test]
    fn cancelled_work_waiting_on_shared_mutex_never_executes_after_unlock() {
        use std::sync::mpsc;

        let mut fake = FakeProcessRunner::new();
        fake.push_stdout("blocker-response");
        fake.push_stdout("first-response");
        fake.push_stdout("second-response");
        let (entered_tx, entered_rx) = mpsc::sync_channel::<()>(1);
        let (release_tx, release_rx) = mpsc::sync_channel::<()>(1);
        let (after_pre_lock_tx, after_pre_lock_rx) = mpsc::sync_channel::<()>(1);
        let shared = super::super::SharedProcessRunner::new(GatedSharedRunner {
            inner: fake,
            gate: Some((entered_tx, release_rx)),
        });
        let mut spawner = ThreadedProcessSpawner::new(shared.clone());

        let checked = sample_spec("cli-blocker", &[], "hold")
            .zip(sample_spec("cli-cancelled", &[], "skip"))
            .zip(sample_spec("cli-live", &[], "run"))
            .map(|((blocker_spec, cancelled_spec), live_spec)| {
                let blocker_handle = spawner.spawn(&blocker_spec);
                assert!(blocker_handle.is_ok());
                assert_eq!(entered_rx.recv_timeout(Duration::from_secs(5)), Ok(()));

                // Install deterministic post-pre-lock-check signal before spawning the waiter.
                shared.set_after_pre_lock_signal(after_pre_lock_tx);
                let cancelled_handle = spawner.spawn(&cancelled_spec);
                assert!(cancelled_handle.is_ok());
                // Waiter has definitely passed the pre-lock cancellation check and is entering mutex.lock().
                assert_eq!(after_pre_lock_rx.recv_timeout(Duration::from_secs(5)), Ok(()));

                if let (Ok(mut blocker), Ok(mut cancelled)) = (blocker_handle, cancelled_handle) {
                    assert!(blocker.kill().is_err());
                    assert!(blocker.is_cancelled());
                    assert_eq!(
                        blocker.poll_stop_status(),
                        super::super::ProcessStopStatus::StillRunning
                    );
                    // Cancel the waiter while blocked on the mutex; blocker still holds lock so it stays StillRunning.
                    assert!(cancelled.kill().is_err());
                    assert!(cancelled.is_cancelled());
                    assert_eq!(
                        cancelled.poll_stop_status(),
                        super::super::ProcessStopStatus::StillRunning
                    );

                    let _ = release_tx.send(());

                    let deadline = Instant::now() + Duration::from_secs(5);
                    while !blocker.poll_stop_status().is_confirmed() {
                        assert!(Instant::now() < deadline);
                        thread::sleep(Duration::from_millis(1));
                    }
                    assert_eq!(blocker.kill(), Ok(()));

                    while !cancelled.poll_stop_status().is_confirmed() {
                        assert!(Instant::now() < deadline);
                        thread::sleep(Duration::from_millis(1));
                    }
                    assert_eq!(cancelled.kill(), Ok(()));
                } else {
                    let _ = release_tx.send(());
                }

                let live_handle = spawner.spawn(&live_spec);
                assert!(live_handle.is_ok());
                if let Ok(mut handle) = live_handle {
                    let out = poll_until_done(&mut handle, Duration::from_secs(5));
                    assert_eq!(out.as_ref().map(|o| o.stdout.as_str()), Ok("first-response"));
                }

                assert_eq!(
                    shared.inspect(|locked| {
                        (locked.inner.recorded().to_vec(), locked.inner.remaining())
                    }),
                    Ok((vec![blocker_spec, live_spec], 1))
                );
            });
        assert_eq!(checked, Some(()));
    }

    struct DropGate {
        entered_tx: std::sync::mpsc::SyncSender<()>,
        release_rx: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
    }

    impl Drop for DropGate {
        fn drop(&mut self) {
            let _ = self.entered_tx.send(());
            if let Ok(mut guard) = self.release_rx.lock()
                && let Some(rx) = guard.take()
            {
                let _ = rx.recv();
            }
        }
    }

    #[derive(Clone)]
    struct DropBlockingRunner {
        run_entered_tx: Option<std::sync::mpsc::SyncSender<()>>,
        return_output: Option<ProcessOutput>,
        _drop_gate: Option<Arc<DropGate>>,
        pending_gate: Arc<Mutex<Option<DropGate>>>,
    }

    impl ProcessRunner for DropBlockingRunner {
        fn run(&mut self, _spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
            Err(ProcessError::NoScriptedResponse)
        }

        fn prepare_threaded(&mut self, _spec: &CommandSpec) -> Self {
            let gate = self.pending_gate.lock().ok().and_then(|mut slot| slot.take()).map(Arc::new);
            Self {
                run_entered_tx: self.run_entered_tx.clone(),
                return_output: self.return_output.clone(),
                _drop_gate: gate,
                pending_gate: Arc::new(Mutex::new(None)),
            }
        }

        fn run_cancellable(
            &mut self,
            _spec: &CommandSpec,
            cancelled: &std::sync::atomic::AtomicBool,
        ) -> Result<Option<ProcessOutput>, ProcessError> {
            if let Some(tx) = self.run_entered_tx.take() {
                let _ = tx.send(());
            }
            if let Some(output) = self.return_output.clone() {
                return Ok(Some(output));
            }
            while !cancelled.load(std::sync::atomic::Ordering::Acquire) {
                thread::yield_now();
            }
            Ok(None)
        }
    }

    #[test]
    fn threaded_handle_waits_for_drop_completion_on_early_cancel_return() {
        use std::sync::mpsc;

        let checked = sample_spec("cli-drop-cancel", &[], "").map(|cancel_spec| {
            let (run_tx, run_rx) = mpsc::sync_channel::<()>(1);
            let (entered_tx, entered_rx) = mpsc::sync_channel::<()>(1);
            let (release_tx, release_rx) = mpsc::sync_channel::<()>(1);
            let runner = DropBlockingRunner {
                run_entered_tx: Some(run_tx),
                return_output: None,
                _drop_gate: None,
                pending_gate: Arc::new(Mutex::new(Some(DropGate {
                    entered_tx,
                    release_rx: Mutex::new(Some(release_rx)),
                }))),
            };
            let mut spawner = ThreadedProcessSpawner::new(runner);
            let handle = spawner.spawn(&cancel_spec);
            assert!(handle.is_ok());
            if let Ok(mut h) = handle {
                assert_eq!(run_rx.recv_timeout(Duration::from_secs(5)), Ok(()));
                assert!(h.kill().is_err());
                assert_eq!(entered_rx.recv_timeout(Duration::from_secs(5)), Ok(()));
                assert_eq!(h.poll_stop_status(), super::super::ProcessStopStatus::StillRunning);
                assert_eq!(h.try_wait(), Ok(None));
                let _ = release_tx.send(());
                let deadline = Instant::now() + Duration::from_secs(5);
                while !h.poll_stop_status().is_confirmed() {
                    assert!(Instant::now() < deadline);
                    thread::sleep(Duration::from_millis(1));
                }
                assert_eq!(h.kill(), Ok(()));
            }
        });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn threaded_handle_waits_for_drop_completion_on_normal_result() {
        use std::sync::mpsc;

        let checked = sample_spec("cli-drop-ok", &[], "").map(|ok_spec| {
            let (entered_tx, entered_rx) = mpsc::sync_channel::<()>(1);
            let (release_tx, release_rx) = mpsc::sync_channel::<()>(1);
            let expected =
                ProcessOutput::new(ProcessExit::SUCCESS, "after-drop".to_owned(), String::new());
            let runner = DropBlockingRunner {
                run_entered_tx: None,
                return_output: Some(expected.clone()),
                _drop_gate: None,
                pending_gate: Arc::new(Mutex::new(Some(DropGate {
                    entered_tx,
                    release_rx: Mutex::new(Some(release_rx)),
                }))),
            };
            let mut spawner = ThreadedProcessSpawner::new(runner);
            let handle = spawner.spawn(&ok_spec);
            assert!(handle.is_ok());
            if let Ok(mut h) = handle {
                assert_eq!(entered_rx.recv_timeout(Duration::from_secs(5)), Ok(()));
                assert_eq!(h.try_wait(), Ok(None));
                assert_eq!(h.poll_stop_status(), super::super::ProcessStopStatus::StillRunning);
                let _ = release_tx.send(());
                let result = poll_until_done(&mut h, Duration::from_secs(5));
                assert_eq!(result, Ok(expected));
            }
        });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn threaded_handle_poll_stays_nonblocking_during_tls_teardown() {
        use std::cell::RefCell;
        use std::sync::mpsc;

        thread_local! {
            static TLS_DROP_GATE: RefCell<Option<DropGate>> = const { RefCell::new(None) };
        }

        #[derive(Clone)]
        struct TlsDropBlockingRunner {
            pending_gate: Arc<Mutex<Option<DropGate>>>,
            output: ProcessOutput,
        }

        impl ProcessRunner for TlsDropBlockingRunner {
            fn run(&mut self, _spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
                if let Some(gate) = self.pending_gate.lock().ok().and_then(|mut s| s.take()) {
                    TLS_DROP_GATE.with(|slot| {
                        *slot.borrow_mut() = Some(gate);
                    });
                }
                Ok(self.output.clone())
            }
        }

        // Also cover reaper early-exit path when the worker-handle channel closes unsent.
        let (dropped_tx, closed_rx) = mpsc::sync_channel::<thread::JoinHandle<()>>(1);
        let (unused_exited_tx, unused_exited_rx) = mpsc::sync_channel::<()>(1);
        drop(dropped_tx);
        super::super::reap_joined_worker(&closed_rx, &unused_exited_tx);
        assert!(unused_exited_rx.try_recv().is_err());

        let checked = sample_spec("cli-tls-drop", &[], "").map(|spec| {
            let (entered_tx, entered_rx) = mpsc::sync_channel::<()>(1);
            let (release_tx, release_rx) = mpsc::sync_channel::<()>(1);
            let expected = ProcessOutput::new(
                ProcessExit::SUCCESS,
                "after-tls-drop".to_owned(),
                String::new(),
            );
            let runner = TlsDropBlockingRunner {
                pending_gate: Arc::new(Mutex::new(Some(DropGate {
                    entered_tx,
                    release_rx: Mutex::new(Some(release_rx)),
                }))),
                output: expected.clone(),
            };
            let mut spawner = ThreadedProcessSpawner::new(runner);
            let handle = spawner.spawn(&spec);
            assert!(handle.is_ok());
            if let Ok(mut h) = handle {
                // Wait until the worker closure has already returned and entered TLS teardown.
                assert_eq!(entered_rx.recv_timeout(Duration::from_secs(5)), Ok(()));
                // Polling from the same thread that owns release_tx MUST stay nonblocking.
                assert_eq!(h.poll_stop_status(), super::super::ProcessStopStatus::StillRunning);
                assert_eq!(h.try_wait(), Ok(None));
                assert!(h.kill().is_err());
                let _ = release_tx.send(());
                let deadline = Instant::now() + Duration::from_secs(5);
                while !h.poll_stop_status().is_confirmed() {
                    assert!(Instant::now() < deadline);
                    thread::sleep(Duration::from_millis(1));
                }
                assert_eq!(h.kill(), Ok(()));
            }
        });
        assert_eq!(checked, Some(()));
    }

    #[derive(Clone)]
    struct BudgetSpyRunner {
        prepare_delay_ms: u64,
        observed_budget_ms: Arc<std::sync::atomic::AtomicU64>,
    }

    impl ProcessRunner for BudgetSpyRunner {
        fn run(&mut self, _spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
            Err(ProcessError::NoScriptedResponse)
        }

        fn prepare_threaded(&mut self, _spec: &CommandSpec) -> Self {
            if self.prepare_delay_ms > 0 {
                thread::sleep(Duration::from_millis(self.prepare_delay_ms));
            }
            self.clone()
        }

        fn run_with_budget(
            &mut self,
            _spec: &CommandSpec,
            _timeout: CliTimeoutSecs,
            budget_ms: u64,
        ) -> Result<ProcessOutput, ProcessError> {
            self.observed_budget_ms.store(budget_ms, std::sync::atomic::Ordering::Release);
            Ok(ProcessOutput::new(ProcessExit::SUCCESS, "ok".to_owned(), String::new()))
        }

        fn run_cancellable_with_budget(
            &mut self,
            spec: &CommandSpec,
            timeout: CliTimeoutSecs,
            budget_ms: u64,
            _cancelled: &std::sync::atomic::AtomicBool,
        ) -> Result<Option<ProcessOutput>, ProcessError> {
            self.run_with_budget(spec, timeout, budget_ms).map(Some)
        }
    }

    #[test]
    fn threaded_spawner_and_mutex_deduct_setup_and_lock_wait_from_budget() {
        use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

        let checked = sample_spec("cli-budget", &[], "").map(|spec| {
            let limit = CliTimeoutSecs::const_new::<5>();

            // Case 1: Setup delay exhausts budget -> TimedOut without running.
            let observed_expired = Arc::new(AtomicU64::new(u64::MAX));
            let mut spawner_expired = ThreadedProcessSpawner::new(BudgetSpyRunner {
                prepare_delay_ms: 35,
                observed_budget_ms: Arc::clone(&observed_expired),
            });
            let handle = spawner_expired.spawn_with_budget(&spec, limit, 15);
            assert!(handle.is_ok());
            if let Ok(mut h) = handle {
                assert_eq!(
                    poll_until_done(&mut h, Duration::from_secs(5)),
                    Err(ProcessError::TimedOut { timeout: limit })
                );
            }
            assert_eq!(observed_expired.load(Ordering::Acquire), u64::MAX);

            // Case 2: Setup delay consumes part of budget -> inner sees reduced budget.
            let observed_reduced = Arc::new(AtomicU64::new(u64::MAX));
            let mut spawner_reduced = ThreadedProcessSpawner::new(BudgetSpyRunner {
                prepare_delay_ms: 35,
                observed_budget_ms: Arc::clone(&observed_reduced),
            });
            let handle2 = spawner_reduced.spawn_with_budget(&spec, limit, 500);
            assert!(handle2.is_ok());
            if let Ok(mut h) = handle2 {
                assert!(poll_until_done(&mut h, Duration::from_secs(5)).is_ok());
            }
            let seen = observed_reduced.load(Ordering::Acquire);
            assert!(seen > 0 && seen <= 475, "expected deducted budget, got {seen}");

            // Case 3: Mutex wait consumes budget deterministically via injected ManualClock.
            let observed_mutex = Arc::new(AtomicU64::new(u64::MAX));
            let clock = Arc::new(ManualClock::new());
            let shared = super::super::SharedProcessRunner::with_clock(
                BudgetSpyRunner {
                    prepare_delay_ms: 0,
                    observed_budget_ms: Arc::clone(&observed_mutex),
                },
                Arc::clone(&clock),
            );
            assert_eq!(shared.clock().now(), symbiote_runtime::MonotonicInstant::ZERO);
            let mut waiter = shared.clone();

            let hold_until_anchored =
                |runner: super::super::SharedProcessRunner<BudgetSpyRunner, Arc<ManualClock>>,
                 clk: Arc<ManualClock>,
                 advance_ms: u64| {
                    let (locked_tx, locked_rx) = std::sync::mpsc::sync_channel::<()>(1);
                    let (anchored_tx, anchored_rx) = std::sync::mpsc::sync_channel::<()>(1);
                    runner.set_after_pre_lock_signal(anchored_tx);
                    let handle = thread::spawn(move || {
                        drop(runner.inspect(|_| {
                            let _ = locked_tx.send(());
                            assert_eq!(anchored_rx.recv_timeout(Duration::from_secs(5)), Ok(()));
                            let _ = clk.advance_millis(advance_ms);
                        }));
                    });
                    assert_eq!(locked_rx.recv_timeout(Duration::from_secs(5)), Ok(()));
                    handle
                };

            let holder = hold_until_anchored(shared.clone(), Arc::clone(&clock), 60);
            assert_eq!(
                waiter.run_with_budget(&spec, limit, 15),
                Err(ProcessError::TimedOut { timeout: limit })
            );
            assert_eq!(observed_mutex.load(Ordering::Acquire), u64::MAX);
            drop(holder.join());

            let holder2 = hold_until_anchored(shared.clone(), Arc::clone(&clock), 60);
            let cancel = AtomicBool::new(false);
            assert_eq!(
                waiter.run_cancellable_with_budget(&spec, limit, 15, &cancel),
                Err(ProcessError::TimedOut { timeout: limit })
            );
            assert_eq!(observed_mutex.load(Ordering::Acquire), u64::MAX);
            drop(holder2.join());

            // Uncontended call succeeds with full remaining budget.
            assert!(waiter.run_with_budget(&spec, limit, 200).is_ok());
            assert_eq!(observed_mutex.load(Ordering::Acquire), 200);
            assert!(waiter.run_cancellable_with_budget(&spec, limit, 200, &cancel).is_ok());
            assert_eq!(observed_mutex.load(Ordering::Acquire), 200);
        });
        assert_eq!(checked, Some(()));
    }

    #[derive(Clone)]
    struct CeilingBudgetSpyRunner {
        ceiling: Option<CliTimeoutSecs>,
        observed_budget_ms: Arc<std::sync::atomic::AtomicU64>,
    }

    impl ProcessRunner for CeilingBudgetSpyRunner {
        fn max_timeout(&self) -> Option<CliTimeoutSecs> {
            self.ceiling
        }

        fn run(&mut self, _spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
            Err(ProcessError::NoScriptedResponse)
        }

        fn run_with_budget(
            &mut self,
            _spec: &CommandSpec,
            _timeout: CliTimeoutSecs,
            budget_ms: u64,
        ) -> Result<ProcessOutput, ProcessError> {
            self.observed_budget_ms.store(budget_ms, std::sync::atomic::Ordering::Release);
            Ok(ProcessOutput::new(ProcessExit::SUCCESS, "ok".to_owned(), String::new()))
        }

        fn run_cancellable_with_budget(
            &mut self,
            spec: &CommandSpec,
            timeout: CliTimeoutSecs,
            budget_ms: u64,
            _cancelled: &std::sync::atomic::AtomicBool,
        ) -> Result<Option<ProcessOutput>, ProcessError> {
            self.run_with_budget(spec, timeout, budget_ms).map(Some)
        }
    }

    #[test]
    fn shortest_cli_limit_and_timeout_only_threaded_spawn_deduct_setup() {
        use std::sync::atomic::{AtomicU64, Ordering};

        let t1 = CliTimeoutSecs::const_new::<1>();
        let t2 = CliTimeoutSecs::const_new::<2>();
        let t5 = CliTimeoutSecs::const_new::<5>();
        assert_eq!(super::super::shortest_cli_limit(None, None, None), None);
        assert_eq!(super::super::shortest_cli_limit(Some(t5), None, None), Some((t5, 5_000)));
        assert_eq!(super::super::shortest_cli_limit(None, Some(t2), None), Some((t2, 2_000)));
        assert_eq!(super::super::shortest_cli_limit(Some(t5), Some(t2), None), Some((t2, 2_000)));
        assert_eq!(super::super::shortest_cli_limit(Some(t2), Some(t5), None), Some((t2, 2_000)));
        assert_eq!(
            super::super::shortest_cli_limit(Some(t2), None, Some(10_000)),
            Some((t2, 2_000))
        );
        assert_eq!(super::super::shortest_cli_limit(Some(t2), None, Some(500)), Some((t2, 500)));
        assert_eq!(
            super::super::shortest_cli_limit(None, None, Some(250)),
            Some((CliTimeoutSecs::DEFAULT, 250))
        );

        let checked = sample_spec("cli-timeout-anchor", &[], "").map(|spec| {
            let seen_timeout_only = Arc::new(AtomicU64::new(u64::MAX));
            let mut spawner = ThreadedProcessSpawner::new(BudgetSpyRunner {
                prepare_delay_ms: 40,
                observed_budget_ms: Arc::clone(&seen_timeout_only),
            });
            let h1 = spawner.spawn_with_timeout(&spec, t1);
            assert!(h1.is_ok());
            if let Ok(mut h) = h1 {
                assert!(poll_until_done(&mut h, Duration::from_secs(5)).is_ok());
            }
            let got1 = seen_timeout_only.load(Ordering::Acquire);
            assert!(got1 > 0 && got1 <= 975, "expected deducted timeout-only budget, got {got1}");

            let seen_clamped = Arc::new(AtomicU64::new(u64::MAX));
            let mut spawner2 = ThreadedProcessSpawner::new(BudgetSpyRunner {
                prepare_delay_ms: 40,
                observed_budget_ms: Arc::clone(&seen_clamped),
            });
            let h2 = spawner2.spawn_with_budget(&spec, t1, 10_000);
            assert!(h2.is_ok());
            if let Ok(mut h) = h2 {
                assert!(poll_until_done(&mut h, Duration::from_secs(5)).is_ok());
            }
            let got2 = seen_clamped.load(Ordering::Acquire);
            assert!(got2 > 0 && got2 <= 975, "expected clamped budget, got {got2}");

            let seen_stop_budget = Arc::new(AtomicU64::new(u64::MAX));
            let mut spawner3 = ThreadedProcessSpawner::new(BudgetSpyRunner {
                prepare_delay_ms: 40,
                observed_budget_ms: Arc::clone(&seen_stop_budget),
            });
            let h3 = spawner3.spawn_with_stop_handle(&spec, None, Some(250));
            assert!(h3.is_ok());
            if let Ok(mut h) = h3 {
                assert!(poll_until_done(&mut h, Duration::from_secs(5)).is_ok());
            }
            let got3 = seen_stop_budget.load(Ordering::Acquire);
            assert!(got3 > 0 && got3 <= 225, "expected stop-handle budget, got {got3}");
        });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn timeout_only_mutex_wait_deducts_and_expires_budget() {
        use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

        let t1 = CliTimeoutSecs::const_new::<1>();
        let t2 = CliTimeoutSecs::const_new::<2>();
        let checked = sample_spec("cli-mutex-timeout-anchor", &[], "").map(|spec| {
            let seen_mutex = Arc::new(AtomicU64::new(u64::MAX));
            let clock = Arc::new(ManualClock::new());
            let mut shared = super::super::SharedProcessRunner::with_clock(
                CeilingBudgetSpyRunner {
                    ceiling: Some(t1),
                    observed_budget_ms: Arc::clone(&seen_mutex),
                },
                Arc::clone(&clock),
            );
            let hold_and_advance = |runner: super::super::SharedProcessRunner<
                CeilingBudgetSpyRunner,
                Arc<ManualClock>,
            >,
                                    clk: Arc<ManualClock>,
                                    advance_ms: u64| {
                let (locked_tx, locked_rx) = std::sync::mpsc::sync_channel::<()>(1);
                let (anchored_tx, anchored_rx) = std::sync::mpsc::sync_channel::<()>(1);
                runner.set_after_pre_lock_signal(anchored_tx);
                let handle = thread::spawn(move || {
                    drop(runner.inspect(|_| {
                        let _ = locked_tx.send(());
                        assert_eq!(anchored_rx.recv_timeout(Duration::from_secs(5)), Ok(()));
                        let _ = clk.advance_millis(advance_ms);
                    }));
                });
                assert_eq!(locked_rx.recv_timeout(Duration::from_secs(5)), Ok(()));
                handle
            };

            let holder = hold_and_advance(shared.clone(), Arc::clone(&clock), 45);
            assert!(shared.run(&spec).is_ok());
            drop(holder.join());
            assert_eq!(seen_mutex.load(Ordering::Acquire), 955);

            seen_mutex.store(u64::MAX, Ordering::Release);
            let holder2 = hold_and_advance(shared.clone(), Arc::clone(&clock), 45);
            let cancel = AtomicBool::new(false);
            assert!(shared.run_cancellable_with_timeout(&spec, t2, &cancel).is_ok());
            drop(holder2.join());
            assert_eq!(seen_mutex.load(Ordering::Acquire), 955);

            seen_mutex.store(u64::MAX, Ordering::Release);
            let holder3 = hold_and_advance(shared.clone(), Arc::clone(&clock), 1_000);
            assert_eq!(
                shared.run_with_timeout(&spec, t1),
                Err(ProcessError::TimedOut { timeout: t1 })
            );
            drop(holder3.join());
            assert_eq!(seen_mutex.load(Ordering::Acquire), u64::MAX);
        });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn std_process_runner_anchors_deadline_before_spawn() {
        use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

        #[derive(Clone)]
        struct SteppingClock {
            now_ms: Arc<AtomicU64>,
            reads: Arc<AtomicUsize>,
        }

        impl ClockPort for SteppingClock {
            fn now(&self) -> MonotonicInstant {
                let _ = self.reads.fetch_add(1, Ordering::AcqRel);
                let prev = self.now_ms.fetch_add(250, Ordering::AcqRel);
                MonotonicInstant::from_millis(prev)
            }

            fn sleep(&self, _duration: Duration) {}
        }

        let checked = sample_spec("/bin/sh", &["-c", "sleep 5"], "")
            .zip(sample_spec("/nonexistent/symbiote-anchor-before-spawn-probe", &[], ""))
            .map(|(spec, missing_spec)| {
                // 1. Failing spawn MUST still read the clock once before command.spawn() fails;
                //    moving the anchor after spawn leaves reads == 0 and fails this assertion.
                let fail_reads = Arc::new(AtomicUsize::new(0));
                let fail_clock = SteppingClock {
                    now_ms: Arc::new(AtomicU64::new(100)),
                    reads: Arc::clone(&fail_reads),
                };
                let mut fail_runner = StdProcessRunner::with_clock(fail_clock);
                assert!(matches!(
                    fail_runner.spawn_with_budget(
                        &missing_spec,
                        CliTimeoutSecs::const_new::<2>(),
                        200
                    ),
                    Err(ProcessError::SpawnFailed { .. })
                ));
                assert_eq!(fail_reads.load(Ordering::Acquire), 1);

                // 2. Successful spawn anchors at 100 (+200 = 300) so post-spawn try_wait (350) times out.
                let ok_reads = Arc::new(AtomicUsize::new(0));
                let clock = SteppingClock {
                    now_ms: Arc::new(AtomicU64::new(100)),
                    reads: Arc::clone(&ok_reads),
                };
                let mut runner = StdProcessRunner::with_clock(clock);
                let handle = runner.spawn_with_budget(&spec, CliTimeoutSecs::const_new::<2>(), 200);
                assert!(handle.is_ok());
                assert_eq!(ok_reads.load(Ordering::Acquire), 1);
                if let Ok(mut h) = handle {
                    assert_eq!(
                        h.try_wait(),
                        Err(ProcessError::TimedOut { timeout: CliTimeoutSecs::const_new::<2>() })
                    );
                }
            });
        assert_eq!(checked, Some(()));
    }

    /// Stops at once, and its status also gives the output.
    struct StoppedWithOutput;

    impl SpawnedProcess for StoppedWithOutput {
        fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
            Ok(None)
        }

        fn kill(&mut self) -> Result<(), ProcessError> {
            Ok(())
        }

        fn poll_stop_status(&mut self) -> ProcessStopStatus {
            ProcessStopStatus::ConfirmedWithOutput {
                output: ProcessOutput::new(ProcessExit::SUCCESS, "out", ""),
                termination: ConfirmedTermination::from_reaped_group(
                    ContainmentTier::ProcessGroupOnly,
                    SessionEscapeStatus::UnverifiedProcessGroupOnly,
                ),
            }
        }
    }

    #[derive(Clone)]
    struct LeavesStoppedWithOutput;

    impl ProcessRunner for LeavesStoppedWithOutput {
        fn run(&mut self, _spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
            Err(ProcessError::NoScriptedResponse)
        }

        fn run_with_stop_handle(
            &mut self,
            _spec: &CommandSpec,
            _timeout: Option<CliTimeoutSecs>,
            _budget_ms: Option<u64>,
            _cancelled: Option<&std::sync::atomic::AtomicBool>,
        ) -> Result<Option<ProcessOutput>, crate::ProcessFailure> {
            Err(crate::ProcessFailure::with_unconfirmed_stop(
                ProcessError::UnconfirmedTermination("may still run".to_owned()),
                crate::BoxedSpawnedProcess::new(Box::new(StoppedWithOutput)),
            ))
        }
    }

    #[test]
    fn stop_that_comes_with_an_output_is_confirmed_by_the_threaded_handle() {
        let asks: [fn(&mut crate::ThreadedProcessHandle) -> bool; 3] = [
            |handle| handle.kill().is_ok() && handle.poll_stop_status().is_confirmed(),
            |handle| handle.poll_stop_status().is_confirmed(),
            |handle| handle.poll_stop_status_after_kill_exhaustion().is_confirmed(),
        ];
        for ask in asks {
            let checked = sample_spec("cli", &[], "").and_then(|spec| {
                let mut spawner = ThreadedProcessSpawner::new(LeavesStoppedWithOutput);
                let mut handle = spawner.spawn(&spec).ok()?;
                let ended = poll_until_done(&mut handle, Duration::from_secs(10));
                assert!(matches!(ended, Err(ProcessError::UnconfirmedTermination(_))));
                Some(ask(&mut handle))
            });
            assert_eq!(checked, Some(true));
        }
    }

    /// Return the handle of a run whose thread has ended.
    fn handle_after_the_end<R: ProcessRunner + Clone + Send + 'static>(
        runner: R,
    ) -> Option<crate::ThreadedProcessHandle> {
        let spec = sample_spec("cli", &[], "")?;
        let (ended_tx, ended_rx) = std::sync::mpsc::sync_channel(1);
        let handle = ThreadedProcessSpawner::new(runner)
            .spawn_with_join_signal(&spec, None, None, None, ended_tx)
            .ok()?;
        ended_rx.recv_timeout(Duration::from_secs(10)).ok()?;
        Some(handle)
    }

    #[test]
    fn output_of_a_confirmed_stop_is_given_once_after_a_kill() {
        let checked = handle_after_the_end(LeavesStoppedWithOutput).and_then(|mut handle| {
            assert_eq!(handle.kill(), Ok(()));
            let output = handle.poll_stop_status().into_output()?;
            assert_eq!(output.stdout, "out");
            assert!(matches!(handle.poll_stop_status(), ProcessStopStatus::ConfirmedStopped(_)));
            handle.try_wait().err()
        });
        assert_eq!(
            checked,
            Some(ProcessError::IoFailed("process handle already completed".to_owned()))
        );
    }

    #[test]
    fn error_of_a_finished_run_stays_for_the_poll_after_a_kill() {
        let checked = handle_after_the_end(FakeProcessRunner::new()).and_then(|mut handle| {
            assert_eq!(handle.kill(), Ok(()));
            assert!(matches!(handle.poll_stop_status(), ProcessStopStatus::ConfirmedStopped(_)));
            handle.try_wait().err()
        });
        assert_eq!(checked, Some(ProcessError::NoScriptedResponse));
    }

    mod run_resource {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{Barrier, Weak, mpsc};

        use super::*;
        use crate::ThreadedProcessHandle;

        /// Says that it still runs, until the test lets it stop.
        struct StopsWhenToldTo(Arc<AtomicBool>);

        impl SpawnedProcess for StopsWhenToldTo {
            fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
                Ok(None)
            }

            fn kill(&mut self) -> Result<(), ProcessError> {
                Err(ProcessError::IoFailed("EPERM".to_owned()))
            }

            fn poll_stop_status(&mut self) -> ProcessStopStatus {
                if self.0.load(Ordering::Acquire) {
                    StoppedWithOutput.poll_stop_status()
                } else {
                    ProcessStopStatus::StillRunning
                }
            }
        }

        /// Waits for `go`, and then ends without a confirmed stop.
        #[derive(Clone)]
        struct EndsUnconfirmed {
            go: Arc<Barrier>,
            stopped: Option<Arc<AtomicBool>>,
        }

        impl ProcessRunner for EndsUnconfirmed {
            fn run(&mut self, _spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
                Err(ProcessError::NoScriptedResponse)
            }

            fn run_with_stop_handle(
                &mut self,
                _spec: &CommandSpec,
                _timeout: Option<CliTimeoutSecs>,
                _budget_ms: Option<u64>,
                _cancelled: Option<&AtomicBool>,
            ) -> Result<Option<ProcessOutput>, crate::ProcessFailure> {
                let _ = self.go.wait();
                let Some(stopped) = self.stopped.clone() else {
                    std::panic::resume_unwind(Box::new("planted runner panic"));
                };
                let _ = self.go.wait();
                Err(crate::ProcessFailure::with_unconfirmed_stop(
                    ProcessError::UnconfirmedTermination("may still run".to_owned()),
                    crate::BoxedSpawnedProcess::new(Box::new(StopsWhenToldTo(stopped))),
                ))
            }
        }

        /// A run that has started, and the resource that it holds.
        struct Started {
            handle: ThreadedProcessHandle,
            /// Reaches the resource as long as anyone holds it.
            resource: Weak<()>,
            go: Arc<Barrier>,
            ended: mpsc::Receiver<()>,
        }

        fn run_with_resource(stopped: Option<Arc<AtomicBool>>) -> Option<Started> {
            let spec = sample_spec("cli", &[], "")?;
            let go = Arc::new(Barrier::new(2));
            let (ended_tx, ended) = mpsc::sync_channel(1);
            let runner = EndsUnconfirmed { go: Arc::clone(&go), stopped };
            let mut handle = ThreadedProcessSpawner::new(runner)
                .spawn_with_join_signal(&spec, None, None, None, ended_tx)
                .ok()?;
            let resource = Arc::new(());
            let seen = Arc::downgrade(&resource);
            assert!(handle.retain_resource(Box::new(resource)).is_none());
            let _ = go.wait();
            Some(Started { handle, resource: seen, go, ended })
        }

        #[test]
        fn second_resource_of_a_run_comes_back() {
            let checked = run_with_resource(None)
                .and_then(|mut run| run.handle.retain_resource(Box::new(())));
            assert!(checked.is_some());
        }

        #[test]
        fn resource_stays_until_the_stop_of_its_run_is_confirmed() {
            let stopped = Arc::new(AtomicBool::new(false));
            let checked = run_with_resource(Some(Arc::clone(&stopped))).and_then(|run| {
                let Started { mut handle, resource, go, ended } = run;
                let _ = go.wait();
                ended.recv_timeout(Duration::from_secs(10)).ok()?;
                assert!(resource.upgrade().is_some());
                assert!(matches!(handle.try_wait(), Err(ProcessError::UnconfirmedTermination(_))));
                assert_eq!(handle.poll_stop_status(), ProcessStopStatus::StillRunning);
                assert!(resource.upgrade().is_some());
                stopped.store(true, Ordering::Release);
                assert!(handle.poll_stop_status().is_confirmed());
                assert!(resource.upgrade().is_none());
                handle.retain_resource(Box::new(()))
            });
            assert!(checked.is_some());
        }

        #[test]
        fn resource_of_a_run_that_panicked_stays_as_long_as_its_handle() {
            let checked = run_with_resource(None).and_then(|run| {
                let Started { mut handle, resource, ended, .. } = run;
                ended.recv_timeout(Duration::from_secs(10)).ok()?;
                assert_eq!(handle.try_wait(), Err(ProcessError::RunnerPanicked));
                assert!(handle.kill().is_err());
                assert!(resource.upgrade().is_some());
                drop(handle);
                Some(resource.upgrade().is_none())
            });
            assert_eq!(checked, Some(true));
        }

        #[test]
        fn resource_stays_for_a_run_that_outlives_its_handle() {
            let checked = run_with_resource(Some(Arc::default())).and_then(|run| {
                let Started { handle, resource, go, ended } = run;
                drop(handle);
                assert!(resource.upgrade().is_some());
                let _ = go.wait();
                ended.recv_timeout(Duration::from_secs(10)).ok()?;
                Some(resource.upgrade().is_none())
            });
            assert_eq!(checked, Some(true));
        }
    }

    #[test]
    fn threaded_handle_preserves_unconfirmed_stop_from_runner() {
        use std::sync::atomic::{AtomicU8, Ordering};

        struct FlippingStopHandle(Arc<AtomicU8>);

        impl SpawnedProcess for FlippingStopHandle {
            fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
                Ok(None)
            }

            fn kill(&mut self) -> Result<(), ProcessError> {
                if self.0.load(Ordering::Acquire) >= 2 {
                    Ok(())
                } else {
                    Err(ProcessError::IoFailed("EPERM".to_owned()))
                }
            }

            fn poll_stop_status(&mut self) -> super::super::ProcessStopStatus {
                match self.0.load(Ordering::Acquire) {
                    0 => super::super::ProcessStopStatus::StillRunning,
                    1 => super::super::ProcessStopStatus::Inconclusive,
                    _ => super::super::ProcessStopStatus::ConfirmedStopped(
                        super::super::ConfirmedTermination::from_reaped_group(
                            ContainmentTier::ProcessGroupOnly,
                            SessionEscapeStatus::UnverifiedProcessGroupOnly,
                        ),
                    ),
                }
            }
        }

        #[derive(Clone)]
        struct UnconfirmedRunner {
            state: Arc<AtomicU8>,
        }

        impl ProcessRunner for UnconfirmedRunner {
            fn run(&mut self, _spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
                Err(ProcessError::UnconfirmedTermination("EPERM".to_owned()))
            }

            fn run_with_stop_handle(
                &mut self,
                _spec: &CommandSpec,
                _timeout: Option<CliTimeoutSecs>,
                _budget_ms: Option<u64>,
                _cancelled: Option<&std::sync::atomic::AtomicBool>,
            ) -> Result<Option<ProcessOutput>, super::super::ProcessFailure> {
                Err(super::super::ProcessFailure::with_unconfirmed_stop(
                    ProcessError::UnconfirmedTermination("EPERM".to_owned()),
                    super::super::BoxedSpawnedProcess::new(Box::new(FlippingStopHandle(
                        Arc::clone(&self.state),
                    ))),
                ))
            }
        }

        let checked = sample_spec("cli-unconfirmed", &[], "").map(|spec| {
            let state = Arc::new(AtomicU8::new(0));
            let runner = UnconfirmedRunner { state: Arc::clone(&state) };
            let mut spawner = ThreadedProcessSpawner::new(runner);
            let handle = spawner.spawn(&spec);
            assert!(handle.is_ok());
            if let Ok(mut h) = handle {
                let deadline = Instant::now() + Duration::from_secs(5);
                let err = loop {
                    match h.try_wait() {
                        Ok(None) => {
                            assert!(Instant::now() < deadline);
                            thread::sleep(Duration::from_millis(1));
                        }
                        other => break other,
                    }
                };
                assert!(matches!(err, Err(ProcessError::UnconfirmedTermination(_))));
                // Subsequent try_wait still reports UnconfirmedTermination, not completed.
                assert!(matches!(h.try_wait(), Err(ProcessError::UnconfirmedTermination(_))));
                assert!(h.kill().is_err());
                assert_eq!(h.poll_stop_status(), super::super::ProcessStopStatus::StillRunning);
                state.store(1, Ordering::Release);
                assert_eq!(h.poll_stop_status(), super::super::ProcessStopStatus::Inconclusive);
                state.store(2, Ordering::Release);
                assert_eq!(
                    h.poll_stop_status(),
                    super::super::ProcessStopStatus::ConfirmedStopped(
                        super::super::ConfirmedTermination::from_reaped_group(
                            ContainmentTier::ProcessGroupOnly,
                            SessionEscapeStatus::UnverifiedProcessGroupOnly,
                        )
                    )
                );
                assert_eq!(h.kill(), Ok(()));
            }
        });
        assert_eq!(checked, Some(()));
    }

    struct TaggedStopHandle {
        stopped: Arc<std::sync::atomic::AtomicBool>,
        kill_count: Arc<std::sync::atomic::AtomicU8>,
    }

    impl SpawnedProcess for TaggedStopHandle {
        fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
            Ok(None)
        }

        fn kill(&mut self) -> Result<(), ProcessError> {
            let _ = self.kill_count.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
            if self.stopped.load(std::sync::atomic::Ordering::Acquire) {
                Ok(())
            } else {
                Err(ProcessError::IoFailed("EPERM".to_owned()))
            }
        }

        fn poll_stop_status(&mut self) -> super::super::ProcessStopStatus {
            if self.stopped.load(std::sync::atomic::Ordering::Acquire) {
                super::super::ProcessStopStatus::ConfirmedStopped(
                    super::super::ConfirmedTermination::from_reaped_group(
                        ContainmentTier::ProcessGroupOnly,
                        SessionEscapeStatus::UnverifiedProcessGroupOnly,
                    ),
                )
            } else {
                super::super::ProcessStopStatus::StillRunning
            }
        }
    }

    struct PairUnconfirmedRunner {
        stopped_a: Arc<std::sync::atomic::AtomicBool>,
        stopped_b: Arc<std::sync::atomic::AtomicBool>,
        kills_a: Arc<std::sync::atomic::AtomicU8>,
        kills_b: Arc<std::sync::atomic::AtomicU8>,
        a_done_tx: Option<std::sync::mpsc::SyncSender<()>>,
        b_done_tx: Option<std::sync::mpsc::SyncSender<()>>,
    }

    impl ProcessRunner for PairUnconfirmedRunner {
        fn run(&mut self, _spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
            Err(ProcessError::UnconfirmedTermination("pair".to_owned()))
        }

        fn run_with_stop_handle(
            &mut self,
            spec: &CommandSpec,
            _timeout: Option<CliTimeoutSecs>,
            _budget_ms: Option<u64>,
            _cancelled: Option<&std::sync::atomic::AtomicBool>,
        ) -> Result<Option<ProcessOutput>, super::super::ProcessFailure> {
            let is_a = spec.program.as_str() == "job-a";
            let (stopped, kill_count, tx, msg) = if is_a {
                (&self.stopped_a, &self.kills_a, self.a_done_tx.take(), "job-a stuck")
            } else {
                (&self.stopped_b, &self.kills_b, self.b_done_tx.take(), "job-b stuck")
            };
            if let Some(done_tx) = tx {
                let _ = done_tx.send(());
            }
            Err(super::super::ProcessFailure::with_unconfirmed_stop(
                ProcessError::UnconfirmedTermination(msg.to_owned()),
                super::super::BoxedSpawnedProcess::new(Box::new(TaggedStopHandle {
                    stopped: Arc::clone(stopped),
                    kill_count: Arc::clone(kill_count),
                })),
            ))
        }
    }

    #[test]
    fn shared_runner_never_swaps_unconfirmed_stop_handles_across_concurrent_jobs() {
        use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
        use std::sync::mpsc;

        let checked = sample_spec("job-a", &[], "").zip(sample_spec("job-b", &[], "")).map(
            |(spec_a, spec_b)| {
                let stopped_a = Arc::new(AtomicBool::new(false));
                let stopped_b = Arc::new(AtomicBool::new(false));
                let kills_a = Arc::new(AtomicU8::new(0));
                let kills_b = Arc::new(AtomicU8::new(0));
                let (a_done_tx, a_done_rx) = mpsc::sync_channel::<()>(1);
                let (b_done_tx, b_done_rx) = mpsc::sync_channel::<()>(1);
                let shared = super::super::SharedProcessRunner::new(PairUnconfirmedRunner {
                    stopped_a: Arc::clone(&stopped_a),
                    stopped_b: Arc::clone(&stopped_b),
                    kills_a: Arc::clone(&kills_a),
                    kills_b: Arc::clone(&kills_b),
                    a_done_tx: Some(a_done_tx),
                    b_done_tx: Some(b_done_tx),
                });
                let mut spawner = ThreadedProcessSpawner::new(shared);
                let handle_a = spawner.spawn(&spec_a);
                assert!(handle_a.is_ok());
                assert_eq!(a_done_rx.recv_timeout(Duration::from_secs(5)), Ok(()));
                let handle_b = spawner.spawn(&spec_b);
                assert!(handle_b.is_ok());
                assert_eq!(b_done_rx.recv_timeout(Duration::from_secs(5)), Ok(()));

                if let (Ok(mut a), Ok(mut b)) = (handle_a, handle_b) {
                    let deadline = Instant::now() + Duration::from_secs(5);
                    let err_b = loop {
                        match b.try_wait() {
                            Ok(None) => {
                                assert!(Instant::now() < deadline);
                                thread::sleep(Duration::from_millis(1));
                            }
                            other => break other,
                        }
                    };
                    let err_a = loop {
                        match a.try_wait() {
                            Ok(None) => {
                                assert!(Instant::now() < deadline);
                                thread::sleep(Duration::from_millis(1));
                            }
                            other => break other,
                        }
                    };
                    assert_eq!(
                        err_b,
                        Err(ProcessError::UnconfirmedTermination("job-b stuck".to_owned()))
                    );
                    assert_eq!(
                        err_a,
                        Err(ProcessError::UnconfirmedTermination("job-a stuck".to_owned()))
                    );

                    stopped_a.store(true, Ordering::Release);
                    assert!(b.kill().is_err());
                    assert_eq!(kills_b.load(Ordering::Acquire), 1);
                    assert_eq!(kills_a.load(Ordering::Acquire), 0);
                    assert_eq!(b.poll_stop_status(), super::super::ProcessStopStatus::StillRunning);
                    assert_eq!(
                        a.poll_stop_status(),
                        super::super::ProcessStopStatus::ConfirmedStopped(
                            super::super::ConfirmedTermination::from_reaped_group(
                                ContainmentTier::ProcessGroupOnly,
                                SessionEscapeStatus::UnverifiedProcessGroupOnly,
                            )
                        )
                    );

                    stopped_b.store(true, Ordering::Release);
                    assert_eq!(
                        b.poll_stop_status(),
                        super::super::ProcessStopStatus::ConfirmedStopped(
                            super::super::ConfirmedTermination::from_reaped_group(
                                ContainmentTier::ProcessGroupOnly,
                                SessionEscapeStatus::UnverifiedProcessGroupOnly,
                            )
                        )
                    );
                }
            },
        );
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn threaded_handle_retains_unconfirmed_termination_without_stop_handle() {
        use std::sync::mpsc;

        struct GatedNoHandleUnconfirmed {
            entered_tx: Option<mpsc::SyncSender<()>>,
            release_rx: Option<mpsc::Receiver<()>>,
        }

        impl ProcessRunner for GatedNoHandleUnconfirmed {
            fn run(&mut self, _spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
                if let Some(tx) = self.entered_tx.take() {
                    let _ = tx.send(());
                }
                if let Some(rx) = self.release_rx.take() {
                    let _ = rx.recv();
                }
                Err(ProcessError::UnconfirmedTermination("cancelled race".to_owned()))
            }
        }

        // Case 1: FakeProcessRunner returns UnconfirmedTermination with no retained stop handle.
        let checked = sample_spec("cli-unconfirmed-no-handle", &[], "").map(|spec| {
            let mut fake = FakeProcessRunner::new();
            fake.push_error(ProcessError::UnconfirmedTermination("no handle".to_owned()));
            let mut spawner = ThreadedProcessSpawner::new(fake);
            let handle = spawner.spawn(&spec);
            assert!(handle.is_ok());
            if let Ok(mut h) = handle {
                let deadline = Instant::now() + Duration::from_secs(5);
                let err = loop {
                    match h.try_wait() {
                        Ok(None) => {
                            assert!(Instant::now() < deadline);
                            thread::sleep(Duration::from_millis(1));
                        }
                        other => break other,
                    }
                };
                assert_eq!(err, Err(ProcessError::UnconfirmedTermination("no handle".to_owned())));
                assert!(matches!(h.try_wait(), Err(ProcessError::UnconfirmedTermination(_))));
                assert!(matches!(h.kill(), Err(ProcessError::UnconfirmedTermination(_))));
                assert_eq!(h.poll_stop_status(), super::super::ProcessStopStatus::Inconclusive);
            }

            // Case 2: Cancellation arrives before outcome delivery; unconfirmed error is NOT suppressed.
            let (entered_tx, entered_rx) = mpsc::sync_channel::<()>(1);
            let (release_tx, release_rx) = mpsc::sync_channel::<()>(1);
            let shared = super::super::SharedProcessRunner::new(GatedNoHandleUnconfirmed {
                entered_tx: Some(entered_tx),
                release_rx: Some(release_rx),
            });
            let mut cancel_spawner = ThreadedProcessSpawner::new(shared);
            let handle2 = cancel_spawner.spawn(&spec);
            assert!(handle2.is_ok());
            if let Ok(mut h2) = handle2 {
                assert_eq!(entered_rx.recv_timeout(Duration::from_secs(5)), Ok(()));
                assert!(h2.kill().is_err());
                let _ = release_tx.send(());
                let deadline = Instant::now() + Duration::from_secs(5);
                while h2.poll_stop_status() == super::super::ProcessStopStatus::StillRunning {
                    assert!(Instant::now() < deadline);
                    thread::sleep(Duration::from_millis(1));
                }
                assert_eq!(h2.poll_stop_status(), super::super::ProcessStopStatus::Inconclusive);
                assert!(matches!(h2.kill(), Err(ProcessError::UnconfirmedTermination(_))));
            }
        });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn run_cancellable_skips_execution_before_and_after_mutex_acquisition() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::mpsc;

        let checked = sample_spec("cli-check", &[], "payload").map(|spec| {
            let mut plain = FakeProcessRunner::new();
            plain.push_stdout("never");
            let already_cancelled = AtomicBool::new(true);
            assert_eq!(plain.run_cancellable(&spec, &already_cancelled), Ok(None));
            assert_eq!(plain.recorded(), &[]);
            assert_eq!(plain.remaining(), 1);

            let shared = super::super::SharedProcessRunner::new(plain);
            {
                let mut same_thread_clone = shared.clone();
                // Pre-lock cancellation check returns without attempting to lock (no deadlock).
                assert_eq!(
                    shared.inspect(|_| {
                        same_thread_clone.run_cancellable(&spec, &already_cancelled)
                    }),
                    Ok(Ok(None))
                );
            }

            // Deterministically hit the post-lock cancellation check while mutex is held.
            let cancelled = Arc::new(AtomicBool::new(false));
            let (after_pre_lock_tx, after_pre_lock_rx) = mpsc::sync_channel::<()>(1);
            shared.set_after_pre_lock_signal(after_pre_lock_tx);
            let mut worker_runner = shared.clone();
            let worker_cancelled = Arc::clone(&cancelled);
            let worker_spec = spec;

            let join_out = shared.inspect(|_| {
                let join = thread::spawn(move || {
                    worker_runner.run_cancellable(&worker_spec, &worker_cancelled)
                });
                assert_eq!(after_pre_lock_rx.recv_timeout(Duration::from_secs(5)), Ok(()));
                cancelled.store(true, Ordering::Release);
                join
            });
            assert!(join_out.is_ok());
            if let Ok(join) = join_out {
                assert_eq!(join.join().ok(), Some(Ok(None)));
            }
            assert_eq!(
                shared.inspect(|locked| (locked.recorded().to_vec(), locked.remaining())),
                Ok((Vec::new(), 1))
            );
        });
        assert_eq!(checked, Some(()));
    }

    struct DelayedBoxedProc {
        polls: std::sync::Arc<std::sync::atomic::AtomicU8>,
    }

    impl SpawnedProcess for DelayedBoxedProc {
        fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
            Ok(None)
        }

        fn kill(&mut self) -> Result<(), ProcessError> {
            Err(ProcessError::IoFailed("busy".to_owned()))
        }

        fn poll_stop_status(&mut self) -> super::super::ProcessStopStatus {
            if self.polls.fetch_add(1, std::sync::atomic::Ordering::AcqRel) == 0 {
                super::super::ProcessStopStatus::StillRunning
            } else {
                super::super::ProcessStopStatus::ConfirmedStopped(
                    super::super::ConfirmedTermination::from_threaded_worker_exit(
                        crate::runner::RunStopped::for_test(),
                    ),
                )
            }
        }
    }

    struct ControllableProcStop {
        kill_ok: std::sync::Arc<std::sync::atomic::AtomicBool>,
        status: std::sync::Arc<std::sync::Mutex<super::super::ProcessStopStatus>>,
    }

    impl SpawnedProcess for ControllableProcStop {
        fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
            Ok(None)
        }

        fn kill(&mut self) -> Result<(), ProcessError> {
            if self.kill_ok.load(std::sync::atomic::Ordering::Acquire) {
                Ok(())
            } else {
                Err(ProcessError::IoFailed("busy".to_owned()))
            }
        }

        fn poll_stop_status(&mut self) -> super::super::ProcessStopStatus {
            self.status.lock().map_or(super::super::ProcessStopStatus::Inconclusive, |g| g.clone())
        }
    }

    #[derive(Clone)]
    enum ProcMode {
        OkOut,
        OkNone,
        TerminalErr,
        Unconfirmed {
            kill_ok: std::sync::Arc<std::sync::atomic::AtomicBool>,
            status: std::sync::Arc<std::sync::Mutex<super::super::ProcessStopStatus>>,
        },
        WaitCancel {
            entered: std::sync::Arc<std::sync::Mutex<Option<std::sync::mpsc::SyncSender<()>>>>,
            release: std::sync::Arc<std::sync::Mutex<Option<std::sync::mpsc::Receiver<()>>>>,
        },
    }

    #[derive(Clone)]
    struct MatrixThreadedRunner {
        modes: std::sync::Arc<std::sync::Mutex<std::collections::VecDeque<ProcMode>>>,
    }

    impl ProcessRunner for MatrixThreadedRunner {
        fn run(&mut self, _spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
            Err(ProcessError::NoScriptedResponse)
        }

        fn run_with_stop_handle(
            &mut self,
            _spec: &CommandSpec,
            _timeout: Option<CliTimeoutSecs>,
            _budget_ms: Option<u64>,
            _cancelled: Option<&std::sync::atomic::AtomicBool>,
        ) -> Result<Option<ProcessOutput>, super::super::ProcessFailure> {
            match self.modes.lock().ok().and_then(|mut q| q.pop_front()) {
                Some(ProcMode::OkOut) => {
                    Ok(Some(ProcessOutput::new(ProcessExit::SUCCESS, "ok", "")))
                }
                Some(ProcMode::OkNone) => Ok(None),
                Some(ProcMode::TerminalErr) => Err(super::super::ProcessFailure::Terminal(
                    ProcessError::IoFailed("term".to_owned()),
                )),
                Some(ProcMode::Unconfirmed { kill_ok, status }) => {
                    Err(super::super::ProcessFailure::with_unconfirmed_stop(
                        ProcessError::UnconfirmedTermination("unconf".to_owned()),
                        super::super::BoxedSpawnedProcess::new(Box::new(ControllableProcStop {
                            kill_ok,
                            status,
                        })),
                    ))
                }
                Some(ProcMode::WaitCancel { entered, release }) => {
                    if let Some(tx) = entered.lock().ok().and_then(|mut s| s.take()) {
                        let _ = tx.send(());
                    }
                    if let Some(rx) = release.lock().ok().and_then(|mut s| s.take()) {
                        let _ = rx.recv_timeout(std::time::Duration::from_secs(5));
                    }
                    Ok(Some(ProcessOutput::new(ProcessExit::SUCCESS, "suppressed", "")))
                }
                None => {
                    Err(super::super::ProcessFailure::Terminal(ProcessError::NoScriptedResponse))
                }
            }
        }
    }

    struct NonAdoptingFailureHandle {
        kills: Arc<std::sync::atomic::AtomicUsize>,
        dropped: Arc<std::sync::atomic::AtomicBool>,
    }
    impl SpawnedProcess for NonAdoptingFailureHandle {
        fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
            Ok(None)
        }
        fn kill(&mut self) -> Result<(), ProcessError> {
            let _ = self.kills.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
            Err(ProcessError::IoFailed("simulated unkillable".to_owned()))
        }
        fn adopt_orphan_on_drop(&self) -> bool {
            false
        }
    }
    impl Drop for NonAdoptingFailureHandle {
        fn drop(&mut self) {
            self.dropped.store(true, std::sync::atomic::Ordering::Release);
        }
    }

    fn verify_contradictory_kill_retains_stop_handle(
        h: &mut super::super::ThreadedProcessHandle,
        stop_fallback: &Arc<Mutex<ProcessStopStatus>>,
    ) {
        assert!(matches!(h.kill(), Err(ProcessError::UnconfirmedTermination(_))));
        assert!(format!("{h:?}").contains("has_unconfirmed_stop: true"));
        assert_eq!(h.poll_stop_status(), ProcessStopStatus::StillRunning);
        if let Ok(mut guard) = stop_fallback.lock() {
            *guard = ProcessStopStatus::Inconclusive;
        }
        assert!(matches!(h.kill(), Err(ProcessError::UnconfirmedTermination(_))));
        assert!(format!("{h:?}").contains("has_unconfirmed_stop: true"));
        assert_eq!(h.poll_stop_status(), ProcessStopStatus::Inconclusive);
        let real_witness = ConfirmedTermination::from_reaped_group(
            ContainmentTier::ProcessGroupOnly,
            SessionEscapeStatus::UnverifiedProcessGroupOnly,
        );
        if let Ok(mut guard) = stop_fallback.lock() {
            *guard = ProcessStopStatus::ConfirmedStopped(real_witness);
        }
        assert_eq!(h.kill(), Ok(()));
        assert_eq!(h.poll_stop_status(), ProcessStopStatus::ConfirmedStopped(real_witness));
    }

    #[test]
    fn covers_orphan_reaper_loop_and_adopt_failure_without_stop_handle() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicU8, Ordering as AtomicOrdering};

        use super::super::{BoxedSpawnedProcess, ProcessFailure, adopt_failure_stop_handle};

        assert_eq!(
            adopt_failure_stop_handle(ProcessFailure::Unconfirmed {
                error: ProcessError::UnconfirmedTermination("none".to_owned()),
                stop_handle: None,
            }),
            ProcessError::UnconfirmedTermination("none".to_owned())
        );

        let polls = Arc::new(AtomicU8::new(0));
        let mut boxed =
            BoxedSpawnedProcess::new(Box::new(DelayedBoxedProc { polls: Arc::clone(&polls) }));
        let confirmed = (0..10)
            .any(|_| crate::Orphan::try_confirm_stopped(&mut boxed, crate::FailedTries::Few));
        assert!(confirmed);
        assert!(polls.load(AtomicOrdering::Acquire) >= 2);

        // Non-adopting simulated handle must NEVER spawn a real SystemClock orphan-reaper thread.
        let sim_kills = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let sim_dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let sim_boxed = BoxedSpawnedProcess::new(Box::new(NonAdoptingFailureHandle {
            kills: Arc::clone(&sim_kills),
            dropped: Arc::clone(&sim_dropped),
        }));
        assert!(!sim_boxed.adopt_orphan_on_drop());
        let sim_err = adopt_failure_stop_handle(ProcessFailure::with_unconfirmed_stop(
            ProcessError::UnconfirmedTermination("sim unconfirmed".to_owned()),
            sim_boxed,
        ));
        assert_eq!(sim_err, ProcessError::UnconfirmedTermination("sim unconfirmed".to_owned()));
        assert!(sim_dropped.load(AtomicOrdering::Acquire));
        assert_eq!(sim_kills.load(AtomicOrdering::Acquire), 0);
    }

    #[test]
    fn threaded_spawner_maps_reaper_and_worker_thread_spawn_failures_to_spawn_failed() {
        use std::io;
        use std::sync::mpsc;

        let spec = sample_spec("codex", &["exec"], "");
        assert!(spec.is_some());
        if let Some(spec) = spec {
            let mut fake = FakeProcessRunner::new();
            fake.push_stdout("ok");
            fake.push_stdout("ok");
            let mut spawner =
                ThreadedProcessSpawner::with_clock(fake, Arc::new(ManualClock::new()));

            let reaper_err = spawner.spawn_inner_with_thread_spawner(
                &spec,
                None,
                None,
                None,
                None,
                &mut |_task| Err(io::Error::new(io::ErrorKind::WouldBlock, "reaper-eagain")),
            );
            assert_eq!(
                reaper_err.err(),
                Some(ProcessError::SpawnFailed {
                    program: "codex".to_owned(),
                    detail: "reaper-eagain".to_owned(),
                })
            );

            let (join_tx, join_rx) = mpsc::sync_channel::<()>(1);
            let mut attempt = 0usize;
            let worker_err = spawner.spawn_inner_with_thread_spawner(
                &spec,
                None,
                None,
                None,
                Some(join_tx),
                &mut |task| {
                    attempt += 1;
                    if attempt == 1 {
                        thread::Builder::new().spawn(task)
                    } else {
                        Err(io::Error::new(io::ErrorKind::WouldBlock, "worker-eagain"))
                    }
                },
            );
            assert_eq!(
                worker_err.err(),
                Some(ProcessError::SpawnFailed {
                    program: "codex".to_owned(),
                    detail: "worker-eagain".to_owned(),
                })
            );
            // Dropping handle_tx lets the reaper thread exit cleanly and notify join_rx.
            assert_eq!(join_rx.recv_timeout(Duration::from_secs(2)), Ok(()));
        }
    }

    #[test]
    fn covers_threaded_process_handle_matrix() {
        use std::collections::VecDeque;
        use std::sync::atomic::AtomicBool;
        use std::sync::{Arc, Mutex, mpsc};
        use std::thread;
        use std::time::{Duration, Instant};

        use super::super::{
            ConfirmedTermination, ProcessStopStatus, ThreadedProcessHandle, ThreadedProcessSpawner,
        };

        let wait_done =
            |h: &mut ThreadedProcessHandle| -> Result<Option<ProcessOutput>, ProcessError> {
                let deadline = Instant::now() + Duration::from_secs(5);
                loop {
                    match h.try_wait() {
                        Ok(None) => {
                            assert!(Instant::now() < deadline);
                            thread::sleep(Duration::from_millis(1));
                        }
                        other => return other,
                    }
                }
            };

        let checked = sample_spec("threaded-matrix", &[], "").map(|spec| {
            let kill_confirmed = Arc::new(AtomicBool::new(true));
            let stop_confirmed = Arc::new(Mutex::new(ProcessStopStatus::ConfirmedStopped(
                ConfirmedTermination::from_threaded_worker_exit(
                    crate::runner::RunStopped::for_test(),
                ),
            )));
            let kill_fallback = Arc::new(AtomicBool::new(true));
            let stop_fallback = Arc::new(Mutex::new(ProcessStopStatus::StillRunning));
            let (entered_tx, entered_rx) = mpsc::sync_channel::<()>(1);
            let (release_tx, release_rx) = mpsc::sync_channel::<()>(1);

            let modes = Arc::new(Mutex::new(VecDeque::from([
                ProcMode::OkOut,
                ProcMode::OkOut,
                ProcMode::TerminalErr,
                ProcMode::OkNone,
                ProcMode::Unconfirmed { kill_ok: kill_confirmed, status: stop_confirmed },
                ProcMode::Unconfirmed {
                    kill_ok: kill_fallback,
                    status: Arc::clone(&stop_fallback),
                },
                ProcMode::WaitCancel {
                    entered: Arc::new(Mutex::new(Some(entered_tx))),
                    release: Arc::new(Mutex::new(Some(release_rx))),
                },
            ])));
            let mut spawner = ThreadedProcessSpawner::new(MatrixThreadedRunner { modes });

            if let Ok(mut h) = spawner.spawn(&spec) {
                assert!(format!("{h:?}").contains("ThreadedProcessHandle"));
                assert!(matches!(wait_done(&mut h), Ok(Some(_))));
                assert!(format!("{h:?}").contains("completed: true"));
                assert!(h.retain_resource(Box::new(123u32)).is_some());
            }
            if let Ok(mut h) = spawner.spawn_with_timeout(&spec, CliTimeoutSecs::const_new::<2>()) {
                assert!(matches!(wait_done(&mut h), Ok(Some(_))));
            }
            if let Ok(mut h) = spawner.spawn(&spec) {
                assert!(matches!(wait_done(&mut h), Err(ProcessError::IoFailed(_))));
            }
            if let Ok(mut h) = spawner.spawn(&spec) {
                assert!(matches!(wait_done(&mut h), Err(ProcessError::IoFailed(_))));
            }
            if let Ok(mut h) = spawner.spawn(&spec) {
                assert!(matches!(wait_done(&mut h), Err(ProcessError::UnconfirmedTermination(_))));
                assert!(format!("{h:?}").contains("has_unconfirmed_stop: true"));
                assert!(h.adopt_orphan_on_drop());
                assert_eq!(h.kill(), Ok(()));
                assert!(!h.adopt_orphan_on_drop());
            }
            if let Ok(mut h) = spawner.spawn(&spec) {
                assert!(matches!(wait_done(&mut h), Err(ProcessError::UnconfirmedTermination(_))));
                verify_contradictory_kill_retains_stop_handle(&mut h, &stop_fallback);
            }
            if let Ok(mut h) = spawner.spawn(&spec) {
                assert_eq!(entered_rx.recv_timeout(Duration::from_secs(5)), Ok(()));
                assert!(h.kill().is_err());
                let _ = release_tx.send(());
                let deadline = Instant::now() + Duration::from_secs(5);
                while !h.poll_stop_status().is_confirmed() {
                    assert!(Instant::now() < deadline);
                    thread::sleep(Duration::from_millis(1));
                }
            }
            if let Ok(mut h) = spawner.spawn_with_budget(&spec, CliTimeoutSecs::const_new::<1>(), 0)
            {
                assert!(matches!(wait_done(&mut h), Err(ProcessError::TimedOut { .. })));
            }
        });
        assert_eq!(checked, Some(()));
    }
}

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

mod boxed_spawned_process {
    use super::super::{BoxedSpawnedProcess, ProcessStopStatus};
    use super::*;

    struct StubHandle {
        wait_result: Result<Option<ProcessOutput>, ProcessError>,
        kill_result: Result<(), ProcessError>,
        stop_status: ProcessStopStatus,
        consume_resource: bool,
    }

    impl SpawnedProcess for StubHandle {
        fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
            self.wait_result.clone()
        }

        fn kill(&mut self) -> Result<(), ProcessError> {
            self.kill_result.clone()
        }

        fn poll_stop_status(&mut self) -> ProcessStopStatus {
            self.stop_status.clone()
        }

        fn retain_resource(
            &mut self,
            resource: Box<dyn core::any::Any + Send>,
        ) -> Option<Box<dyn core::any::Any + Send>> {
            if self.consume_resource { None } else { Some(resource) }
        }
    }

    mod new {
        use super::*;

        #[test]
        fn wraps_dynamic_spawned_process_and_formats_debug() {
            let boxed = BoxedSpawnedProcess::new(Box::new(StubHandle {
                wait_result: Ok(None),
                kill_result: Ok(()),
                stop_status: ProcessStopStatus::StillRunning,
                consume_resource: false,
            }));
            assert!(format!("{boxed:?}").contains("BoxedSpawnedProcess"));
        }
    }

    mod spawned_process {
        use super::*;

        mod try_wait {
            use super::*;

            #[test]
            fn delegates_try_wait_to_inner_handle() {
                let expected =
                    ProcessOutput::new(ProcessExit::SUCCESS, "ok".to_owned(), String::new());
                let mut boxed = BoxedSpawnedProcess::new(Box::new(StubHandle {
                    wait_result: Ok(Some(expected.clone())),
                    kill_result: Ok(()),
                    stop_status: ProcessStopStatus::ConfirmedStopped(
                        super::super::super::super::ConfirmedTermination::from_reaped_group(
                            ContainmentTier::ProcessGroupOnly,
                            SessionEscapeStatus::UnverifiedProcessGroupOnly,
                        ),
                    ),
                    consume_resource: false,
                }));
                assert_eq!(boxed.try_wait(), Ok(Some(expected)));
            }
        }

        mod kill {
            use super::*;

            #[test]
            fn delegates_kill_to_inner_handle() {
                let mut boxed = BoxedSpawnedProcess::new(Box::new(StubHandle {
                    wait_result: Ok(None),
                    kill_result: Err(ProcessError::IoFailed("eperm".to_owned())),
                    stop_status: ProcessStopStatus::Inconclusive,
                    consume_resource: false,
                }));
                assert_eq!(boxed.kill(), Err(ProcessError::IoFailed("eperm".to_owned())));
            }
        }

        mod poll_stop_status {
            use super::*;

            #[test]
            fn delegates_poll_stop_status_to_inner_handle() {
                let mut boxed = BoxedSpawnedProcess::new(Box::new(StubHandle {
                    wait_result: Ok(None),
                    kill_result: Ok(()),
                    stop_status: ProcessStopStatus::Inconclusive,
                    consume_resource: false,
                }));
                assert_eq!(boxed.poll_stop_status(), ProcessStopStatus::Inconclusive);
            }
        }

        mod poll_stop_status_after_kill_exhaustion {
            use super::*;

            struct DistinctExhaustionHandle;
            impl SpawnedProcess for DistinctExhaustionHandle {
                fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
                    Ok(None)
                }
                fn kill(&mut self) -> Result<(), ProcessError> {
                    Ok(())
                }
                fn poll_stop_status(&mut self) -> ProcessStopStatus {
                    ProcessStopStatus::Inconclusive
                }
                fn poll_stop_status_after_kill_exhaustion(&mut self) -> ProcessStopStatus {
                    ProcessStopStatus::StillRunning
                }
            }

            #[test]
            fn delegates_post_exhaustion_poll_to_inner_handle() {
                let mut boxed = BoxedSpawnedProcess::new(Box::new(DistinctExhaustionHandle));
                assert_eq!(boxed.poll_stop_status(), ProcessStopStatus::Inconclusive);
                assert_eq!(
                    boxed.poll_stop_status_after_kill_exhaustion(),
                    ProcessStopStatus::StillRunning
                );
            }
        }

        mod retain_resource {
            use super::*;

            #[test]
            fn delegates_retain_resource_to_inner_handle() {
                let mut returning = BoxedSpawnedProcess::new(Box::new(StubHandle {
                    wait_result: Ok(None),
                    kill_result: Ok(()),
                    stop_status: ProcessStopStatus::StillRunning,
                    consume_resource: false,
                }));
                assert!(returning.retain_resource(Box::new(42u32)).is_some());

                let mut consuming = BoxedSpawnedProcess::new(Box::new(StubHandle {
                    wait_result: Ok(None),
                    kill_result: Ok(()),
                    stop_status: ProcessStopStatus::StillRunning,
                    consume_resource: true,
                }));
                assert!(consuming.retain_resource(Box::new(42u32)).is_none());
            }
        }

        mod adopt_orphan_on_drop {
            use super::*;

            struct NonAdoptingStub;
            impl SpawnedProcess for NonAdoptingStub {
                fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
                    Ok(None)
                }
                fn kill(&mut self) -> Result<(), ProcessError> {
                    Ok(())
                }
                fn adopt_orphan_on_drop(&self) -> bool {
                    false
                }
            }

            #[test]
            fn delegates_adopt_orphan_on_drop_to_inner_handle() {
                let adopting = BoxedSpawnedProcess::new(Box::new(StubHandle {
                    wait_result: Ok(None),
                    kill_result: Ok(()),
                    stop_status: ProcessStopStatus::StillRunning,
                    consume_resource: false,
                }));
                assert!(adopting.adopt_orphan_on_drop());

                let non_adopting = BoxedSpawnedProcess::new(Box::new(NonAdoptingStub));
                assert!(!non_adopting.adopt_orphan_on_drop());
            }
        }
    }
}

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

mod shared_process_runner {
    use std::sync::atomic::AtomicBool;

    use super::super::SharedProcessRunner;
    use super::*;

    struct CappedFakeRunner {
        ceiling: Option<CliTimeoutSecs>,
        inner: FakeProcessRunner,
    }

    impl ProcessRunner for CappedFakeRunner {
        fn max_timeout(&self) -> Option<CliTimeoutSecs> {
            self.ceiling
        }

        fn run(&mut self, spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
            self.inner.run(spec)
        }
    }

    mod new {
        use super::*;

        #[test]
        fn captures_immutable_ceiling_lock_free_while_mutex_is_held() {
            let ceiling = CliTimeoutSecs::const_new::<2>();
            let shared = SharedProcessRunner::new(CappedFakeRunner {
                ceiling: Some(ceiling),
                inner: FakeProcessRunner::new(),
            });
            let clone = shared.clone();
            assert_eq!(shared.inspect(|_| clone.max_timeout()), Ok(Some(ceiling)));
            assert_eq!(clone.max_timeout(), Some(ceiling));
        }
    }

    mod inspect {
        use super::*;

        #[test]
        fn reads_inner_state_without_exposing_mutable_access() {
            let mut fake = FakeProcessRunner::new();
            fake.push_stdout("one");
            let shared = SharedProcessRunner::new(fake);
            assert_eq!(shared.inspect(FakeProcessRunner::remaining), Ok(1));
        }
    }

    mod clone {
        use super::*;

        #[test]
        fn clones_share_inner_state_and_immutable_ceiling() {
            let ceiling = CliTimeoutSecs::const_new::<3>();
            let mut fake = FakeProcessRunner::new();
            fake.push_stdout("shared-out");
            let shared =
                SharedProcessRunner::new(CappedFakeRunner { ceiling: Some(ceiling), inner: fake });
            let mut cloned = shared.clone();
            assert_eq!(cloned.max_timeout(), Some(ceiling));
            let checked = sample_spec("shared-clone", &[], "").map(|spec| {
                assert!(cloned.run(&spec).is_ok());
            });
            assert_eq!(checked, Some(()));
            assert_eq!(shared.inspect(|r| r.inner.recorded().len()), Ok(1));
        }
    }

    mod process_runner {
        use super::*;

        mod max_timeout {
            use super::*;

            #[test]
            fn returns_immutable_ceiling_captured_at_construction() {
                let ceiling = CliTimeoutSecs::const_new::<4>();
                let shared = SharedProcessRunner::new(CappedFakeRunner {
                    ceiling: Some(ceiling),
                    inner: FakeProcessRunner::new(),
                });
                assert_eq!(shared.max_timeout(), Some(ceiling));
                let unbounded = SharedProcessRunner::new(FakeProcessRunner::new());
                assert_eq!(unbounded.max_timeout(), None);
            }
        }

        mod run {
            use super::*;

            #[test]
            fn delegates_run_through_shared_mutex() {
                let checked = sample_spec("shared-run", &[], "").map(|spec| {
                    let mut fake = FakeProcessRunner::new();
                    fake.push_stdout("run-out");
                    let mut shared = SharedProcessRunner::new(fake);
                    assert_eq!(
                        shared.run(&spec).as_ref().map(|o| o.stdout.as_str()),
                        Ok("run-out")
                    );
                    assert_eq!(shared.inspect(|r| r.recorded().len()), Ok(1));
                });
                assert_eq!(checked, Some(()));
            }
        }

        mod run_with_timeout {
            use super::*;

            #[test]
            fn delegates_run_with_timeout_through_shared_mutex() {
                let checked = sample_spec("shared-timeout", &[], "").map(|spec| {
                    let mut fake = FakeProcessRunner::new();
                    fake.push_stdout("timeout-out");
                    let mut shared = SharedProcessRunner::new(CappedFakeRunner {
                        ceiling: Some(CliTimeoutSecs::const_new::<4>()),
                        inner: fake,
                    });
                    assert_eq!(
                        shared
                            .run_with_timeout(&spec, CliTimeoutSecs::const_new::<5>())
                            .as_ref()
                            .map(|o| o.stdout.as_str()),
                        Ok("timeout-out")
                    );
                });
                assert_eq!(checked, Some(()));
            }
        }

        mod run_with_budget {
            use super::*;

            #[test]
            fn delegates_run_with_budget_and_rejects_zero_budget() {
                let checked = sample_spec("shared-budget", &[], "").map(|spec| {
                    let mut fake = FakeProcessRunner::new();
                    fake.push_stdout("budget-out");
                    let mut shared = SharedProcessRunner::new(fake);
                    let limit = CliTimeoutSecs::const_new::<5>();
                    assert_eq!(
                        shared.run_with_budget(&spec, limit, 0),
                        Err(ProcessError::TimedOut { timeout: limit })
                    );
                    assert_eq!(
                        shared
                            .run_with_budget(&spec, limit, 500)
                            .as_ref()
                            .map(|o| o.stdout.as_str()),
                        Ok("budget-out")
                    );
                });
                assert_eq!(checked, Some(()));
            }
        }

        mod run_cancellable {
            use super::*;

            #[test]
            fn delegates_run_cancellable_and_honors_cancelled_flag() {
                let checked = sample_spec("shared-cancel", &[], "").map(|spec| {
                    let mut fake = FakeProcessRunner::new();
                    fake.push_stdout("cancel-out");
                    let mut shared = SharedProcessRunner::new(fake);
                    assert_eq!(shared.run_cancellable(&spec, &AtomicBool::new(true)), Ok(None));
                    assert_eq!(
                        shared
                            .run_cancellable(&spec, &AtomicBool::new(false))
                            .as_ref()
                            .map(|o| o.as_ref().map(|p| p.stdout.as_str())),
                        Ok(Some("cancel-out"))
                    );
                });
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn legacy_run_cancellable_adopts_unconfirmed_stop_handle_in_reaper() {
                use std::sync::atomic::Ordering;
                use std::sync::mpsc;

                struct OrphanedProcHandle {
                    allow_stop: Arc<AtomicBool>,
                    stopped_tx: Option<mpsc::SyncSender<()>>,
                }

                impl SpawnedProcess for OrphanedProcHandle {
                    fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
                        Ok(None)
                    }

                    fn kill(&mut self) -> Result<(), ProcessError> {
                        if self.allow_stop.load(Ordering::Acquire) {
                            if let Some(tx) = self.stopped_tx.take() {
                                let _ = tx.send(());
                            }
                            Ok(())
                        } else {
                            Err(ProcessError::IoFailed("EPERM".to_owned()))
                        }
                    }
                }

                struct UnconfirmedRunner {
                    allow_stop: Arc<AtomicBool>,
                    stopped_tx: Option<mpsc::SyncSender<()>>,
                }

                impl ProcessRunner for UnconfirmedRunner {
                    fn run(&mut self, _spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
                        Err(ProcessError::UnconfirmedTermination("stuck".to_owned()))
                    }

                    fn run_with_stop_handle(
                        &mut self,
                        _spec: &CommandSpec,
                        _timeout: Option<CliTimeoutSecs>,
                        _budget_ms: Option<u64>,
                        _cancelled: Option<&AtomicBool>,
                    ) -> Result<Option<ProcessOutput>, crate::runner::ProcessFailure>
                    {
                        Err(crate::runner::ProcessFailure::with_unconfirmed_stop(
                            ProcessError::UnconfirmedTermination("stuck".to_owned()),
                            crate::runner::BoxedSpawnedProcess::new(Box::new(OrphanedProcHandle {
                                allow_stop: Arc::clone(&self.allow_stop),
                                stopped_tx: self.stopped_tx.take(),
                            })),
                        ))
                    }
                }

                let checked = sample_spec("shared-orphan", &[], "").map(|spec| {
                    let allow_stop = Arc::new(AtomicBool::new(false));
                    let (stopped_tx, stopped_rx) = mpsc::sync_channel::<()>(1);
                    let mut shared = SharedProcessRunner::new(UnconfirmedRunner {
                        allow_stop: Arc::clone(&allow_stop),
                        stopped_tx: Some(stopped_tx),
                    });
                    assert_eq!(
                        shared.run_cancellable(&spec, &AtomicBool::new(false)),
                        Err(ProcessError::UnconfirmedTermination("stuck".to_owned()))
                    );
                    allow_stop.store(true, Ordering::Release);
                    assert_eq!(stopped_rx.recv_timeout(Duration::from_secs(5)), Ok(()));
                });
                assert_eq!(checked, Some(()));
            }
        }

        mod run_cancellable_with_timeout {
            use super::*;

            #[test]
            fn delegates_run_cancellable_with_timeout_through_shared_mutex() {
                let checked = sample_spec("shared-cancel-timeout", &[], "").map(|spec| {
                    let mut fake = FakeProcessRunner::new();
                    fake.push_stdout("cancel-timeout-out");
                    let mut shared = SharedProcessRunner::new(fake);
                    let limit = CliTimeoutSecs::const_new::<5>();
                    assert_eq!(
                        shared
                            .run_cancellable_with_timeout(&spec, limit, &AtomicBool::new(false),)
                            .as_ref()
                            .map(|o| o.as_ref().map(|p| p.stdout.as_str())),
                        Ok(Some("cancel-timeout-out"))
                    );
                });
                assert_eq!(checked, Some(()));
            }
        }

        mod run_cancellable_with_budget {
            use super::*;

            #[test]
            fn delegates_run_cancellable_with_budget_through_shared_mutex() {
                let checked = sample_spec("shared-cancel-budget", &[], "").map(|spec| {
                    let mut fake = FakeProcessRunner::new();
                    fake.push_stdout("cancel-budget-out");
                    let mut shared = SharedProcessRunner::new(fake);
                    let limit = CliTimeoutSecs::const_new::<5>();
                    assert_eq!(
                        shared
                            .run_cancellable_with_budget(
                                &spec,
                                limit,
                                500,
                                &AtomicBool::new(false),
                            )
                            .as_ref()
                            .map(|o| o.as_ref().map(|p| p.stdout.as_str())),
                        Ok(Some("cancel-budget-out"))
                    );
                });
                assert_eq!(checked, Some(()));
            }
        }

        mod run_with_stop_handle {
            use super::*;

            #[test]
            fn delegates_run_with_stop_handle_and_enforces_zero_budget() {
                let checked = sample_spec("shared-stop", &[], "").map(|spec| {
                    let mut fake = FakeProcessRunner::new();
                    fake.push_stdout("stop-out");
                    let mut shared = SharedProcessRunner::new(fake);
                    let limit = CliTimeoutSecs::const_new::<5>();
                    let flag = AtomicBool::new(false);
                    assert!(matches!(
                        shared.run_with_stop_handle(&spec, Some(limit), Some(0), Some(&flag)),
                        Err(crate::runner::ProcessFailure::Terminal(ProcessError::TimedOut { .. }))
                    ));
                    let ok =
                        shared.run_with_stop_handle(&spec, Some(limit), Some(500), Some(&flag));
                    assert_eq!(
                        ok.as_ref().ok().and_then(|o| o.as_ref()).map(|p| p.stdout.as_str()),
                        Some("stop-out")
                    );
                });
                assert_eq!(checked, Some(()));
            }
        }

        mod run_with_env_policy {
            use super::*;

            #[test]
            fn forwards_scoped_env_policy_through_shared_and_threaded_spawner() {
                let checked = sample_spec("shared-env", &[], "").map(|spec| {
                    let mut fake = FakeProcessRunner::new();
                    fake.push_stdout("direct-env");
                    fake.push_stdout("threaded-env");
                    let mut shared = SharedProcessRunner::new(fake);
                    let policy_direct = ChildEnvPolicy::network_proxy_and_ca();
                    let policy_threaded = ChildEnvPolicy::codex_operational();

                    let ok = shared.run_with_env_policy(&spec, &policy_direct, None, None, None);
                    assert_eq!(
                        ok.as_ref().ok().and_then(|o| o.as_ref()).map(|p| p.stdout.as_str()),
                        Some("direct-env")
                    );

                    let mut threaded = ThreadedProcessSpawner::new(shared.clone());
                    let out = threaded
                        .spawn_with_env_policy(
                            &spec,
                            &policy_threaded,
                            Some(CliTimeoutSecs::const_new::<5>()),
                            Some(5_000),
                        )
                        .ok()
                        .and_then(|mut handle| {
                            poll_until_done(&mut handle, Duration::from_secs(5)).ok()
                        });
                    assert_eq!(out.as_ref().map(|p| p.stdout.as_str()), Some("threaded-env"));

                    let recorded =
                        shared.inspect(|inner| inner.recorded_env_policies().to_vec()).ok();
                    assert_eq!(recorded, Some(vec![policy_direct, policy_threaded]));

                    let mut f1 = FakeProcessRunner::new();
                    f1.push_stdout("instant");
                    let mut s1 = SharedProcessRunner::new(f1);
                    assert!(s1.run(&spec).is_ok());

                    let mut f2 = FakeProcessRunner::new();
                    f2.push_stdout("manual");
                    let clk = std::sync::Arc::new(symbiote_runtime::ManualClock::new());
                    let mut s2 = SharedProcessRunner::with_clock(f2, clk);
                    assert!(s2.run(&spec).is_ok());
                });
                assert_eq!(checked, Some(()));
            }
        }
    }
}

mod process_runner {
    use std::sync::atomic::AtomicBool;

    use super::*;

    #[derive(Default)]
    struct BudgetOnlyDefaultSpyRunner {
        ceiling: Option<CliTimeoutSecs>,
        plain_calls: usize,
        last_timeout: Option<CliTimeoutSecs>,
        last_budget_ms: Option<u64>,
        last_cancellable: bool,
    }

    impl ProcessRunner for BudgetOnlyDefaultSpyRunner {
        fn max_timeout(&self) -> Option<CliTimeoutSecs> {
            self.ceiling
        }

        fn run(&mut self, _spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
            self.plain_calls += 1;
            Ok(ProcessOutput::new(ProcessExit::SUCCESS, "plain".to_owned(), String::new()))
        }

        fn run_with_budget(
            &mut self,
            _spec: &CommandSpec,
            timeout: CliTimeoutSecs,
            budget_ms: u64,
        ) -> Result<ProcessOutput, ProcessError> {
            self.last_timeout = Some(timeout);
            self.last_budget_ms = Some(budget_ms);
            self.last_cancellable = false;
            Ok(ProcessOutput::new(ProcessExit::SUCCESS, "budget".to_owned(), String::new()))
        }

        fn run_cancellable_with_budget(
            &mut self,
            _spec: &CommandSpec,
            timeout: CliTimeoutSecs,
            budget_ms: u64,
            _cancelled: &AtomicBool,
        ) -> Result<Option<ProcessOutput>, ProcessError> {
            self.last_timeout = Some(timeout);
            self.last_budget_ms = Some(budget_ms);
            self.last_cancellable = true;
            Ok(Some(ProcessOutput::new(
                ProcessExit::SUCCESS,
                "cancellable-budget".to_owned(),
                String::new(),
            )))
        }
    }

    mod run_with_stop_handle {
        use super::*;

        #[test]
        fn forwards_budget_only_calls_and_rejects_zero_budget() {
            let checked = sample_spec("default-runner", &[], "").map(|spec| {
                let ceiling = CliTimeoutSecs::const_new::<2>();
                let mut spy =
                    BudgetOnlyDefaultSpyRunner { ceiling: Some(ceiling), ..Default::default() };
                let cancel = AtomicBool::new(false);

                // Zero budget with timeout=None fails closed without calling run().
                assert!(matches!(
                    spy.run_with_stop_handle(&spec, None, Some(0), None),
                    Err(crate::runner::ProcessFailure::Terminal(ProcessError::TimedOut {
                        timeout
                    })) if timeout == ceiling
                ));
                assert_eq!(spy.plain_calls, 0);

                // Positive budget with timeout=None forwards to run_with_budget.
                let ok = spy.run_with_stop_handle(&spec, None, Some(250), None);
                assert_eq!(
                    ok.as_ref().ok().and_then(|o| o.as_ref()).map(|p| p.stdout.as_str()),
                    Some("budget")
                );
                assert_eq!(spy.plain_calls, 0);
                assert_eq!(spy.last_budget_ms, Some(250));
                assert_eq!(spy.last_timeout, Some(CliTimeoutSecs::const_new::<1>()));

                // Cancellable budget-only call forwards to run_cancellable_with_budget clamped by ceiling.
                let ok_c = spy.run_with_stop_handle(&spec, None, Some(5_000), Some(&cancel));
                assert_eq!(
                    ok_c.as_ref().ok().and_then(|o| o.as_ref()).map(|p| p.stdout.as_str()),
                    Some("cancellable-budget")
                );
                assert_eq!(spy.last_budget_ms, Some(5_000));
                assert_eq!(spy.last_timeout, Some(ceiling));
                assert!(spy.last_cancellable);

                // Cancelled flag short-circuits even when budget_ms is Some(0).
                assert!(matches!(
                    spy.run_with_stop_handle(&spec, None, Some(0), Some(&AtomicBool::new(true))),
                    Ok(None)
                ));

                // Exercise all 8 arms + cancelled + budget_ms=0 on FakeProcessRunner.
                let mut fake = FakeProcessRunner::new();
                for _ in 0..8 {
                    fake.push_stdout("ok");
                }
                let cancelled = AtomicBool::new(true);
                let active = AtomicBool::new(false);
                let t = CliTimeoutSecs::const_new::<5>();
                assert!(matches!(
                    fake.run_with_stop_handle(&spec, None, None, Some(&cancelled)),
                    Ok(None)
                ));
                assert!(matches!(
                    fake.run_with_stop_handle(&spec, Some(t), Some(0), None),
                    Err(crate::runner::ProcessFailure::Terminal(ProcessError::TimedOut { .. }))
                ));
                for (c, lim, bud) in [
                    (Some(&active), Some(t), Some(500)),
                    (Some(&active), None, Some(500)),
                    (Some(&active), Some(t), None),
                    (Some(&active), None, None),
                    (None, Some(t), Some(500)),
                    (None, None, Some(500)),
                    (None, Some(t), None),
                    (None, None, None),
                ] {
                    assert!(matches!(fake.run_with_stop_handle(&spec, lim, bud, c), Ok(Some(_))));
                }
            });
            assert_eq!(checked, Some(()));
        }
    }

    mod run_with_env_policy {
        use super::*;

        #[test]
        fn default_impl_delegates_to_run_with_stop_handle() {
            let checked = sample_spec("default-env-runner", &[], "").map(|spec| {
                let mut spy = BudgetOnlyDefaultSpyRunner::default();
                let policy = ChildEnvPolicy::network_proxy_and_ca();
                let ok = spy.run_with_env_policy(&spec, &policy, None, Some(250), None);
                assert_eq!(
                    ok.as_ref().ok().and_then(|o| o.as_ref()).map(|p| p.stdout.as_str()),
                    Some("budget")
                );
                assert_eq!(spy.last_budget_ms, Some(250));
            });
            assert_eq!(checked, Some(()));
        }
    }
}

mod process_spawner {
    use super::*;

    struct NoopDefaultSpawned;

    impl SpawnedProcess for NoopDefaultSpawned {
        fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
            Ok(None)
        }

        fn kill(&mut self) -> Result<(), ProcessError> {
            Ok(())
        }
    }

    #[derive(Default)]
    struct BudgetOnlyDefaultSpySpawner {
        ceiling: Option<CliTimeoutSecs>,
        plain_calls: usize,
        last_timeout: Option<CliTimeoutSecs>,
        last_budget_ms: Option<u64>,
    }

    impl ProcessSpawner for BudgetOnlyDefaultSpySpawner {
        type Handle = NoopDefaultSpawned;

        fn max_timeout(&self) -> Option<CliTimeoutSecs> {
            self.ceiling
        }

        fn spawn(&mut self, _spec: &CommandSpec) -> Result<Self::Handle, ProcessError> {
            self.plain_calls += 1;
            Ok(NoopDefaultSpawned)
        }

        fn spawn_with_budget(
            &mut self,
            _spec: &CommandSpec,
            timeout: CliTimeoutSecs,
            budget_ms: u64,
        ) -> Result<Self::Handle, ProcessError> {
            self.last_timeout = Some(timeout);
            self.last_budget_ms = Some(budget_ms);
            Ok(NoopDefaultSpawned)
        }
    }

    mod spawn_with_stop_handle {
        use super::*;

        #[test]
        fn forwards_budget_only_spawns_and_rejects_zero_budget() {
            let checked = sample_spec("default-spawner", &[], "").map(|spec| {
                let ceiling = CliTimeoutSecs::const_new::<2>();
                let mut spy =
                    BudgetOnlyDefaultSpySpawner { ceiling: Some(ceiling), ..Default::default() };
                assert!(matches!(
                    spy.spawn_with_stop_handle(&spec, None, Some(0)),
                    Err(crate::runner::ProcessFailure::Terminal(ProcessError::TimedOut {
                        timeout
                    })) if timeout == ceiling
                ));
                assert_eq!(spy.plain_calls, 0);

                assert!(spy.spawn_with_stop_handle(&spec, None, Some(250)).is_ok());
                assert_eq!(spy.plain_calls, 0);
                assert_eq!(spy.last_budget_ms, Some(250));
                assert_eq!(spy.last_timeout, Some(CliTimeoutSecs::const_new::<1>()));

                assert!(spy.spawn_with_stop_handle(&spec, None, Some(5_000)).is_ok());
                assert_eq!(spy.last_budget_ms, Some(5_000));
                assert_eq!(spy.last_timeout, Some(ceiling));

                let t = CliTimeoutSecs::const_new::<5>();
                for (lim, bud) in
                    [(Some(t), Some(500)), (None, Some(500)), (Some(t), None), (None, None)]
                {
                    assert!(spy.spawn_with_stop_handle(&spec, lim, bud).is_ok());
                }
            });
            assert_eq!(checked, Some(()));
        }
    }

    mod spawn_with_env_policy {
        use super::*;

        #[test]
        fn default_impl_delegates_to_spawn_with_stop_handle() {
            let checked = sample_spec("default-env-spawner", &[], "").map(|spec| {
                let mut spy = BudgetOnlyDefaultSpySpawner::default();
                let policy = ChildEnvPolicy::network_proxy_and_ca();
                assert!(spy.spawn_with_env_policy(&spec, &policy, None, Some(300)).is_ok());
                assert_eq!(spy.last_budget_ms, Some(300));
            });
            assert_eq!(checked, Some(()));
        }
    }
}

mod spawned_process {
    use super::*;

    struct DefaultStopHandle {
        try_wait_calls: usize,
    }

    impl SpawnedProcess for DefaultStopHandle {
        fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
            self.try_wait_calls += 1;
            Ok(Some(
                ProcessOutput::new(ProcessExit::SUCCESS, "unused", "")
                    .with_containment_tier(ContainmentTier::FullContainment),
            ))
        }

        fn kill(&mut self) -> Result<(), ProcessError> {
            Ok(())
        }
    }

    mod poll_stop_status {
        use super::*;

        #[test]
        fn default_fails_closed_without_calling_try_wait_or_minting_confirmed() {
            let mut handle = DefaultStopHandle { try_wait_calls: 0 };
            let status = handle.poll_stop_status();
            assert_eq!(status, ProcessStopStatus::Inconclusive);
            assert!(!status.is_confirmed());
            assert_eq!(status.termination(), None);
            assert_eq!(handle.try_wait_calls, 0);
        }
    }

    mod poll_stop_status_after_kill_exhaustion {
        use super::*;

        #[test]
        fn default_delegates_to_poll_stop_status() {
            struct CustomPollHandle;
            impl SpawnedProcess for CustomPollHandle {
                fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
                    Ok(None)
                }
                fn kill(&mut self) -> Result<(), ProcessError> {
                    Ok(())
                }
                fn poll_stop_status(&mut self) -> ProcessStopStatus {
                    ProcessStopStatus::StillRunning
                }
            }

            let mut default_handle = DefaultStopHandle { try_wait_calls: 0 };
            assert_eq!(
                default_handle.poll_stop_status_after_kill_exhaustion(),
                ProcessStopStatus::Inconclusive
            );
            assert_eq!(default_handle.try_wait_calls, 0);

            let mut custom_handle = CustomPollHandle;
            assert_eq!(
                custom_handle.poll_stop_status_after_kill_exhaustion(),
                ProcessStopStatus::StillRunning
            );
        }
    }

    mod retain_resource {
        use super::*;

        #[test]
        fn default_returns_resource_to_caller() {
            let mut handle = DefaultStopHandle { try_wait_calls: 0 };
            let returned = handle.retain_resource(Box::new(42u32));
            assert!(returned.is_some());
        }
    }

    mod adopt_orphan_on_drop {
        use super::*;

        struct SimChild;
        impl ManagedChildPort for SimChild {
            fn poll_leader_state(&mut self) -> std::io::Result<LeaderPollStatus> {
                Ok(LeaderPollStatus::Running)
            }
            fn try_wait_exit(&mut self) -> std::io::Result<Option<ProcessExit>> {
                Ok(None)
            }
            fn kill_process_group(&mut self) -> std::io::Result<GroupKillOutcome> {
                Err(std::io::Error::other("sim unkillable"))
            }
            fn kill_direct_child(&mut self) -> std::io::Result<()> {
                Ok(())
            }
            fn adopt_orphan_on_drop(&self) -> bool {
                false
            }
        }
        struct SimCtrl;
        impl ProcessControlPort for SimCtrl {
            type Child = SimChild;
            fn spawn_child(
                &mut self,
                _spec: &CommandSpec,
                _env_policy: &ChildEnvPolicy,
            ) -> std::io::Result<Self::Child> {
                Ok(SimChild)
            }
            fn start_stdin(
                &mut self,
                _child: &mut Self::Child,
                _stdin: &CommandStdin,
            ) -> std::io::Result<Option<ChildStdinStream>> {
                Ok(None)
            }
            fn start_stdout(
                &mut self,
                _child: &mut Self::Child,
            ) -> std::io::Result<Option<ChildOutputStream>> {
                Ok(None)
            }
            fn start_stderr(
                &mut self,
                _child: &mut Self::Child,
            ) -> std::io::Result<Option<ChildOutputStream>> {
                Ok(None)
            }
        }

        #[test]
        fn default_returns_true_for_real_handles_and_false_for_non_adopting_std_handle() {
            let handle = DefaultStopHandle { try_wait_calls: 0 };
            assert!(handle.adopt_orphan_on_drop());
            if let Some(spec) = sample_spec("sim-no-orphan", &[], "") {
                let mut runner = StdProcessRunner::with_clock_control_and_timeout(
                    Arc::new(ManualClock::new()),
                    SimCtrl,
                    CliTimeoutSecs::const_new::<1>(),
                );
                if let Ok(spawned) = runner.spawn(&spec) {
                    assert!(!spawned.adopt_orphan_on_drop());
                }
                // Synchronous run() hitting timeout + unconfirmed kill must return promptly without spawning an orphan thread.
                let err = runner.run_with_budget(&spec, CliTimeoutSecs::const_new::<1>(), 1);
                assert!(matches!(err, Err(ProcessError::UnconfirmedTermination(_))));
            }
        }
    }
}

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

mod liveness_policy {
    use super::super::{
        BoxedSpawnedProcess, ChildEnvPolicy, ChildOutputStream, CliTimeoutSecs, CommandArgs,
        CommandSpec, CommandStdin, DEFAULT_LIVENESS_TIMEOUT_SECS, LivenessPolicy, LivenessState,
        LivenessTimeoutSecs, MAX_LIVENESS_TIMEOUT_SECS, ProcessError, ProcessOutput, ProgramName,
        SpawnedProcess, StreamSlots, build_std_command_with_env,
    };

    #[test]
    fn evaluates_active_stalled_and_hard_timed_out_precedence_and_bounds() {
        use core::str::FromStr as _;
        use verin::ClosedSet as _;

        let default_live = LivenessTimeoutSecs::default();
        assert_eq!(default_live.as_u16(), DEFAULT_LIVENESS_TIMEOUT_SECS);
        assert_eq!(default_live.as_duration(), core::time::Duration::from_secs(120));
        assert_eq!(LivenessTimeoutSecs::MAX.as_u16(), MAX_LIVENESS_TIMEOUT_SECS);
        assert_eq!(LivenessTimeoutSecs::from_str("120"), Ok(default_live));
        assert!(LivenessTimeoutSecs::from_str("0").is_err());
        let encoded_live = serde_json::to_string(&default_live).ok();
        assert_eq!(
            encoded_live
                .as_deref()
                .and_then(|s| serde_json::from_str::<LivenessTimeoutSecs>(s).ok()),
            Some(default_live)
        );
        assert!(serde_json::from_str::<LivenessTimeoutSecs>("0").is_err());
        assert!(serde_json::from_str::<LivenessTimeoutSecs>("\"120\"").is_err());

        for (idx, &state) in LivenessState::members().iter().enumerate() {
            assert_eq!(state.index(), idx);
            assert_eq!(*state.refined_index().as_inner(), idx);
            assert_eq!(LivenessState::verus_from_index(idx), Some(state));
            assert_eq!(LivenessState::verus_parse_bytes(state.as_str().as_bytes()), Some(state));
            assert_eq!(LivenessState::from_str(state.as_str()), Ok(state));
            assert_eq!(state.to_string(), state.as_str());
            let encoded = serde_json::to_string(&state).ok();
            assert_eq!(
                encoded.as_deref().and_then(|s| serde_json::from_str::<LivenessState>(s).ok()),
                Some(state)
            );
        }
        assert_eq!(LivenessState::verus_from_index(3), None);
        assert!(LivenessState::parse("unknown").is_err());
        assert!(serde_json::from_str::<LivenessState>("\"unknown\"").is_err());
        assert!(serde_json::from_str::<LivenessState>("123").is_err());

        let hard = CliTimeoutSecs::const_new::<10>();
        let live = LivenessTimeoutSecs::const_new::<3>();
        let policy = LivenessPolicy::new(hard, Some(live));
        assert_eq!(policy.hard_timeout(), hard);
        assert_eq!(policy.liveness_timeout(), Some(live));
        assert_eq!(policy.effective_liveness_ms(), Some(3_000));
        assert_eq!(policy.evaluate_elapsed_ms(2_999, 2_999), LivenessState::Active);
        assert_eq!(policy.evaluate_elapsed_ms(5_000, 3_000), LivenessState::Stalled);
        assert_eq!(policy.evaluate_elapsed_ms(10_000, 0), LivenessState::HardTimedOut);
        assert_eq!(policy.evaluate_elapsed_ms(10_000, 5_000), LivenessState::HardTimedOut);

        let clamped = LivenessPolicy::new(
            CliTimeoutSecs::const_new::<2>(),
            Some(LivenessTimeoutSecs::const_new::<5>()),
        );
        assert_eq!(clamped.effective_liveness_ms(), Some(2_000));

        let no_liveness = LivenessPolicy::new(hard, None);
        assert_eq!(no_liveness.effective_liveness_ms(), None);
        assert_eq!(no_liveness.evaluate_elapsed_ms(9_999, 9_999), LivenessState::Active);
        assert_eq!(no_liveness.evaluate_elapsed_ms(10_000, 0), LivenessState::HardTimedOut);
    }

    struct ZeroHandle;

    impl SpawnedProcess for ZeroHandle {
        fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
            Ok(None)
        }

        fn kill(&mut self) -> Result<(), ProcessError> {
            Ok(())
        }
    }

    #[test]
    fn build_std_command_injects_build_cache_env_and_tracks_observed_bytes() {
        use std::ffi::OsString;

        let spec = CommandSpec {
            program: ProgramName::AGY,
            args: CommandArgs::empty(),
            stdin: CommandStdin::empty(),
            working_dir: None,
        };
        let policy = ChildEnvPolicy::minimal()
            .with_build_cache(crate::env_policy::SharedBuildCacheMode::Sccache);
        let cmd = build_std_command_with_env(
            &spec,
            &policy,
            vec![(OsString::from("OPENAI_API_KEY"), OsString::from("secret"))],
        );
        let envs: Vec<(String, Option<String>)> = cmd
            .get_envs()
            .map(|(k, v)| {
                (k.to_string_lossy().into_owned(), v.map(|x| x.to_string_lossy().into_owned()))
            })
            .collect();
        assert!(envs.iter().any(|(k, v)| k == "RUSTC_WRAPPER" && v.as_deref() == Some("sccache")));
        assert!(!envs.iter().any(|(k, _)| k == "OPENAI_API_KEY"));

        let boxed = BoxedSpawnedProcess::new(Box::new(ZeroHandle));
        assert_eq!(boxed.observed_output_bytes(), 0);

        let (tx, stream) = ChildOutputStream::paired();
        assert!(tx.send_bytes(b"hello".to_vec()));
        let mut slots = StreamSlots {
            stdin: None,
            stdout: Some(stream.into_slot()),
            stderr: Some(ChildOutputStream::ready(b"err".to_vec()).into_slot()),
        };
        assert!(slots.poll_all().is_ok());
        assert_eq!(slots.observed_output_bytes(), 8);
    }
}

/// The launcher runs for real here. Only the cgroup filesystem is a fake: plain
/// files in a temporary directory, so these tests also run on macOS.
#[cfg(unix)]
mod spawn_in_cgroup_leaf {
    use std::io;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::super::ports::spawn_in_cgroup_leaf_with_env;
    use super::super::spawn_in_cgroup_leaf;
    use super::*;
    use crate::cgroup::{
        CgroupControlFile, CgroupLeafName, CgroupV2Fs, CgroupV2Leaf, CgroupV2Root,
    };

    static NEXT_ROOT: AtomicU64 = AtomicU64::new(0);

    struct TempRoot(PathBuf);

    impl TempRoot {
        fn new() -> Option<Self> {
            let seq = NEXT_ROOT.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir()
                .join(format!("symbiote-cgroup-launch-{}-{seq}", std::process::id()));
            std::fs::create_dir(&path).ok()?;
            Some(Self(path))
        }

        fn leaf(&self, procs: ProcsFile) -> Option<CgroupV2Leaf<PlainFileFs>> {
            let root = CgroupV2Root::try_new(self.0.to_str()?).ok()?;
            let name = CgroupLeafName::try_new("leaf").ok()?;
            CgroupV2Leaf::prepare(&root, &name, PlainFileFs(procs)).ok()
        }
    }

    impl Drop for TempRoot {
        fn drop(&mut self) {
            drop(std::fs::remove_dir_all(&self.0));
        }
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum ProcsFile {
        Writable,
        /// Accepts the write but never lists a member.
        Discards,
        /// Rejects the write.
        Rejects,
    }

    struct PlainFileFs(ProcsFile);

    impl CgroupV2Fs for PlainFileFs {
        fn create_leaf_dir(&self, leaf_dir: &Path) -> io::Result<()> {
            std::fs::create_dir(leaf_dir)?;
            let procs = leaf_dir.join("cgroup.procs");
            match self.0 {
                ProcsFile::Writable => std::fs::write(procs, "")?,
                ProcsFile::Discards => std::os::unix::fs::symlink("/dev/null", procs)?,
                ProcsFile::Rejects => std::fs::create_dir(procs)?,
            }
            std::fs::write(leaf_dir.join("cgroup.kill"), "")
        }

        fn remove_leaf_dir(&self, leaf_dir: &Path) -> io::Result<()> {
            std::fs::remove_dir_all(leaf_dir)
        }

        fn control_file_exists(&self, leaf_dir: &Path, file: CgroupControlFile) -> bool {
            leaf_dir.join(file.file_name()).exists()
        }

        fn write_control_file(
            &self,
            leaf_dir: &Path,
            file: CgroupControlFile,
            bytes: &[u8],
        ) -> io::Result<()> {
            std::fs::write(leaf_dir.join(file.file_name()), bytes)
        }

        fn read_control_file(
            &self,
            leaf_dir: &Path,
            file: CgroupControlFile,
        ) -> io::Result<String> {
            std::fs::read_to_string(leaf_dir.join(file.file_name()))
        }
    }

    #[test]
    fn provider_starts_inside_the_leaf_with_its_own_pid_and_arguments() {
        let checked = (|| {
            let root = TempRoot::new()?;
            let leaf = root.leaf(ProcsFile::Writable)?;
            let procs = leaf.procs_path();
            // The provider's first action is to read the leaf membership.
            let spec = sample_spec(
                "sh",
                &[
                    "-c",
                    "read -r m < \"$1\"; printf '%s|%s|%s|%s|%s|' \"$m\" \"$$\" \"$2\" \"$3\" \"$(pwd -P)\"; cat",
                    "provider",
                    procs.to_str()?,
                    "two words; $(false)",
                    "",
                ],
                "",
            )?;
            let work = std::fs::canonicalize(&root.0).ok()?;
            let spec = CommandSpec {
                working_dir: WorkingDir::try_new(work.to_str()?.to_owned()).ok(),
                ..spec
            };
            let (mut child, leaf) =
                spawn_in_cgroup_leaf(&spec, &ChildEnvPolicy::minimal(), leaf).ok()?;
            let pid = child.id();
            std::io::Write::write_all(&mut child.stdin.take()?, b"from stdin").ok()?;
            let out = child.wait_with_output().ok()?;
            assert_eq!(
                String::from_utf8_lossy(&out.stdout),
                format!("{pid}|{pid}|two words; $(false)||{}|from stdin", work.display())
            );
            assert!(out.status.success());
            assert_eq!(leaf.containment_tier(), ContainmentTier::FullContainment);
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn provider_never_runs_when_the_leaf_cannot_be_entered() {
        for procs in [ProcsFile::Rejects, ProcsFile::Discards] {
            let checked = (|| {
                let root = TempRoot::new()?;
                let leaf = root.leaf(procs)?;
                let ran = root.0.join("ran");
                let spec = sample_spec("/bin/sh", &["-c", ": > \"$1\"", "p", ran.to_str()?], "")?;
                let (child, _leaf) =
                    spawn_in_cgroup_leaf(&spec, &ChildEnvPolicy::minimal(), leaf).ok()?;
                let out = child.wait_with_output().ok()?;
                assert_eq!(out.status.code(), Some(125));
                assert!(String::from_utf8_lossy(&out.stderr).contains("provider not started"));
                assert!(!ran.exists());
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }

    #[test]
    fn variables_that_run_code_in_the_launcher_are_refused() {
        for name in ["LD_PRELOAD", "SHELLOPTS"] {
            let mut command = std::process::Command::new("/bin/sh");
            let _ = command.env_clear().env("PATH", "/bin");
            assert!(super::super::ports::refuse_launcher_injection(&command).is_ok());
            let _ = command.env(name, "x");
            assert!(
                super::super::ports::refuse_launcher_injection(&command)
                    .is_err_and(|err| err.to_string().contains(name))
            );
        }
    }

    #[test]
    fn missing_provider_is_a_spawn_error_and_removes_the_leaf() {
        for program in ["symbiote-no-such-program", "/nonexistent/symbiote", "/etc/hosts", "/etc"] {
            let checked = (|| {
                let root = TempRoot::new()?;
                let leaf = root.leaf(ProcsFile::Writable)?;
                let leaf_dir = leaf.leaf_dir().to_path_buf();
                let spec = sample_spec(program, &[], "")?;
                let spawned = spawn_in_cgroup_leaf(&spec, &ChildEnvPolicy::minimal(), leaf);
                assert_eq!(spawned.err()?.kind(), io::ErrorKind::NotFound);
                assert!(!leaf_dir.exists());
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }

    #[test]
    fn a_forwarded_variable_that_steers_the_launcher_is_a_spawn_error() {
        let checked = (|| {
            let root = TempRoot::new()?;
            let leaf = root.leaf(ProcsFile::Writable)?;
            let leaf_dir = leaf.leaf_dir().to_path_buf();
            let policy = ChildEnvPolicy::minimal()
                .try_with_operational_var(OperationalEnvVarName::try_new("LD_PRELOAD").ok()?)
                .ok()?;
            let parent_env = vec![("LD_PRELOAD".into(), "/tmp/evil.so".into())];
            let spec = sample_spec("/bin/sh", &["-c", ":"], "")?;
            let refused = spawn_in_cgroup_leaf_with_env(&spec, &policy, leaf, parent_env).err()?;
            assert_eq!(refused.kind(), io::ErrorKind::InvalidInput);
            assert!(refused.to_string().contains("LD_PRELOAD"), "{refused}");
            assert!(!leaf_dir.exists());
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn a_used_leaf_or_a_missing_working_directory_is_a_spawn_error() {
        let checked = (|| {
            let policy = ChildEnvPolicy::minimal();
            let spec = sample_spec("/bin/sh", &["-c", ":"], "")?;
            let root = TempRoot::new()?;
            let mut used = root.leaf(ProcsFile::Writable)?;
            assert!(used.enter_by_launcher().is_ok());
            let refused = spawn_in_cgroup_leaf(&spec, &policy, used).err()?;
            assert!(refused.to_string().contains("cannot launch into leaf"), "{refused}");

            let root = TempRoot::new()?;
            let leaf = root.leaf(ProcsFile::Writable)?;
            let leaf_dir = leaf.leaf_dir().to_path_buf();
            let missing = root.0.join("missing").to_str()?.to_owned();
            let spec = CommandSpec { working_dir: WorkingDir::try_new(missing).ok(), ..spec };
            assert!(spec.working_dir.is_some());
            let failed = spawn_in_cgroup_leaf(&spec, &policy, leaf).err()?;
            assert_eq!(failed.kind(), io::ErrorKind::NotFound);
            assert!(!leaf_dir.exists());
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }
}

#[cfg(unix)]
mod select_contained_runner {
    use super::super::{CONTAINMENT_PROBE_TIMEOUT, OsManagedChild, probe_full_containment};
    use super::*;
    use symbiote_runtime::SystemClock;

    /// Runs the real self-test command but reports a scripted tier.
    struct TieredControl {
        os: OsProcessControl,
        tier: ContainmentTier,
        spawns: bool,
        exit: Option<ProcessExit>,
    }

    struct TieredChild {
        os: OsManagedChild,
        tier: ContainmentTier,
        exit: Option<ProcessExit>,
    }

    impl ManagedChildPort for TieredChild {
        fn poll_leader_state(&mut self) -> std::io::Result<LeaderPollStatus> {
            self.os.poll_leader_state()
        }
        fn try_wait_exit(&mut self) -> std::io::Result<Option<ProcessExit>> {
            Ok(self.os.try_wait_exit()?.map(|exit| self.exit.unwrap_or(exit)))
        }
        fn kill_process_group(&mut self) -> std::io::Result<GroupKillOutcome> {
            self.os.kill_process_group()
        }
        fn kill_direct_child(&mut self) -> std::io::Result<()> {
            self.os.kill_direct_child()
        }
        fn probe_group_has_only_zombies(&mut self) -> std::io::Result<bool> {
            self.os.probe_group_has_only_zombies()
        }
        fn probe_group_stopped(&mut self) -> std::io::Result<GroupProbeStatus> {
            self.os.probe_group_stopped()
        }
        fn probe_reaped_group_absent(&mut self) -> std::io::Result<bool> {
            self.os.probe_reaped_group_absent()
        }
        fn containment_tier(&self) -> ContainmentTier {
            self.tier
        }
    }

    impl ProcessControlPort for TieredControl {
        type Child = TieredChild;

        fn spawn_child(
            &mut self,
            spec: &CommandSpec,
            env_policy: &ChildEnvPolicy,
        ) -> std::io::Result<TieredChild> {
            if !self.spawns {
                return Err(std::io::Error::other("no leaf"));
            }
            Ok(TieredChild {
                os: self.os.spawn_child(spec, env_policy)?,
                tier: self.tier,
                exit: self.exit,
            })
        }
        fn start_stdin(
            &mut self,
            child: &mut TieredChild,
            stdin: &CommandStdin,
        ) -> std::io::Result<Option<ChildStdinStream>> {
            self.os.start_stdin(&mut child.os, stdin)
        }
        fn start_stdout(
            &mut self,
            child: &mut TieredChild,
        ) -> std::io::Result<Option<ChildOutputStream>> {
            self.os.start_stdout(&mut child.os)
        }
        fn start_stderr(
            &mut self,
            child: &mut TieredChild,
        ) -> std::io::Result<Option<ChildOutputStream>> {
            self.os.start_stderr(&mut child.os)
        }
    }

    type TieredRunner = StdProcessRunner<SystemClock, TieredControl>;

    fn candidate(tier: ContainmentTier, spawns: bool, exit: Option<ProcessExit>) -> TieredRunner {
        let control = TieredControl { os: OsProcessControl::new(), tier, spawns, exit };
        StdProcessRunner::with_clock_and_control(SystemClock::new(), control)
    }

    #[test]
    fn keeps_only_a_candidate_that_proved_full_containment() {
        let full = ContainmentTier::FullContainment;
        let mut kept = candidate(full, true, None);
        assert!(probe_full_containment(&mut kept));
        assert_ne!(kept.timeout(), CONTAINMENT_PROBE_TIMEOUT);

        let failed = ProcessExit::Exited(ExitCode::const_new::<125>());
        for mut refused in [
            candidate(ContainmentTier::ProcessGroupOnly, true, None),
            candidate(full, false, None),
            candidate(full, true, Some(failed)),
            candidate(full, true, Some(ProcessExit::Signaled)),
        ] {
            assert!(!probe_full_containment(&mut refused));
        }
    }

    #[test]
    fn a_root_that_is_no_cgroup_directory_is_not_used() {
        let root = crate::cgroup::CgroupV2Root::try_new("/nonexistent/symbiote-cgroup").ok();
        assert!(root.is_some());
        let runner = StdProcessRunner::with_containment_root(SystemClock::new(), root);
        assert_eq!(runner, StdProcessRunner::new());
        assert_eq!(runner.containment_tier(), ContainmentTier::ProcessGroupOnly);
    }

    #[test]
    fn detected_runner_keeps_the_default_configuration() {
        let detected = StdProcessRunner::with_detected_containment(SystemClock::new());
        assert_eq!(detected.timeout(), StdProcessRunner::new().timeout());
        if cfg!(not(target_os = "linux")) {
            assert_eq!(detected, StdProcessRunner::new());
        }
    }
}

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
mod panicking_ports {
    use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use crate::runner::{
        ActiveChild, ChildOutputSender, ChildReapState, ManagedLifecycle, ManagedProcess,
        POST_EXIT_STREAM_DRAIN_GRACE_MS, StdSpawnedProcess, StreamSlots, without_unwinding,
    };

    use super::*;

    const NEVER: usize = 0;
    const ALWAYS: usize = usize::MAX;

    /// Panics at the nth call from now on, at each call, or never.
    #[derive(Debug, Clone, Default)]
    struct Fuse(Arc<AtomicUsize>);

    impl Fuse {
        fn set(&self, nth: usize) {
            self.0.store(nth, Ordering::Release);
        }

        fn is_spent(&self) -> bool {
            self.0.load(Ordering::Acquire) == NEVER
        }

        fn call(&self) {
            let left = self.0.load(Ordering::Acquire);
            if left != NEVER && left != ALWAYS {
                self.set(left - 1);
            }
            if left == 1 || left == ALWAYS {
                resume_unwind(Box::new("planted panic of a port"));
            }
        }
    }

    #[derive(Debug, Clone)]
    struct FusedClock(Fuse);

    impl ClockPort for FusedClock {
        fn now(&self) -> MonotonicInstant {
            self.0.call();
            MonotonicInstant::ZERO
        }

        fn sleep(&self, _duration: Duration) {
            self.0.call();
        }
    }

    #[derive(Debug, Clone)]
    struct FusedChild {
        fuse: Fuse,
        kills: Arc<AtomicUsize>,
        leader: LeaderPollStatus,
        group: GroupProbeStatus,
        exit: Option<ProcessExit>,
        /// How often the process was asked for an exit that it had already given.
        asked_after_reap: Arc<AtomicUsize>,
        reaped: bool,
        /// What the process group says after its leader was reaped.
        absent: bool,
        /// From now on nothing of the process is left.
        stops: Arc<AtomicBool>,
        finalized: Arc<AtomicBool>,
        /// Writes to its output at a kill, and counts how often someone still listened.
        output: Option<ChildOutputSender>,
        heard: Arc<AtomicUsize>,
    }

    impl FusedChild {
        fn new(fuse: &Fuse, leader: LeaderPollStatus, group: GroupProbeStatus) -> Self {
            Self {
                fuse: fuse.clone(),
                kills: Arc::default(),
                leader,
                group,
                exit: Some(ProcessExit::SUCCESS),
                asked_after_reap: Arc::default(),
                absent: true,
                reaped: false,
                stops: Arc::default(),
                finalized: Arc::default(),
                output: None,
                heard: Arc::default(),
            }
        }

        fn check_not_reaped(&self) {
            if self.reaped {
                let _ = self.asked_after_reap.fetch_add(1, Ordering::AcqRel);
            }
        }
    }

    impl ManagedChildPort for FusedChild {
        fn containment_tier(&self) -> ContainmentTier {
            self.fuse.call();
            ContainmentTier::ProcessGroupOnly
        }

        fn session_escape_status(&self) -> SessionEscapeStatus {
            self.fuse.call();
            SessionEscapeStatus::UnverifiedProcessGroupOnly
        }

        fn poll_leader_state(&mut self) -> std::io::Result<LeaderPollStatus> {
            self.fuse.call();
            self.check_not_reaped();
            self.reaped = matches!(self.leader, LeaderPollStatus::Reaped(_));
            Ok(self.leader)
        }

        fn try_wait_exit(&mut self) -> std::io::Result<Option<ProcessExit>> {
            self.fuse.call();
            self.check_not_reaped();
            let exit = self
                .exit
                .or_else(|| self.stops.load(Ordering::Acquire).then_some(ProcessExit::SUCCESS));
            self.reaped = exit.is_some();
            Ok(exit)
        }

        fn kill_process_group(&mut self) -> std::io::Result<GroupKillOutcome> {
            self.fuse.call();
            let _ = self.kills.fetch_add(1, Ordering::AcqRel);
            if self.output.as_ref().is_some_and(|output| output.send_bytes(vec![b'a'])) {
                let _ = self.heard.fetch_add(1, Ordering::AcqRel);
            }
            Ok(GroupKillOutcome::Signaled)
        }

        fn kill_direct_child(&mut self) -> std::io::Result<()> {
            self.fuse.call();
            Ok(())
        }

        fn probe_group_stopped(&mut self) -> std::io::Result<GroupProbeStatus> {
            self.fuse.call();
            if self.stops.load(Ordering::Acquire) {
                return Ok(GroupProbeStatus::NoLiveMembers);
            }
            Ok(self.group)
        }

        fn probe_reaped_group_absent(&mut self) -> std::io::Result<bool> {
            self.fuse.call();
            Ok(self.absent || self.stops.load(Ordering::Acquire))
        }

        fn adopt_orphan_on_drop(&self) -> bool {
            self.fuse.call();
            true
        }

        fn finalize_containment(&mut self) -> std::io::Result<()> {
            self.fuse.call();
            self.finalized.store(true, Ordering::Release);
            Ok(())
        }
    }

    type FusedProcess = ManagedProcess<FusedChild, FusedClock>;
    type Step = fn(&mut FusedProcess);

    fn managed(child: FusedChild, deadline_ms: u64) -> FusedProcess {
        ManagedProcess {
            clock: FusedClock(child.fuse.clone()),
            lifecycle: ManagedLifecycle::Active(ActiveChild::running(child)),
            streams: StreamSlots::empty(),
            deadline: MonotonicInstant::from_millis(deadline_ms),
            timeout: CliTimeoutSecs::DEFAULT,
            post_exit_grace_ms: POST_EXIT_STREAM_DRAIN_GRACE_MS,
            leader_probe_interval_ms: 0,
            last_leader_probe: None,
        }
    }

    /// Run `step`, and let each call that it makes panic in turn.
    fn keeps_the_child_at_each_panic(child: &FusedChild, deadline_ms: u64, step: Step) -> usize {
        for nth in 1.. {
            let mut process = managed(child.clone(), deadline_ms);
            child.finalized.store(false, Ordering::Release);
            child.fuse.set(nth);
            let ended = catch_unwind(AssertUnwindSafe(|| step(&mut process)));
            if !child.fuse.is_spent() {
                child.fuse.set(NEVER);
                assert!(ended.is_ok());
                return nth;
            }
            assert!(ended.is_err());
            let is_kept = match &process.lifecycle {
                ManagedLifecycle::Active(_) => true,
                // The panic came after the end was confirmed, so the child must have ended.
                ManagedLifecycle::Draining { .. } | ManagedLifecycle::Confirmed { .. } => {
                    child.finalized.load(Ordering::Acquire)
                }
                ManagedLifecycle::OrphanAdopted => false,
            };
            assert!(is_kept, "call {nth} of {child:?} lost the child");
            // Nothing panics any more, so the same struct can still end the child.
            child.stops.store(true, Ordering::Release);
            assert_eq!(process.kill(), Ok(()));
            assert!(process.poll_stop_status().is_confirmed());
            child.stops.store(false, Ordering::Release);
            assert_eq!(
                child.asked_after_reap.load(Ordering::Acquire),
                0,
                "call {nth} of {child:?} forgot that the leader was reaped"
            );
        }
        0
    }

    #[test]
    fn child_stays_in_the_struct_at_each_call_that_panics() {
        let steps: [(u64, Step); 5] = [
            (60_000, |process| drop(process.try_wait())),
            (0, |process| drop(process.try_wait())),
            (60_000, |process| drop(process.kill())),
            (60_000, |process| drop(process.poll_stop_status())),
            (60_000, |process| drop(process.poll_stop_status_after_kill_exhaustion())),
        ];
        let leaders = [
            LeaderPollStatus::Running,
            LeaderPollStatus::ExitedUnreaped,
            LeaderPollStatus::Reaped(ProcessExit::SUCCESS),
        ];
        let groups = [
            GroupProbeStatus::NoLiveMembers,
            GroupProbeStatus::LiveMembersRemain,
            GroupProbeStatus::RestrictedVisibility,
        ];
        for (deadline_ms, step) in steps {
            let mut calls = 0;
            for leader in leaders {
                for group in groups {
                    for exit in [None, Some(ProcessExit::SUCCESS)] {
                        let child =
                            FusedChild { exit, ..FusedChild::new(&Fuse::default(), leader, group) };
                        calls += keeps_the_child_at_each_panic(&child, deadline_ms, step);
                    }
                }
            }
            assert!(calls > leaders.len() * groups.len() * 2, "no call was made to panic");
        }
    }

    #[test]
    fn leader_that_was_reaped_before_a_panic_is_not_asked_again() {
        let fuse = Fuse::default();
        let leader = LeaderPollStatus::Reaped(ProcessExit::SUCCESS);
        let mut process =
            managed(FusedChild::new(&fuse, leader, GroupProbeStatus::NoLiveMembers), 60_000);
        // The clock is read twice, then the leader is polled, and the next read panics.
        fuse.set(4);
        assert!(catch_unwind(AssertUnwindSafe(|| process.try_wait())).is_err());
        if let ManagedLifecycle::Active(active) = &mut process.lifecycle {
            active.child.leader = LeaderPollStatus::Running;
        }
        assert!(matches!(process.try_wait(), Ok(Some(_))));
    }

    /// Panics again when it is dropped.
    struct PanicsOnDrop(Arc<AtomicUsize>);

    impl Drop for PanicsOnDrop {
        fn drop(&mut self) {
            let _ = self.0.fetch_add(1, Ordering::AcqRel);
            resume_unwind(Box::new("planted panic of a payload"));
        }
    }

    #[test]
    fn panic_in_the_drop_of_a_caught_payload_is_caught_too() {
        let drops = Arc::new(AtomicUsize::new(0));
        let payload = PanicsOnDrop(Arc::clone(&drops));
        assert_eq!(without_unwinding(move || resume_unwind(Box::new(payload))), None::<()>);
        assert_eq!(drops.load(Ordering::Acquire), 1);
        assert_eq!(without_unwinding(|| 1), Some(1));
    }

    /// An exited leader whose group is probed for longer than the time of the output.
    struct SlowProbe {
        clock: Arc<ManualClock>,
        leader: LeaderPollStatus,
        /// Called during the probe, before the clock moves on.
        during_probe: Box<dyn FnMut() + Send>,
    }

    impl ManagedChildPort for SlowProbe {
        fn poll_leader_state(&mut self) -> std::io::Result<LeaderPollStatus> {
            Ok(self.leader)
        }
        fn try_wait_exit(&mut self) -> std::io::Result<Option<ProcessExit>> {
            Ok(Some(ProcessExit::SUCCESS))
        }
        fn kill_process_group(&mut self) -> std::io::Result<GroupKillOutcome> {
            Ok(GroupKillOutcome::Signaled)
        }
        fn kill_direct_child(&mut self) -> std::io::Result<()> {
            Ok(())
        }
        fn probe_group_stopped(&mut self) -> std::io::Result<GroupProbeStatus> {
            (self.during_probe)();
            let _ = self.clock.advance_millis(POST_EXIT_STREAM_DRAIN_GRACE_MS + 50);
            Ok(GroupProbeStatus::NoLiveMembers)
        }
        fn probe_reaped_group_absent(&mut self) -> std::io::Result<bool> {
            Ok(true)
        }
        fn finalize_containment(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// The whole process stops after the exit was seen, before the reader read anything. The
    /// answer is in a real pipe, which a descendant may still hold open. When the reader gets time
    /// after the time for the output is over, it may still read all of it.
    #[cfg(unix)]
    #[test]
    fn whole_answer_in_the_pipe_counts_when_its_reader_comes_after_a_pause() {
        use std::io::Write as _;

        use crate::runner::output_reader::{LeaderExit, read_watched_stream_chunks};
        use crate::runner::streams::OutputStreamSlot;

        const WHOLE: &[u8] = b"Delete nothing but the old logs";

        struct Exited;
        impl ManagedChildPort for Exited {
            fn poll_leader_state(&mut self) -> std::io::Result<LeaderPollStatus> {
                Ok(LeaderPollStatus::ExitedUnreaped)
            }
            fn try_wait_exit(&mut self) -> std::io::Result<Option<ProcessExit>> {
                Ok(Some(ProcessExit::SUCCESS))
            }
            fn kill_process_group(&mut self) -> std::io::Result<GroupKillOutcome> {
                Ok(GroupKillOutcome::Signaled)
            }
            fn kill_direct_child(&mut self) -> std::io::Result<()> {
                Ok(())
            }
            fn probe_group_stopped(&mut self) -> std::io::Result<GroupProbeStatus> {
                Ok(GroupProbeStatus::NoLiveMembers)
            }
        }

        for descendant_holds_the_pipe in [true, false] {
            let (pipe, mut writer) = std::io::pipe().expect("a pipe");
            writer.write_all(WHOLE).expect("room in the pipe");
            let held = descendant_holds_the_pipe.then_some(writer);
            let exit = LeaderExit::default();
            let watch = exit.watch();
            let (tx, rx) = std::sync::mpsc::channel();
            let clock = Arc::new(ManualClock::new());
            let mut process = ManagedProcess {
                lifecycle: ManagedLifecycle::Active(ActiveChild::running(Exited)),
                streams: StreamSlots {
                    stdin: None,
                    stdout: Some(OutputStreamSlot::watched(rx, exit)),
                    stderr: None,
                },
                clock: Arc::clone(&clock),
                deadline: MonotonicInstant::from_millis(60_000),
                timeout: CliTimeoutSecs::DEFAULT,
                post_exit_grace_ms: POST_EXIT_STREAM_DRAIN_GRACE_MS,
                leader_probe_interval_ms: 0,
                last_leader_probe: None,
            };
            assert_eq!(process.try_wait(), Ok(None));
            let _ = clock.advance_millis(POST_EXIT_STREAM_DRAIN_GRACE_MS + 50);
            // The runner gets time first, and looks twice before the reader has read anything.
            assert_eq!(process.try_wait(), Ok(None));
            assert_eq!(process.try_wait(), Ok(None));
            let reader = thread::spawn(move || {
                read_watched_stream_chunks(pipe, 1_024, &tx, &watch);
            });
            let since = Instant::now();
            let end = loop {
                assert!(since.elapsed() < Duration::from_secs(30), "the reader did not come");
                if let Some(end) = process.try_wait().transpose() {
                    break end;
                }
                thread::sleep(Duration::from_millis(1));
            };
            assert_eq!(end.map(|output| output.stdout), Ok(String::from_utf8_lossy(WHOLE).into()));
            drop(held);
            reader.join().expect("the reader ends");
        }
    }

    /// The readers are told of the exit before the group is probed, so a slow probe can't use up
    /// the time of the output.
    #[test]
    fn readers_are_told_before_a_slow_probe_of_the_group() {
        use crate::runner::output_reader::{LeaderExit, ReadyPipe, read_watched_stream_chunks};
        use crate::runner::streams::{OutputStreamSlot, StreamChunk};

        /// Nothing is there, and the stream stays open.
        struct Empty;

        impl std::io::Read for Empty {
            fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
                Err(std::io::Error::other("read without output"))
            }
        }

        impl ReadyPipe for Empty {
            fn is_ready(&self, wait_ms: u8) -> std::io::Result<bool> {
                thread::sleep(Duration::from_millis(wait_ms.into()));
                Ok(false)
            }
        }

        let leaders =
            [LeaderPollStatus::ExitedUnreaped, LeaderPollStatus::Reaped(ProcessExit::SUCCESS)];
        for leader in leaders {
            let exit = LeaderExit::default();
            let watch = exit.watch();
            let (read, from_reader) = std::sync::mpsc::channel();
            let reader =
                thread::spawn(move || read_watched_stream_chunks(Empty, 1_024, &read, &watch));
            let (tx, rx) = std::sync::mpsc::channel();
            assert!(tx.send(StreamChunk::Data(b"answer".to_vec())).is_ok());
            let clock = Arc::new(ManualClock::new());
            // Only a reader that was told by now can send its mark in time. `tx` stays here, as
            // the reader thread would keep it.
            let forward = tx.clone();
            let during_probe = Box::new(move || {
                if let Ok(mark) = from_reader.recv_timeout(Duration::from_secs(10)) {
                    drop(forward.send(mark));
                }
            });
            let child = SlowProbe { clock: Arc::clone(&clock), leader, during_probe };
            let mut process = ManagedProcess {
                lifecycle: ManagedLifecycle::Active(ActiveChild::running(child)),
                streams: StreamSlots {
                    stdin: None,
                    stdout: Some(OutputStreamSlot::watched(rx, exit)),
                    stderr: None,
                },
                clock,
                deadline: MonotonicInstant::from_millis(60_000),
                timeout: CliTimeoutSecs::DEFAULT,
                post_exit_grace_ms: POST_EXIT_STREAM_DRAIN_GRACE_MS,
                leader_probe_interval_ms: 0,
                last_leader_probe: None,
            };
            let output = process.poll_stop_status().into_output();
            assert_eq!(output.map(|output| output.stdout), Some("answer".to_owned()), "{leader:?}");
            drop((process, tx));
            // The stream is gone, so the reader ends.
            let started = Instant::now();
            while !reader.is_finished() {
                assert!(started.elapsed() < Duration::from_secs(10), "the reader still runs");
                thread::sleep(Duration::from_millis(1));
            }
            assert!(reader.join().is_ok());
        }
    }

    /// The kill is the first to see the exit, and something outside the group still holds the
    /// pipe. The reader owns the pipe, as only the runner can give it one.
    #[cfg(unix)]
    #[test]
    fn whole_output_counts_when_a_kill_comes_before_the_first_poll() {
        use std::io::Write as _;

        use crate::{
            ChildEnvPolicy, ChildOutputStream, ChildStdinStream, CommandSpec, CommandStdin,
            ProcessControlPort, ProcessSpawner as _, SpawnedProcess as _, StdProcessRunner,
        };

        const WHOLE: &str = "Delete nothing but the old logs";

        /// A leader that has written everything and exited with 0.
        struct Exited;

        impl ManagedChildPort for Exited {
            fn poll_leader_state(&mut self) -> std::io::Result<LeaderPollStatus> {
                Ok(LeaderPollStatus::ExitedUnreaped)
            }
            fn try_wait_exit(&mut self) -> std::io::Result<Option<ProcessExit>> {
                Ok(Some(ProcessExit::SUCCESS))
            }
            fn kill_process_group(&mut self) -> std::io::Result<GroupKillOutcome> {
                Ok(GroupKillOutcome::Signaled)
            }
            fn kill_direct_child(&mut self) -> std::io::Result<()> {
                Ok(())
            }
            fn probe_group_stopped(&mut self) -> std::io::Result<GroupProbeStatus> {
                Ok(GroupProbeStatus::NoLiveMembers)
            }
        }

        /// Gives its stream to the one child that it starts.
        struct Stdout(Option<ChildOutputStream>);

        impl ProcessControlPort for Stdout {
            type Child = Exited;

            fn spawn_child(
                &mut self,
                _: &CommandSpec,
                _: &ChildEnvPolicy,
            ) -> std::io::Result<Exited> {
                Ok(Exited)
            }
            fn start_stdin(
                &mut self,
                _: &mut Exited,
                _: &CommandStdin,
            ) -> std::io::Result<Option<ChildStdinStream>> {
                Ok(None)
            }
            fn start_stdout(
                &mut self,
                _: &mut Exited,
            ) -> std::io::Result<Option<ChildOutputStream>> {
                Ok(self.0.take())
            }
            fn start_stderr(
                &mut self,
                _: &mut Exited,
            ) -> std::io::Result<Option<ChildOutputStream>> {
                Ok(None)
            }
        }

        let checked = (|| -> Option<()> {
            let (pipe, mut writer) = std::io::pipe().ok()?;
            writer.write_all(WHOLE.as_bytes()).ok()?;
            let control = Stdout(Some(ChildOutputStream::from_pipe(pipe).ok()?));
            let mut runner = StdProcessRunner::with_clock_and_control(
                symbiote_runtime::SystemClock::new(),
                control,
            );
            let spec = CommandSpec {
                program: "cli".parse().ok()?,
                args: crate::CommandArgs::try_new(Vec::new()).ok()?,
                stdin: CommandStdin::empty(),
                working_dir: None,
            };
            let mut handle = runner.spawn(&spec).ok()?;
            let started = Instant::now();
            while handle.kill().is_err() {
                assert!(started.elapsed() < Duration::from_secs(10), "the kill is never confirmed");
                thread::sleep(Duration::from_millis(1));
            }
            let output = handle.poll_stop_status().into_output();
            assert_eq!(output.map(|output| output.stdout), Some(WHOLE.to_owned()));
            drop(writer);
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    /// The time to wait for the output of an exited leader does not start again later.
    #[test]
    fn output_grace_counts_from_the_first_stop_check_that_saw_the_exit() {
        type Process = ManagedProcess<FusedChild, ManualClock>;
        type Row = (LeaderPollStatus, GroupProbeStatus, ChildReapState, fn(&mut Process));
        let asks = |process: &mut Process| {
            assert_eq!(process.poll_stop_status(), ProcessStopStatus::StillRunning);
        };
        let kills = |process: &mut Process| assert!(process.kill().is_err());
        let reaped = LeaderPollStatus::Reaped(ProcessExit::SUCCESS);
        let unreaped = LeaderPollStatus::ExitedUnreaped;
        let restricted = GroupProbeStatus::RestrictedVisibility;
        let rows: [Row; 3] = [
            (reaped, restricted, ChildReapState::GroupKillSentUnreaped, asks),
            (reaped, restricted, ChildReapState::GroupKillSentUnreaped, kills),
            (unreaped, GroupProbeStatus::LiveMembersRemain, ChildReapState::Unreaped, asks),
        ];
        for (leader, group, reap_state, end) in rows {
            let mut child = FusedChild::new(&Fuse::default(), leader, group);
            child.absent = false;
            let stops = Arc::clone(&child.stops);
            let (sender, stdout) = ChildOutputStream::paired();
            assert!(sender.leader_output_was_read());
            let mut process = ManagedProcess {
                lifecycle: ManagedLifecycle::Active(ActiveChild {
                    reap_state,
                    ..ActiveChild::running(child)
                }),
                streams: StreamSlots {
                    stdin: None,
                    stdout: Some(stdout.into_slot()),
                    stderr: None,
                },
                clock: ManualClock::new(),
                deadline: MonotonicInstant::from_millis(60_000),
                timeout: CliTimeoutSecs::DEFAULT,
                post_exit_grace_ms: POST_EXIT_STREAM_DRAIN_GRACE_MS,
                leader_probe_interval_ms: 0,
                last_leader_probe: None,
            };
            end(&mut process);
            stops.store(true, Ordering::Release);
            // The exit was seen at 0. The pauses of the kill after that count too.
            let waited = process.clock.now().as_millis();
            assert!(waited < POST_EXIT_STREAM_DRAIN_GRACE_MS);
            let _ = process.clock.advance_millis(POST_EXIT_STREAM_DRAIN_GRACE_MS - 1 - waited);
            assert_eq!(process.try_wait(), Ok(None));
            // When the grace is over, the run ends although a stream is still open.
            let _ = process.clock.advance_millis(1);
            assert!(matches!(process.try_wait(), Ok(Some(_))));
        }
    }

    #[test]
    fn streams_are_not_started_for_a_child_that_has_stopped() {
        let fuse = Fuse::default();
        let child =
            FusedChild::new(&fuse, LeaderPollStatus::Running, GroupProbeStatus::NoLiveMembers);
        let mut process = managed(child, 60_000);
        for runs in [true, false] {
            let started = process.start_streams(|_, _| Err(std::io::Error::other("started")));
            assert_eq!(started.is_err(), runs);
            assert_eq!(process.lifecycle.as_active().is_some(), runs);
            // A second kill finds nothing to do.
            assert_eq!(process.abort(), Ok(()));
        }
    }

    /// Drop a child that can't be stopped yet, while a panic unwinds and its ports panic again.
    fn is_killed_and_adopted_when_dropped(nth: usize) {
        let fuse = Fuse::default();
        let child =
            FusedChild::new(&fuse, LeaderPollStatus::Running, GroupProbeStatus::LiveMembersRemain);
        let process = StdSpawnedProcess { inner: managed(child.clone(), 60_000) };
        let armed = fuse.clone();
        let unwound = catch_unwind(AssertUnwindSafe(move || {
            let _process = process;
            armed.set(nth);
            resume_unwind(Box::new("planted panic of the caller"));
        }));
        assert!(unwound.is_err());
        assert!(nth == ALWAYS || fuse.is_spent(), "`Drop` made fewer than {nth} calls");

        // Now the orphan reaper can end it, which shows that the child was not lost.
        fuse.set(NEVER);
        child.stops.store(true, Ordering::Release);
        let started = Instant::now();
        while !child.finalized.load(Ordering::Acquire) {
            assert!(started.elapsed() < Duration::from_secs(10), "call {nth} lost the child");
            thread::sleep(Duration::from_millis(1));
        }
        assert!(child.kills.load(Ordering::Acquire) >= 1);
    }

    /// A second panic that leaves `Drop` would abort the program, and this test with it.
    #[test]
    fn drop_during_a_panic_survives_ports_that_panic_again() {
        // The first call asks whether to adopt the child, and the next ones try to end it.
        for nth in 1..12 {
            is_killed_and_adopted_when_dropped(nth);
        }
        is_killed_and_adopted_when_dropped(ALWAYS);
    }

    /// Starts one child, and panics when a stream is started.
    struct PanicsAtStream {
        child: Option<FusedChild>,
        panics_at: usize,
        started: usize,
    }

    impl PanicsAtStream {
        fn start(&mut self) {
            self.started += 1;
            if self.started == self.panics_at {
                resume_unwind(Box::new("planted panic at a stream"));
            }
        }
    }

    impl ProcessControlPort for PanicsAtStream {
        type Child = FusedChild;

        fn spawn_child(
            &mut self,
            _spec: &CommandSpec,
            _env_policy: &ChildEnvPolicy,
        ) -> std::io::Result<Self::Child> {
            self.child.take().ok_or_else(|| std::io::Error::other("no child"))
        }

        fn start_stdin(
            &mut self,
            _child: &mut Self::Child,
            _stdin: &CommandStdin,
        ) -> std::io::Result<Option<ChildStdinStream>> {
            self.start();
            Ok(None)
        }

        fn start_stdout(
            &mut self,
            _child: &mut Self::Child,
        ) -> std::io::Result<Option<ChildOutputStream>> {
            self.start();
            Ok(None)
        }

        fn start_stderr(
            &mut self,
            _child: &mut Self::Child,
        ) -> std::io::Result<Option<ChildOutputStream>> {
            self.start();
            Ok(None)
        }
    }

    #[test]
    fn child_is_killed_when_the_start_of_a_stream_panics() {
        for panics_at in 1..=3 {
            let child = FusedChild::new(
                &Fuse::default(),
                LeaderPollStatus::Running,
                GroupProbeStatus::NoLiveMembers,
            );
            let kills = Arc::clone(&child.kills);
            let control = PanicsAtStream { child: Some(child), panics_at, started: 0 };
            let mut runner =
                StdProcessRunner::with_clock_and_control(FusedClock(Fuse::default()), control);
            let checked = sample_spec("cli", &[], "").map(|spec| {
                assert!(catch_unwind(AssertUnwindSafe(|| runner.spawn(&spec))).is_err());
            });
            assert_eq!(checked, Some(()));
            assert_eq!(kills.load(Ordering::Acquire), 1, "stream {panics_at}");
        }
    }

    /// Starts one child with an output, and then fails to start its error stream.
    struct FailsAtStderr(Option<FusedChild>, Option<ChildOutputStream>);

    impl ProcessControlPort for FailsAtStderr {
        type Child = FusedChild;

        fn spawn_child(
            &mut self,
            _spec: &CommandSpec,
            _env_policy: &ChildEnvPolicy,
        ) -> std::io::Result<Self::Child> {
            self.0.take().ok_or_else(|| std::io::Error::other("no child"))
        }

        fn start_stdin(
            &mut self,
            _child: &mut Self::Child,
            _stdin: &CommandStdin,
        ) -> std::io::Result<Option<ChildStdinStream>> {
            Ok(None)
        }

        fn start_stdout(
            &mut self,
            _child: &mut Self::Child,
        ) -> std::io::Result<Option<ChildOutputStream>> {
            Ok(self.1.take())
        }

        fn start_stderr(
            &mut self,
            _child: &mut Self::Child,
        ) -> std::io::Result<Option<ChildOutputStream>> {
            Err(std::io::Error::other("no stderr"))
        }
    }

    #[test]
    fn started_stream_stays_open_during_the_cleanup_of_a_failed_start() {
        for (group, is_stopped) in
            [(GroupProbeStatus::NoLiveMembers, true), (GroupProbeStatus::LiveMembersRemain, false)]
        {
            let (output, stdout) = ChildOutputStream::paired();
            let mut child = FusedChild::new(&Fuse::default(), LeaderPollStatus::Running, group);
            child.output = Some(output.clone());
            let (heard, stops) = (Arc::clone(&child.heard), Arc::clone(&child.stops));
            let control = FailsAtStderr(Some(child), Some(stdout));
            let mut runner =
                StdProcessRunner::with_clock_and_control(FusedClock(Fuse::default()), control);
            let failure = sample_spec("cli", &[], "")
                .and_then(|spec| runner.spawn_with_stop_handle(&spec, None, None).err());
            let confirmed = matches!(failure, Some(crate::ProcessFailure::Terminal(_)));
            assert_eq!(confirmed, is_stopped, "{failure:?}");
            assert!(heard.load(Ordering::Acquire) >= 1);
            assert!(!output.send_bytes(Vec::new()), "the stream is still open");
            // The failure is dropped now. Let the orphan cleanup end its child.
            stops.store(true, Ordering::Release);
        }
    }
}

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
