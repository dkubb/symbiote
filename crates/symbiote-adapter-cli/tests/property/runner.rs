use proptest::prelude::*;

use super::{
    CliTimeoutSecs, CommandArgs, CommandSpec, CommandStdin, ConfirmedTermination, ContainmentTier,
    ExitCode, FakeProcessRunner, GroupKillOutcome, MAX_CLI_TIMEOUT_SECS, MAX_POSIX_PID, PosixPid,
    ProcessError, ProcessExit, ProcessOutput, ProcessRunner, ProcessStopStatus, ProgramName,
    SessionEscapeStatus, StdinDeliveryState, TerminationProofBasis,
};

mod command_stdin {
    use super::*;

    mod from_owned_prompt {
        use super::*;

        proptest! {
            #[test]
            fn preserves_prompt_payload_infallibly(raw in "[a-zA-Z0-9 _\\n-]{1,64}") {
                if let Ok(prompt) = symbiote_provider_contract::PromptText::try_new(raw.clone()) {
                    let stdin = CommandStdin::from_owned_prompt(prompt);
                    prop_assert_eq!(stdin.as_str(), raw.as_str());
                }
            }
        }
    }

    mod from_prompt {
        use super::*;

        proptest! {
            #[test]
            fn matches_owned_and_borrowed_from_conversions(raw in "[a-zA-Z0-9 _\\n-]{1,64}") {
                if let Ok(prompt) = symbiote_provider_contract::PromptText::try_new(raw.clone()) {
                    let via_ref = CommandStdin::from_prompt(&prompt);
                    let via_from_ref = CommandStdin::from(&prompt);
                    let via_from_owned = CommandStdin::from(prompt);
                    prop_assert_eq!(via_ref.as_str(), raw.as_str());
                    prop_assert_eq!(via_from_ref, via_ref.clone());
                    prop_assert_eq!(via_from_owned, via_ref);
                }
            }
        }
    }
}

mod cli_timeout_secs {
    use core::num::NonZeroU16;

    use super::*;

    proptest! {
        #[test]
        fn accepts_only_bounded_range(raw in any::<u16>()) {
            let parsed = NonZeroU16::new(raw).and_then(|nz| CliTimeoutSecs::try_new(nz).ok());
            if (1..=MAX_CLI_TIMEOUT_SECS).contains(&raw) {
                prop_assert_eq!(parsed.map(CliTimeoutSecs::as_u16), Some(raw));
                prop_assert_eq!(
                    parsed.map(CliTimeoutSecs::as_millis),
                    Some(u64::from(raw) * 1_000)
                );
            } else {
                prop_assert_eq!(parsed, None);
            }
        }
    }
}

mod program_name {
    use super::*;

    proptest! {
        #[test]
        fn trims_and_rejects_control_characters(raw in "[A-Za-z0-9/_.-]{1,32}") {
            let parsed = ProgramName::try_new(format!("  {raw}  "));
            prop_assert_eq!(parsed.as_ref().map(ProgramName::as_str).ok(), Some(raw.as_str()));
            let with_newline = format!("{raw}\n{raw}");
            prop_assert!(ProgramName::try_new(with_newline).is_err());
        }
    }
}

mod process_exit {
    use super::*;

    proptest! {
        #[test]
        fn is_success_iff_exit_code_is_zero(raw in any::<u8>()) {
            let code = ExitCode::new(raw);
            let exit = ProcessExit::Exited(code);
            prop_assert_eq!(exit.is_success(), raw == 0);
            prop_assert_eq!(exit.exit_code(), Some(code));
        }
    }
}

mod stdin_delivery_state {
    use super::*;

    proptest! {
        #[test]
        fn partitions_complete_and_early_exit_for_every_member(idx in 0usize..3) {
            let state = StdinDeliveryState::members()[idx];
            prop_assert_ne!(state.is_complete(), state.was_interrupted_by_early_exit());
            if state.was_interrupted_by_early_exit() {
                prop_assert!(state.had_payload());
            }
            prop_assert_eq!(StdinDeliveryState::parse(state.as_str()), Ok(state));
        }
    }
}

mod containment_tier {
    use super::*;

    mod guarantees_full_tree_containment {
        use super::*;

        proptest! {
            #[test]
            fn matches_full_containment_variant_for_every_member(idx in 0usize..2) {
                let tier = ContainmentTier::members()[idx];
                prop_assert_eq!(
                    tier.guarantees_full_tree_containment(),
                    tier == ContainmentTier::FullContainment
                );
                prop_assert_eq!(ContainmentTier::parse(tier.as_str()), Ok(tier));
            }
        }
    }

    mod is_process_group_only {
        use super::*;

        proptest! {
            #[test]
            fn partitions_guarantees_full_tree_containment_for_every_member(idx in 0usize..2) {
                let tier = ContainmentTier::members()[idx];
                prop_assert_ne!(
                    tier.is_process_group_only(),
                    tier.guarantees_full_tree_containment()
                );
                prop_assert_eq!(
                    tier.is_process_group_only(),
                    tier == ContainmentTier::ProcessGroupOnly
                );
            }
        }
    }

    mod permits_escape_status {
        use super::*;

        proptest! {
            #[test]
            fn process_group_only_never_permits_contained(tier_idx in 0usize..2, esc_idx in 0usize..3) {
                let tier = ContainmentTier::members()[tier_idx];
                let status = SessionEscapeStatus::members()[esc_idx];
                let expected = match tier {
                    ContainmentTier::FullContainment => status.is_contained(),
                    ContainmentTier::ProcessGroupOnly => !status.is_contained(),
                };
                prop_assert_eq!(tier.permits_escape_status(status), expected);
            }
        }
    }

    mod resolve_escape_status {
        use super::*;

        proptest! {
            #[test]
            fn always_yields_permitted_pair_and_never_upgrades_process_group_only(
                tier_idx in 0usize..2,
                esc_idx in 0usize..3,
            ) {
                let tier = ContainmentTier::members()[tier_idx];
                let observed = SessionEscapeStatus::members()[esc_idx];
                let (resolved_tier, resolved_status) = tier.resolve_escape_status(observed);
                prop_assert!(resolved_tier.permits_escape_status(resolved_status));
                if tier.is_process_group_only() {
                    prop_assert!(resolved_tier.is_process_group_only());
                    prop_assert!(!resolved_status.is_contained());
                }
                if observed.is_escape_detected() {
                    prop_assert_eq!(resolved_tier, ContainmentTier::ProcessGroupOnly);
                    prop_assert_eq!(resolved_status, SessionEscapeStatus::EscapeDetected);
                }
            }
        }
    }
}

mod session_escape_status {
    use super::*;

    mod is_contained {
        use super::*;

        proptest! {
            #[test]
            fn matches_contained_variant_for_every_member(idx in 0usize..3) {
                let status = SessionEscapeStatus::members()[idx];
                prop_assert_eq!(status.is_contained(), status == SessionEscapeStatus::Contained);
                prop_assert_eq!(SessionEscapeStatus::parse(status.as_str()), Ok(status));
            }
        }
    }

    mod is_unverified {
        use super::*;

        proptest! {
            #[test]
            fn matches_unverified_variant_for_every_member(idx in 0usize..3) {
                let status = SessionEscapeStatus::members()[idx];
                prop_assert_eq!(
                    status.is_unverified(),
                    status == SessionEscapeStatus::UnverifiedProcessGroupOnly
                );
            }
        }
    }

    mod is_escape_detected {
        use super::*;

        proptest! {
            #[test]
            fn partitions_all_three_escape_states(idx in 0usize..3) {
                let status = SessionEscapeStatus::members()[idx];
                let count = usize::from(status.is_contained())
                    + usize::from(status.is_unverified())
                    + usize::from(status.is_escape_detected());
                prop_assert_eq!(count, 1);
                prop_assert_eq!(
                    status.is_escape_detected(),
                    status == SessionEscapeStatus::EscapeDetected
                );
            }
        }
    }
}

mod termination_proof_basis {
    use super::*;

    proptest! {
        #[test]
        fn matches_confirmed_termination_classification_for_every_member(idx in 0usize..5) {
            let basis = TerminationProofBasis::members()[idx];
            let witness = match basis {
                TerminationProofBasis::CgroupV2Empty => {
                    ConfirmedTermination::from_cgroup_v2_reaped()
                }
                TerminationProofBasis::LeaderAndGroupReaped => {
                    ConfirmedTermination::from_reaped_group(
                        ContainmentTier::ProcessGroupOnly,
                        SessionEscapeStatus::UnverifiedProcessGroupOnly,
                    )
                }
                TerminationProofBasis::LeaderReapedGroupAbsent => {
                    ConfirmedTermination::from_reaped_group_absent(
                        ContainmentTier::ProcessGroupOnly,
                        SessionEscapeStatus::UnverifiedProcessGroupOnly,
                    )
                }
                TerminationProofBasis::ThreadedWorkerExited => {
                    ConfirmedTermination::from_threaded_worker_exit()
                }
                TerminationProofBasis::OutputReaped => {
                    ConfirmedTermination::from_output_reaped(ContainmentTier::ProcessGroupOnly)
                }
            };
            prop_assert_eq!(witness.basis(), basis);
            prop_assert_eq!(witness.is_os_group_confirmed(), basis.is_os_group_proof());
            prop_assert_eq!(
                witness.guarantees_full_tree_containment(),
                basis.is_full_tree_containment_proof()
            );
            prop_assert!(
                witness
                    .containment_tier()
                    .permits_escape_status(witness.escape_status())
            );
            prop_assert_eq!(TerminationProofBasis::parse(basis.as_str()), Ok(basis));
        }
    }
}

mod confirmed_termination {
    use super::*;

    proptest! {
        #[test]
        fn process_group_only_never_produces_contained_witness(
            tier_idx in 0usize..2,
            esc_idx in 0usize..3,
        ) {
            let tier = ContainmentTier::members()[tier_idx];
            let status = SessionEscapeStatus::members()[esc_idx];
            let group = ConfirmedTermination::from_reaped_group(tier, status);
            prop_assert!(
                group.containment_tier().permits_escape_status(group.escape_status())
            );
            if tier.is_process_group_only() {
                prop_assert_eq!(group.containment_tier(), ContainmentTier::ProcessGroupOnly);
                prop_assert!(!group.escape_status().is_contained());
                prop_assert!(!group.guarantees_full_tree_containment());
            }

            let absent = ConfirmedTermination::from_reaped_group_absent(tier, status);
            prop_assert!(
                absent.containment_tier().permits_escape_status(absent.escape_status())
            );
            if tier.is_process_group_only() {
                prop_assert_eq!(absent.containment_tier(), ContainmentTier::ProcessGroupOnly);
                prop_assert!(!absent.escape_status().is_contained());
            }
        }
    }
}

mod process_output {
    use super::*;

    mod new {
        use super::*;

        proptest! {
            #[test]
            fn always_defaults_to_process_group_only_and_not_provided(
                code in any::<u8>(),
                stdout in "[a-z0-9]{0,16}",
                stderr in "[a-z0-9]{0,16}",
            ) {
                let out = ProcessOutput::new(
                    ProcessExit::Exited(ExitCode::new(code)),
                    stdout.clone(),
                    stderr.clone(),
                );
                prop_assert_eq!(out.containment_tier(), ContainmentTier::ProcessGroupOnly);
                prop_assert_eq!(out.exit, ProcessExit::Exited(ExitCode::new(code)));
                prop_assert_eq!(out.stdout, stdout);
                prop_assert_eq!(out.stderr, stderr);
                prop_assert_eq!(out.stdin_delivery, StdinDeliveryState::NotProvided);
            }
        }
    }

    mod containment_tier {
        use super::*;

        proptest! {
            #[test]
            fn returns_exact_recorded_tier(tier_idx in 0usize..2) {
                let tier = ContainmentTier::members()[tier_idx];
                let out = ProcessOutput::new(ProcessExit::SUCCESS, String::new(), String::new())
                    .with_containment_tier(tier);
                prop_assert_eq!(out.containment_tier(), tier);
            }
        }
    }

    mod with_stdin_delivery {
        use super::*;

        proptest! {
            #[test]
            fn preserves_fields_across_stdin_delivery_variants(
                code in any::<u8>(),
                stdout in "[a-z0-9]{0,16}",
                stderr in "[a-z0-9]{0,16}",
                idx in 0usize..3,
            ) {
                let state = StdinDeliveryState::members()[idx];
                let out = ProcessOutput::new(
                    ProcessExit::Exited(ExitCode::new(code)),
                    stdout.clone(),
                    stderr.clone(),
                )
                .with_stdin_delivery(state);
                prop_assert_eq!(out.containment_tier(), ContainmentTier::ProcessGroupOnly);
                prop_assert_eq!(out.exit, ProcessExit::Exited(ExitCode::new(code)));
                prop_assert_eq!(out.stdout, stdout);
                prop_assert_eq!(out.stderr, stderr);
                prop_assert_eq!(out.stdin_delivery, state);
            }
        }
    }
}

mod process_stop_status {
    use super::*;

    proptest! {
        #[test]
        fn confirmed_iff_termination_witness_present(variant in 0u8..4, body in "[a-z]{0,8}") {
            let status = match variant {
                0 => ProcessStopStatus::confirmed_with_output(ProcessOutput::new(
                    ProcessExit::SUCCESS,
                    body.clone(),
                    String::new(),
                )),
                1 => ProcessStopStatus::ConfirmedStopped(
                    ConfirmedTermination::from_reaped_group(
                        ContainmentTier::ProcessGroupOnly,
                        SessionEscapeStatus::UnverifiedProcessGroupOnly,
                    ),
                ),
                2 => ProcessStopStatus::StillRunning,
                _ => ProcessStopStatus::Inconclusive,
            };
            prop_assert_eq!(status.is_confirmed(), status.termination().is_some());
            prop_assert_eq!(status.is_confirmed(), variant <= 1);
            let out = status.into_output();
            if variant == 0 {
                prop_assert_eq!(out.map(|o| o.stdout), Some(body));
            } else {
                prop_assert_eq!(out, None);
            }
        }
    }
}

mod fake_process_runner {
    use super::*;

    proptest! {
        #[test]
        fn replays_all_queued_outputs_in_fifo_order_and_records_every_spec(
            payloads in prop::collection::vec("[a-z0-9 _-]{0,32}", 0..=8)
        ) {
            let mut runner = FakeProcessRunner::new();
            for payload in &payloads {
                runner.push_stdout(payload.clone());
            }
            prop_assert_eq!(runner.remaining(), payloads.len());

            let mut expected_specs = Vec::with_capacity(payloads.len() + 1);
            for (idx, payload) in payloads.iter().enumerate() {
                if let (Ok(program), Ok(args), Ok(stdin)) = (
                    ProgramName::try_new(format!("cli-{idx}")),
                    CommandArgs::try_new(vec![payload.clone()]),
                    CommandStdin::try_new(payload.clone()),
                ) {
                    let spec = CommandSpec { program, args, stdin, working_dir: None };
                    let out = runner.run(&spec);
                    prop_assert_eq!(
                        out,
                        Ok(ProcessOutput::new(ProcessExit::SUCCESS, payload.clone(), String::new()))
                    );
                    expected_specs.push(spec);
                }
            }

            if let Ok(program) = ProgramName::try_new("cli-end".to_owned()) {
                let exhausted_spec = CommandSpec {
                    program,
                    args: CommandArgs::empty(),
                    stdin: CommandStdin::empty(),
                    working_dir: None,
                };
                prop_assert_eq!(
                    runner.run(&exhausted_spec),
                    Err(ProcessError::NoScriptedResponse)
                );
                expected_specs.push(exhausted_spec);
                prop_assert_eq!(runner.remaining(), 0);
                prop_assert_eq!(runner.recorded(), expected_specs.as_slice());
            }
        }
    }
}

mod group_kill_outcome {
    use proptest::prelude::*;
    use verin::ClosedSet as _;

    use super::super::GroupKillOutcome;

    proptest! {
        #[test]
        fn closed_set_predicates_partition_all_variants(idx in 0usize..GroupKillOutcome::COUNT) {
            let outcome = GroupKillOutcome::members()[idx];
            prop_assert_ne!(
                outcome.requires_direct_child_kill(),
                outcome.requires_zombie_probe()
            );
            prop_assert_eq!(outcome.index(), idx);
            prop_assert_eq!(GroupKillOutcome::parse(outcome.as_str()), Ok(outcome));
        }
    }
}

mod group_probe_status {
    use proptest::prelude::*;
    use verin::ClosedSet as _;

    use super::super::GroupProbeStatus;

    proptest! {
        #[test]
        fn closed_set_predicates_are_mutually_exclusive(idx in 0usize..GroupProbeStatus::COUNT) {
            let status = GroupProbeStatus::members()[idx];
            prop_assert!(!(status.confirms_no_live_members()
                && status.requires_post_reap_absence_probe()));
            prop_assert_eq!(status.index(), idx);
            prop_assert_eq!(GroupProbeStatus::parse(status.as_str()), Ok(status));
        }
    }
}

mod child_stdin_stream {
    use proptest::prelude::*;

    use super::super::ChildStdinStream;

    proptest! {
        #[test]
        fn ready_error_debug_never_exposes_pending_state(detail in "[a-z0-9 ]{1,24}") {
            let stream = ChildStdinStream::ready(Err(std::io::Error::other(detail)));
            let dbg = format!("{stream:?}");
            prop_assert!(dbg.contains("Ready(Err)"));
        }
    }
}

mod child_output_sender {
    use proptest::prelude::*;

    use super::super::{ChildOutputStream, ProcessError};

    proptest! {
        #[test]
        fn channel_preserves_arbitrary_chunk_bytes(chunks in prop::collection::vec(prop::collection::vec(any::<u8>(), 0..=32), 0..=6)) {
            let (tx, stream) = ChildOutputStream::paired();
            let mut expected = Vec::new();
            for chunk in chunks {
                expected.extend_from_slice(&chunk);
                prop_assert!(tx.send_bytes(chunk));
            }
            tx.finish();
            let mut slot = stream.into_slot();
            prop_assert_eq!(slot.poll("stdout"), Ok(true));
            prop_assert_eq!(slot.take_bytes(), expected);

            let (err_tx, err_stream) = ChildOutputStream::paired();
            err_tx.fail(std::io::Error::other("prop-err"));
            let mut err_slot = err_stream.into_slot();
            prop_assert!(matches!(err_slot.poll("stderr"), Err(ProcessError::IoFailed(_))));
        }
    }
}

mod child_output_stream {
    use proptest::prelude::*;

    use super::super::ChildOutputStream;

    proptest! {
        #[test]
        fn ready_stream_reports_exact_buffered_byte_count(bytes in prop::collection::vec(any::<u8>(), 0..=64)) {
            let len = bytes.len();
            let stream = ChildOutputStream::ready(bytes);
            let dbg = format!("{stream:?}");
            let expected = format!("buffered_bytes: {len}");
            prop_assert!(dbg.contains(&expected));
        }
    }
}

mod os_process_control {
    use proptest::prelude::*;

    use crate::cgroup::CgroupV2Root;

    use super::super::{ContainmentTier, OsProcessControl, ProcessControlPort as _};

    proptest! {
        #[test]
        fn new_starts_without_cgroup_root_and_never_falsely_claims_full_containment(seg in "[a-z0-9_-]{1,12}") {
            let control = OsProcessControl::new();
            prop_assert_eq!(control.cgroup_v2_root(), None);
            prop_assert_eq!(
                control.containment_tier(),
                ContainmentTier::ProcessGroupOnly
            );
            if let Ok(root) = CgroupV2Root::try_new(format!("/sys/fs/cgroup/{seg}")) {
                let configured = OsProcessControl::with_cgroup_v2_root(root.clone());
                prop_assert_eq!(configured.cgroup_v2_root(), Some(&root));
                prop_assert_eq!(configured.containment_tier(), ContainmentTier::ProcessGroupOnly);
            }
        }
    }

    #[cfg(unix)]
    proptest! {
        #[test]
        fn child_pid_parser_succeeds_iff_raw_pid_is_within_posix_bounds(raw in any::<u32>()) {
            let parsed = super::super::parse_child_posix_pid(raw);
            if (1..=super::MAX_POSIX_PID).contains(&raw) {
                prop_assert_eq!(parsed.ok().map(super::PosixPid::as_u32), Some(raw));
            } else {
                prop_assert_eq!(
                    parsed.err().map(|err| err.kind()),
                    Some(std::io::ErrorKind::InvalidInput)
                );
            }
        }

        #[test]
        fn kill_output_success_always_yields_signaled_regardless_of_stderr(stderr in ".*") {
            prop_assert_eq!(
                super::super::classify_kill_output(true, &stderr).ok(),
                Some(super::GroupKillOutcome::Signaled)
            );
        }

        #[test]
        fn kill_output_unknown_failure_stderr_fails_closed(prefix in "[a-z0-9: -]{0,24}") {
            prop_assume!(!prefix.contains("No such process"));
            prop_assume!(!prefix.contains("Operation not permitted"));
            prop_assert!(super::super::classify_kill_output(false, &prefix).is_err());
        }

        #[test]
        fn kill_zero_success_always_reports_group_present(stderr in ".*") {
            prop_assert_eq!(
                super::super::classify_kill_zero_output(true, &stderr).ok(),
                Some(false)
            );
        }

        #[test]
        fn posix_pid_accepts_iff_within_signed_posix_bounds(raw in any::<u32>()) {
            let parsed = super::PosixPid::try_from_u32(raw);
            if (1..=super::MAX_POSIX_PID).contains(&raw) {
                prop_assert_eq!(parsed.map(super::PosixPid::as_u32), Some(raw));
            } else {
                prop_assert_eq!(parsed, None);
            }
        }

        #[test]
        fn kill_zero_non_esrch_failure_stderr_fails_closed(prefix in "[a-z0-9: -]{0,24}") {
            prop_assume!(!prefix.contains("No such process"));
            prop_assert!(super::super::classify_kill_zero_output(false, &prefix).is_err());
        }
    }
}

mod std_process_runner {
    use super::super::{parse_proc_stat_pgid, proc_mountinfo_has_unrestricted_visibility};
    use super::*;

    mod containment_tier {
        use proptest::prelude::*;

        use super::super::super::{ContainmentTier, StdProcessRunner};

        proptest! {
            #[test]
            fn default_runner_reports_process_group_only(_seed in any::<u8>()) {
                let runner = StdProcessRunner::new();
                prop_assert_eq!(runner.containment_tier(), ContainmentTier::ProcessGroupOnly);
            }
        }
    }

    mod with_clock_and_control {
        use proptest::prelude::*;
        use symbiote_runtime::{ClockPort as _, ManualClock, MonotonicInstant};

        use super::super::super::{CliTimeoutSecs, OsProcessControl, StdProcessRunner};

        proptest! {
            #[test]
            fn preserves_clock_instant_and_default_timeout(ms in 0u64..100_000) {
                let clock = ManualClock::new();
                let _ = clock.advance_millis(ms);
                let runner =
                    StdProcessRunner::with_clock_and_control(clock, OsProcessControl::new());
                prop_assert_eq!(runner.clock().now(), MonotonicInstant::from_millis(ms));
                prop_assert_eq!(runner.timeout(), CliTimeoutSecs::DEFAULT);
            }
        }
    }

    mod with_clock_control_and_timeout {
        use proptest::prelude::*;
        use symbiote_runtime::ManualClock;

        use super::super::super::{
            CliTimeoutSecs, MAX_CLI_TIMEOUT_SECS, OsProcessControl, StdProcessRunner,
        };

        proptest! {
            #[test]
            fn preserves_explicit_timeout(secs in 1u16..=MAX_CLI_TIMEOUT_SECS) {
                if let Some(nz) = core::num::NonZeroU16::new(secs)
                    && let Ok(timeout) = CliTimeoutSecs::try_new(nz)
                {
                    let runner = StdProcessRunner::with_clock_control_and_timeout(
                        ManualClock::new(),
                        OsProcessControl::new(),
                        timeout,
                    );
                    prop_assert_eq!(runner.timeout(), timeout);
                }
            }
        }
    }

    mod control {
        use proptest::prelude::*;
        use symbiote_runtime::ManualClock;

        use super::super::super::{OsProcessControl, StdProcessRunner};

        proptest! {
            #[test]
            fn returns_injected_control(_seed in any::<u8>()) {
                let runner = StdProcessRunner::with_clock_and_control(
                    ManualClock::new(),
                    OsProcessControl::new(),
                );
                prop_assert_eq!(runner.control(), &OsProcessControl::new());
            }
        }
    }

    mod control_mut {
        use proptest::prelude::*;
        use symbiote_runtime::ManualClock;

        use super::super::super::{OsProcessControl, StdProcessRunner};

        proptest! {
            #[test]
            fn mutably_returns_injected_control(_seed in any::<u8>()) {
                let mut runner = StdProcessRunner::with_clock_and_control(
                    ManualClock::new(),
                    OsProcessControl::new(),
                );
                prop_assert_eq!(runner.control_mut(), &mut OsProcessControl::new());
            }
        }
    }

    proptest! {
        #[test]
        fn parse_proc_stat_pgid_handles_arbitrary_raw_comm_bytes(
            pid in 1u32..100_000,
            comm in prop::collection::vec(any::<u8>(), 0..=32),
            ppid in 0u32..100_000,
            pgid in 1u32..100_000,
            sid in 1u32..100_000,
        ) {
            let mut record = format!("{pid} (").into_bytes();
            record.extend_from_slice(&comm);
            record.extend_from_slice(format!(") S {ppid} {pgid} {sid}\n").as_bytes());
            prop_assert_eq!(parse_proc_stat_pgid(&record), Some(pgid));
        }

        #[test]
        fn proc_mountinfo_accepts_only_unrestricted_hidepid_modes(
            mode_idx in 0usize..8,
            in_mount_opts in any::<bool>(),
        ) {
            const MODES: [(&str, bool); 8] = [
                ("", true),
                ("hidepid=0", true),
                ("hidepid=off", true),
                ("hidepid=1", false),
                ("hidepid=2", false),
                ("hidepid=noaccess", false),
                ("hidepid=invisible", false),
                ("hidepid=ptraceable", false),
            ];
            let (opt, expected) = MODES[mode_idx];
            let line = if opt.is_empty() {
                "24 22 0:21 / /proc rw,relatime - proc proc rw\n".to_owned()
            } else if in_mount_opts {
                format!("24 22 0:21 / /proc rw,{opt} - proc proc rw\n")
            } else {
                format!("24 22 0:21 / /proc rw,relatime - proc proc rw,{opt}\n")
            };
            prop_assert_eq!(proc_mountinfo_has_unrestricted_visibility(&line), expected);
        }
    }
}

mod threaded_process_spawner {
    mod with_clock {
        use proptest::prelude::*;
        use symbiote_runtime::{ClockPort as _, ManualClock, MonotonicInstant};

        use super::super::super::{FakeProcessRunner, ThreadedProcessSpawner};

        proptest! {
            #[test]
            fn preserves_clock_origin(ms in 0u64..100_000) {
                let clock = ManualClock::new();
                let _ = clock.advance_millis(ms);
                let spawner =
                    ThreadedProcessSpawner::with_clock(FakeProcessRunner::new(), clock);
                prop_assert_eq!(spawner.clock().now(), MonotonicInstant::from_millis(ms));
            }
        }
    }

    mod clock {
        use proptest::prelude::*;
        use symbiote_runtime::{ClockPort as _, ManualClock, MonotonicInstant};

        use super::super::super::{FakeProcessRunner, ThreadedProcessSpawner};

        proptest! {
            #[test]
            fn borrows_current_clock_time(ms in 0u64..100_000) {
                let clock = ManualClock::new();
                let _ = clock.advance_millis(ms);
                let spawner =
                    ThreadedProcessSpawner::with_clock(FakeProcessRunner::new(), clock);
                prop_assert_eq!(spawner.clock().now(), MonotonicInstant::from_millis(ms));
            }
        }
    }
}

mod boxed_spawned_process {
    use super::super::{BoxedSpawnedProcess, ProcessStopStatus, SpawnedProcess};
    use super::*;

    struct PropHandle {
        stdout: String,
        kill_ok: bool,
        status_idx: u8,
        consume: bool,
    }

    impl SpawnedProcess for PropHandle {
        fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
            Ok(Some(ProcessOutput::new(ProcessExit::SUCCESS, self.stdout.clone(), String::new())))
        }

        fn kill(&mut self) -> Result<(), ProcessError> {
            if self.kill_ok { Ok(()) } else { Err(ProcessError::IoFailed("blocked".to_owned())) }
        }

        fn poll_stop_status(&mut self) -> ProcessStopStatus {
            match self.status_idx % 3 {
                0 => ProcessStopStatus::StillRunning,
                1 => ProcessStopStatus::Inconclusive,
                _ => ProcessStopStatus::ConfirmedStopped(
                    super::super::ConfirmedTermination::from_reaped_group(
                        super::super::ContainmentTier::ProcessGroupOnly,
                        super::super::SessionEscapeStatus::UnverifiedProcessGroupOnly,
                    ),
                ),
            }
        }

        fn retain_resource(
            &mut self,
            resource: Box<dyn core::any::Any + Send>,
        ) -> Option<Box<dyn core::any::Any + Send>> {
            if self.consume { None } else { Some(resource) }
        }
    }

    mod new {
        use super::*;

        proptest! {
            #[test]
            fn wraps_any_handle_and_formats_debug(stdout in "[a-z0-9]{0,16}") {
                let boxed = BoxedSpawnedProcess::new(Box::new(PropHandle {
                    stdout,
                    kill_ok: true,
                    status_idx: 0,
                    consume: false,
                }));
                let debug_text = format!("{boxed:?}");
                prop_assert!(debug_text.contains("BoxedSpawnedProcess"));
            }
        }
    }

    mod spawned_process {
        use super::*;

        mod try_wait {
            use super::*;

            proptest! {
                #[test]
                fn forwards_try_wait_output(stdout in "[a-z0-9]{0,16}") {
                    let mut boxed = BoxedSpawnedProcess::new(Box::new(PropHandle {
                        stdout: stdout.clone(),
                        kill_ok: true,
                        status_idx: 0,
                        consume: false,
                    }));
                    let waited = boxed.try_wait();
                    prop_assert_eq!(
                        waited.as_ref().ok().and_then(|o| o.as_ref()).map(|o| o.stdout.as_str()),
                        Some(stdout.as_str())
                    );
                }
            }
        }

        mod kill {
            use super::*;

            proptest! {
                #[test]
                fn forwards_kill_outcome(kill_ok in any::<bool>()) {
                    let mut boxed = BoxedSpawnedProcess::new(Box::new(PropHandle {
                        stdout: String::new(),
                        kill_ok,
                        status_idx: 0,
                        consume: false,
                    }));
                    prop_assert_eq!(boxed.kill().is_ok(), kill_ok);
                }
            }
        }

        mod poll_stop_status {
            use super::*;

            proptest! {
                #[test]
                fn forwards_stop_status(status_idx in 0u8..9) {
                    let mut boxed = BoxedSpawnedProcess::new(Box::new(PropHandle {
                        stdout: String::new(),
                        kill_ok: true,
                        status_idx,
                        consume: false,
                    }));
                    let expected_status = match status_idx % 3 {
                        0 => ProcessStopStatus::StillRunning,
                        1 => ProcessStopStatus::Inconclusive,
                        _ => ProcessStopStatus::ConfirmedStopped(
                            super::super::super::super::ConfirmedTermination::from_reaped_group(
                                super::super::super::super::ContainmentTier::ProcessGroupOnly,
                                super::super::super::super::SessionEscapeStatus::UnverifiedProcessGroupOnly,
                            ),
                        ),
                    };
                    prop_assert_eq!(boxed.poll_stop_status(), expected_status);
                }
            }
        }

        mod retain_resource {
            use super::*;

            proptest! {
                #[test]
                fn forwards_resource_retention(consume in any::<bool>()) {
                    let mut boxed = BoxedSpawnedProcess::new(Box::new(PropHandle {
                        stdout: String::new(),
                        kill_ok: true,
                        status_idx: 0,
                        consume,
                    }));
                    prop_assert_eq!(boxed.retain_resource(Box::new(1u8)).is_none(), consume);
                }
            }
        }

        mod adopt_orphan_on_drop {
            use super::*;

            struct PropAdoptHandle(bool);
            impl SpawnedProcess for PropAdoptHandle {
                fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
                    Ok(None)
                }
                fn kill(&mut self) -> Result<(), ProcessError> {
                    Ok(())
                }
                fn adopt_orphan_on_drop(&self) -> bool {
                    self.0
                }
            }

            proptest! {
                #[test]
                fn forwards_adopt_orphan_on_drop(adopt in any::<bool>()) {
                    let boxed = BoxedSpawnedProcess::new(Box::new(PropAdoptHandle(adopt)));
                    prop_assert_eq!(boxed.adopt_orphan_on_drop(), adopt);
                }
            }
        }
    }
}

mod process_failure {
    use super::super::{BoxedSpawnedProcess, ProcessFailure, SpawnedProcess};
    use super::*;

    struct NoopPropHandle;

    impl SpawnedProcess for NoopPropHandle {
        fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
            Ok(None)
        }

        fn kill(&mut self) -> Result<(), ProcessError> {
            Ok(())
        }
    }

    mod from_error {
        use super::*;

        proptest! {
            #[test]
            fn preserves_error_and_omits_stop_handle(
                detail in "[a-z0-9 ]{0,24}",
                is_unconfirmed in any::<bool>(),
            ) {
                if is_unconfirmed {
                    let err = ProcessError::UnconfirmedTermination(detail);
                    let failure = ProcessFailure::from_error(err.clone());
                    let is_unconfirmed_failure = matches!(
                        failure,
                        ProcessFailure::Unconfirmed { error, stop_handle: None } if error == err
                    );
                    prop_assert!(is_unconfirmed_failure);
                } else {
                    let err = ProcessError::IoFailed(detail);
                    let failure = ProcessFailure::from_error(err.clone());
                    let is_terminal = matches!(
                        failure,
                        ProcessFailure::Terminal(error) if error == err
                    );
                    prop_assert!(is_terminal);
                }
            }
        }
    }

    mod with_unconfirmed_stop {
        use super::*;

        proptest! {
            #[test]
            fn preserves_error_and_retains_stop_handle(
                detail in "[a-z0-9 ]{0,24}",
                is_io in any::<bool>(),
            ) {
                let err = if is_io {
                    ProcessError::IoFailed(detail)
                } else {
                    ProcessError::UnconfirmedTermination(detail)
                };
                let failure = ProcessFailure::with_unconfirmed_stop(
                    err.clone(),
                    BoxedSpawnedProcess::new(Box::new(NoopPropHandle)),
                );
                let retains_handle = matches!(
                    failure,
                    ProcessFailure::Unconfirmed { error, stop_handle: Some(_) } if error == err
                );
                prop_assert!(retains_handle);
            }
        }
    }
}

mod shared_process_runner {
    use core::num::NonZeroU16;
    use std::sync::atomic::AtomicBool;

    use super::super::SharedProcessRunner;
    use super::*;

    struct PropCappedRunner {
        ceiling: Option<CliTimeoutSecs>,
        inner: FakeProcessRunner,
    }

    impl ProcessRunner for PropCappedRunner {
        fn max_timeout(&self) -> Option<CliTimeoutSecs> {
            self.ceiling
        }

        fn run(&mut self, spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
            self.inner.run(spec)
        }
    }

    fn prop_spec(tag: &str) -> Option<CommandSpec> {
        ProgramName::try_new(format!("prop-{tag}")).ok().map(|program| CommandSpec {
            program,
            args: CommandArgs::empty(),
            stdin: CommandStdin::empty(),
            working_dir: None,
        })
    }

    mod new {
        use super::*;

        proptest! {
            #[test]
            fn ceiling_matches_while_mutex_held_or_released(raw in prop::option::of(1u16..=MAX_CLI_TIMEOUT_SECS)) {
                let ceiling = raw.and_then(NonZeroU16::new).and_then(|nz| CliTimeoutSecs::try_new(nz).ok());
                let shared = SharedProcessRunner::new(PropCappedRunner {
                    ceiling,
                    inner: FakeProcessRunner::new(),
                });
                let clone = shared.clone();
                prop_assert_eq!(shared.inspect(|_| clone.max_timeout()), Ok(ceiling));
                prop_assert_eq!(clone.max_timeout(), ceiling);
            }
        }
    }

    mod inspect {
        use super::*;

        proptest! {
            #[test]
            fn observes_queued_response_count_read_only(count in 0usize..=8) {
                let mut fake = FakeProcessRunner::new();
                for idx in 0..count {
                    fake.push_stdout(format!("item-{idx}"));
                }
                let shared = SharedProcessRunner::new(fake);
                prop_assert_eq!(shared.inspect(FakeProcessRunner::remaining), Ok(count));
            }
        }
    }

    mod clone {
        use super::*;

        #[expect(
            clippy::module_inception,
            reason = "RTI mirrors trait and method path Clone::clone"
        )]
        mod clone {
            use super::*;

            proptest! {
                #[test]
                fn preserves_immutable_ceiling_across_clones(raw in prop::option::of(1u16..=MAX_CLI_TIMEOUT_SECS)) {
                    let ceiling = raw.and_then(NonZeroU16::new).and_then(|nz| CliTimeoutSecs::try_new(nz).ok());
                    let shared = SharedProcessRunner::new(PropCappedRunner {
                        ceiling,
                        inner: FakeProcessRunner::new(),
                    });
                    let cloned = shared.clone();
                    prop_assert_eq!(cloned.max_timeout(), ceiling);
                }
            }
        }
    }

    mod process_runner {
        use super::*;

        mod max_timeout {
            use super::*;

            proptest! {
                #[test]
                fn returns_captured_ceiling_for_any_timeout(raw in prop::option::of(1u16..=MAX_CLI_TIMEOUT_SECS)) {
                    let ceiling = raw.and_then(NonZeroU16::new).and_then(|nz| CliTimeoutSecs::try_new(nz).ok());
                    let shared = SharedProcessRunner::new(PropCappedRunner {
                        ceiling,
                        inner: FakeProcessRunner::new(),
                    });
                    prop_assert_eq!(shared.max_timeout(), ceiling);
                }
            }
        }

        mod run {
            use super::*;

            proptest! {
                #[test]
                fn delegates_run_output(payload in "[a-z0-9]{0,16}") {
                    if let Some(spec) = prop_spec("run") {
                        let mut fake = FakeProcessRunner::new();
                        fake.push_stdout(payload.clone());
                        let mut shared = SharedProcessRunner::new(fake);
                        let out = shared.run(&spec);
                        prop_assert_eq!(out.as_ref().map(|o| o.stdout.as_str()), Ok(payload.as_str()));
                    }
                }
            }
        }

        mod run_with_timeout {
            use super::*;

            proptest! {
                #[test]
                fn delegates_run_with_timeout_output(
                    payload in "[a-z0-9]{0,16}",
                    secs in 1u16..=MAX_CLI_TIMEOUT_SECS,
                ) {
                    if let (Some(spec), Some(limit)) = (
                        prop_spec("timeout"),
                        NonZeroU16::new(secs).and_then(|nz| CliTimeoutSecs::try_new(nz).ok()),
                    ) {
                        let mut fake = FakeProcessRunner::new();
                        fake.push_stdout(payload.clone());
                        let mut shared = SharedProcessRunner::new(fake);
                        let out = shared.run_with_timeout(&spec, limit);
                        prop_assert_eq!(out.as_ref().map(|o| o.stdout.as_str()), Ok(payload.as_str()));
                    }
                }
            }
        }

        mod run_with_budget {
            use super::*;

            proptest! {
                #[test]
                fn rejects_zero_budget_and_forwards_positive_budget(
                    payload in "[a-z0-9]{0,16}",
                    budget_ms in 0u64..=5_000,
                ) {
                    if let Some(spec) = prop_spec("budget") {
                        let mut fake = FakeProcessRunner::new();
                        fake.push_stdout(payload.clone());
                        let mut shared = SharedProcessRunner::new(fake);
                        let limit = CliTimeoutSecs::const_new::<5>();
                        let out = shared.run_with_budget(&spec, limit, budget_ms);
                        if budget_ms == 0 {
                            prop_assert_eq!(out, Err(ProcessError::TimedOut { timeout: limit }));
                        } else {
                            prop_assert_eq!(out.as_ref().map(|o| o.stdout.as_str()), Ok(payload.as_str()));
                        }
                    }
                }
            }
        }

        mod run_cancellable {
            use super::*;

            proptest! {
                #[test]
                fn honors_cancellation_flag(
                    payload in "[a-z0-9]{0,16}",
                    is_cancelled in any::<bool>(),
                ) {
                    if let Some(spec) = prop_spec("cancel") {
                        let mut fake = FakeProcessRunner::new();
                        fake.push_stdout(payload.clone());
                        let mut shared = SharedProcessRunner::new(fake);
                        let out = shared.run_cancellable(&spec, &AtomicBool::new(is_cancelled));
                        if is_cancelled {
                            prop_assert_eq!(out, Ok(None));
                        } else {
                            prop_assert_eq!(
                                out.as_ref().map(|o| o.as_ref().map(|p| p.stdout.as_str())),
                                Ok(Some(payload.as_str()))
                            );
                        }
                    }
                }
            }
        }

        mod run_cancellable_with_timeout {
            use super::*;

            proptest! {
                #[test]
                fn honors_cancellation_flag_with_timeout(
                    payload in "[a-z0-9]{0,16}",
                    is_cancelled in any::<bool>(),
                ) {
                    if let Some(spec) = prop_spec("cancel-timeout") {
                        let mut fake = FakeProcessRunner::new();
                        fake.push_stdout(payload.clone());
                        let mut shared = SharedProcessRunner::new(fake);
                        let limit = CliTimeoutSecs::const_new::<5>();
                        let out = shared.run_cancellable_with_timeout(
                            &spec,
                            limit,
                            &AtomicBool::new(is_cancelled),
                        );
                        if is_cancelled {
                            prop_assert_eq!(out, Ok(None));
                        } else {
                            prop_assert_eq!(
                                out.as_ref().map(|o| o.as_ref().map(|p| p.stdout.as_str())),
                                Ok(Some(payload.as_str()))
                            );
                        }
                    }
                }
            }
        }

        mod run_cancellable_with_budget {
            use super::*;

            proptest! {
                #[test]
                fn enforces_zero_budget_and_cancellation(
                    payload in "[a-z0-9]{0,16}",
                    budget_ms in 0u64..=5_000,
                    is_cancelled in any::<bool>(),
                ) {
                    if let Some(spec) = prop_spec("cancel-budget") {
                        let mut fake = FakeProcessRunner::new();
                        fake.push_stdout(payload.clone());
                        let mut shared = SharedProcessRunner::new(fake);
                        let limit = CliTimeoutSecs::const_new::<5>();
                        let out = shared.run_cancellable_with_budget(
                            &spec,
                            limit,
                            budget_ms,
                            &AtomicBool::new(is_cancelled),
                        );
                        if is_cancelled {
                            prop_assert_eq!(out, Ok(None));
                        } else if budget_ms == 0 {
                            prop_assert_eq!(out, Err(ProcessError::TimedOut { timeout: limit }));
                        } else {
                            prop_assert_eq!(
                                out.as_ref().map(|o| o.as_ref().map(|p| p.stdout.as_str())),
                                Ok(Some(payload.as_str()))
                            );
                        }
                    }
                }
            }
        }

        mod run_with_stop_handle {
            use super::*;

            proptest! {
                #[test]
                fn enforces_zero_budget_and_cancellation(
                    payload in "[a-z0-9]{0,16}",
                    budget_ms in prop::option::of(0u64..=5_000),
                    is_cancelled in any::<bool>(),
                ) {
                    if let Some(spec) = prop_spec("stop-handle") {
                        let mut fake = FakeProcessRunner::new();
                        fake.push_stdout(payload.clone());
                        let mut shared = SharedProcessRunner::new(fake);
                        let limit = CliTimeoutSecs::const_new::<5>();
                        let flag = AtomicBool::new(is_cancelled);
                        let out = shared.run_with_stop_handle(
                            &spec,
                            Some(limit),
                            budget_ms,
                            Some(&flag),
                        );
                        if is_cancelled {
                            prop_assert!(matches!(out, Ok(None)));
                        } else if budget_ms == Some(0) {
                            let timed_out = matches!(
                                out,
                                Err(crate::runner::ProcessFailure::Terminal(
                                    ProcessError::TimedOut { .. }
                                ))
                            );
                            prop_assert!(timed_out);
                        } else {
                            prop_assert_eq!(
                                out.as_ref().ok().and_then(|o| o.as_ref()).map(|p| p.stdout.as_str()),
                                Some(payload.as_str())
                            );
                        }
                    }
                }
            }
        }
    }
}

mod process_runner {
    use std::sync::atomic::AtomicBool;

    use super::*;

    #[derive(Default)]
    struct PropBudgetDefaultRunner {
        last_budget_ms: Option<u64>,
        plain_calls: usize,
    }

    impl ProcessRunner for PropBudgetDefaultRunner {
        fn run(&mut self, _spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
            self.plain_calls += 1;
            Ok(ProcessOutput::new(ProcessExit::SUCCESS, "plain".to_owned(), String::new()))
        }

        fn run_with_budget(
            &mut self,
            _spec: &CommandSpec,
            _timeout: CliTimeoutSecs,
            budget_ms: u64,
        ) -> Result<ProcessOutput, ProcessError> {
            self.last_budget_ms = Some(budget_ms);
            Ok(ProcessOutput::new(ProcessExit::SUCCESS, "budget".to_owned(), String::new()))
        }

        fn run_cancellable_with_budget(
            &mut self,
            _spec: &CommandSpec,
            _timeout: CliTimeoutSecs,
            budget_ms: u64,
            _cancelled: &AtomicBool,
        ) -> Result<Option<ProcessOutput>, ProcessError> {
            self.last_budget_ms = Some(budget_ms);
            Ok(Some(ProcessOutput::new(ProcessExit::SUCCESS, "budget".to_owned(), String::new())))
        }
    }

    mod run_with_stop_handle {
        use super::*;

        proptest! {
            #[test]
            fn forwards_any_positive_budget_without_timeout_and_rejects_zero(
                budget_ms in 0u64..=10_000,
                with_cancel in any::<bool>(),
            ) {
                if let Ok(program) = ProgramName::try_new("prop-default-run".to_owned()) {
                    let spec = CommandSpec {
                        program,
                        args: CommandArgs::empty(),
                        stdin: CommandStdin::empty(),
                        working_dir: None,
                    };
                    let mut spy = PropBudgetDefaultRunner::default();
                    let flag = AtomicBool::new(false);
                    let res = spy.run_with_stop_handle(
                        &spec,
                        None,
                        Some(budget_ms),
                        with_cancel.then_some(&flag),
                    );
                    prop_assert_eq!(spy.plain_calls, 0);
                    if budget_ms == 0 {
                        let is_timeout = matches!(
                            res,
                            Err(crate::runner::ProcessFailure::Terminal(
                                ProcessError::TimedOut { .. }
                            ))
                        );
                        prop_assert!(is_timeout);
                    } else {
                        prop_assert!(res.is_ok());
                        prop_assert_eq!(spy.last_budget_ms, Some(budget_ms));
                    }
                }
            }
        }
    }

    mod run_with_env_policy {
        use super::*;

        proptest! {
            #[test]
            fn default_delegates_to_run_with_stop_handle_for_any_profile_mask(
                mask in 0u8..8,
                budget_ms in 1u64..=10_000,
            ) {
                let mut policy = crate::env_policy::ChildEnvPolicy::minimal();
                for (idx, &profile) in
                    crate::env_policy::OperationalEnvProfile::members().iter().enumerate()
                {
                    if (mask & (1u8 << idx)) != 0 {
                        policy = policy.with_profile(profile);
                    }
                }
                if let Ok(program) = ProgramName::try_new("prop-env-run".to_owned()) {
                    let spec = CommandSpec {
                        program,
                        args: CommandArgs::empty(),
                        stdin: CommandStdin::empty(),
                        working_dir: None,
                    };
                    let mut spy = PropBudgetDefaultRunner::default();
                    let res = spy.run_with_env_policy(&spec, &policy, None, Some(budget_ms), None);
                    prop_assert!(res.is_ok());
                    prop_assert_eq!(spy.last_budget_ms, Some(budget_ms));
                }
            }
        }
    }
}

mod process_spawner {
    use super::super::{ProcessSpawner, SpawnedProcess};
    use super::*;

    struct PropNoopSpawned;

    impl SpawnedProcess for PropNoopSpawned {
        fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
            Ok(None)
        }

        fn kill(&mut self) -> Result<(), ProcessError> {
            Ok(())
        }
    }

    #[derive(Default)]
    struct PropBudgetDefaultSpawner {
        last_budget_ms: Option<u64>,
        plain_calls: usize,
    }

    impl ProcessSpawner for PropBudgetDefaultSpawner {
        type Handle = PropNoopSpawned;

        fn spawn(&mut self, _spec: &CommandSpec) -> Result<Self::Handle, ProcessError> {
            self.plain_calls += 1;
            Ok(PropNoopSpawned)
        }

        fn spawn_with_budget(
            &mut self,
            _spec: &CommandSpec,
            _timeout: CliTimeoutSecs,
            budget_ms: u64,
        ) -> Result<Self::Handle, ProcessError> {
            self.last_budget_ms = Some(budget_ms);
            Ok(PropNoopSpawned)
        }
    }

    mod spawn_with_stop_handle {
        use super::*;

        proptest! {
            #[test]
            fn forwards_any_positive_budget_without_timeout_and_rejects_zero(
                budget_ms in 0u64..=10_000,
            ) {
                if let Ok(program) = ProgramName::try_new("prop-default-spawn".to_owned()) {
                    let spec = CommandSpec {
                        program,
                        args: CommandArgs::empty(),
                        stdin: CommandStdin::empty(),
                        working_dir: None,
                    };
                    let mut spy = PropBudgetDefaultSpawner::default();
                    let res = spy.spawn_with_stop_handle(&spec, None, Some(budget_ms));
                    prop_assert_eq!(spy.plain_calls, 0);
                    if budget_ms == 0 {
                        let is_timeout = matches!(
                            res,
                            Err(crate::runner::ProcessFailure::Terminal(
                                ProcessError::TimedOut { .. }
                            ))
                        );
                        prop_assert!(is_timeout);
                    } else {
                        prop_assert!(res.is_ok());
                        prop_assert_eq!(spy.last_budget_ms, Some(budget_ms));
                    }
                }
            }
        }
    }

    mod spawn_with_env_policy {
        use super::*;

        proptest! {
            #[test]
            fn default_delegates_to_spawn_with_stop_handle_for_any_profile_mask(
                mask in 0u8..8,
                budget_ms in 1u64..=10_000,
            ) {
                let mut policy = crate::env_policy::ChildEnvPolicy::minimal();
                for (idx, &profile) in
                    crate::env_policy::OperationalEnvProfile::members().iter().enumerate()
                {
                    if (mask & (1u8 << idx)) != 0 {
                        policy = policy.with_profile(profile);
                    }
                }
                if let Ok(program) = ProgramName::try_new("prop-env-spawn".to_owned()) {
                    let spec = CommandSpec {
                        program,
                        args: CommandArgs::empty(),
                        stdin: CommandStdin::empty(),
                        working_dir: None,
                    };
                    let mut spy = PropBudgetDefaultSpawner::default();
                    let res = spy.spawn_with_env_policy(&spec, &policy, None, Some(budget_ms));
                    prop_assert!(res.is_ok());
                    prop_assert_eq!(spy.last_budget_ms, Some(budget_ms));
                }
            }
        }
    }
}

mod command_args {
    use super::*;

    mod from_array {
        use super::*;

        proptest! {
            #[test]
            fn preserves_exact_elements_in_order(a in "[a-z0-9_-]{1,16}", b in "[a-z0-9_-]{1,16}") {
                let args = CommandArgs::from_array([a.clone(), b.clone()]);
                prop_assert_eq!(args.as_slice(), &[a, b]);
            }
        }
    }
}

mod spawned_process {
    use crate::SpawnedProcess;

    use super::*;

    struct PropDefaultStopHandle {
        code: u8,
        try_wait_calls: usize,
    }

    impl SpawnedProcess for PropDefaultStopHandle {
        fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
            self.try_wait_calls += 1;
            Ok(Some(ProcessOutput::new(
                ProcessExit::Exited(ExitCode::new(self.code)),
                String::new(),
                String::new(),
            )))
        }

        fn kill(&mut self) -> Result<(), ProcessError> {
            Ok(())
        }
    }

    mod poll_stop_status {
        use super::*;

        proptest! {
            #[test]
            fn default_always_fails_closed_inconclusive(code in any::<u8>(), polls in 1usize..=4) {
                let mut handle = PropDefaultStopHandle { code, try_wait_calls: 0 };
                for _ in 0..polls {
                    let status = handle.poll_stop_status();
                    prop_assert_eq!(&status, &ProcessStopStatus::Inconclusive);
                    prop_assert!(!status.is_confirmed());
                    prop_assert_eq!(status.termination(), None);
                }
                prop_assert_eq!(handle.try_wait_calls, 0);
            }
        }
    }

    mod retain_resource {
        use super::*;

        proptest! {
            #[test]
            fn default_returns_resource_for_any_token(token in any::<u64>()) {
                let mut handle = PropDefaultStopHandle { code: 0, try_wait_calls: 0 };
                let returned = handle.retain_resource(Box::new(token));
                prop_assert!(returned.is_some());
            }
        }
    }

    mod adopt_orphan_on_drop {
        use super::*;

        proptest! {
            #[test]
            fn default_always_returns_true(code in any::<u8>()) {
                let handle = PropDefaultStopHandle { code, try_wait_calls: 0 };
                prop_assert!(handle.adopt_orphan_on_drop());
            }
        }
    }
}

mod managed_child_port {
    use crate::{LeaderPollStatus, ManagedChildPort};

    use super::*;

    struct PropDefaultManagedChild;

    impl ManagedChildPort for PropDefaultManagedChild {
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

        proptest! {
            #[test]
            fn default_always_returns_false(repeat in 1usize..=4) {
                let mut child = PropDefaultManagedChild;
                for _ in 0..repeat {
                    prop_assert_eq!(child.probe_group_has_only_zombies().ok(), Some(false));
                }
            }
        }
    }

    mod probe_group_stopped {
        use super::*;

        proptest! {
            #[test]
            fn default_always_fails_closed_unsupported(repeat in 1usize..=4) {
                let mut child = PropDefaultManagedChild;
                for _ in 0..repeat {
                    let err = child.probe_group_stopped().err();
                    prop_assert_eq!(err.map(|e| e.kind()), Some(std::io::ErrorKind::Unsupported));
                }
            }
        }
    }

    mod probe_reaped_group_absent {
        use super::*;

        proptest! {
            #[test]
            fn default_always_fails_closed_unsupported(repeat in 1usize..=4) {
                let mut child = PropDefaultManagedChild;
                for _ in 0..repeat {
                    let err = child.probe_reaped_group_absent().err();
                    prop_assert_eq!(err.map(|e| e.kind()), Some(std::io::ErrorKind::Unsupported));
                }
            }
        }
    }
}
