#![expect(
    clippy::disallowed_methods,
    reason = "tests exercise real OS clocks, threads, or subprocess fixtures"
)]

use std::thread;
use std::time::{Duration, Instant};

use proptest::prelude::*;

use super::{
    CliTimeoutSecs, CommandArgs, CommandSpec, CommandStdin, ConfirmedTermination, ContainmentTier,
    ExitCode, FakeProcessRunner, GroupKillOutcome, MAX_CLI_TIMEOUT_SECS, MAX_POSIX_PID, PosixPid,
    ProcessError, ProcessExit, ProcessOutput, ProcessRunner, ProcessStopStatus, ProgramName,
    SessionEscapeStatus, StdinDeliveryState, TerminationProofBasis,
};

fn reap_real_child(child: &mut crate::runner::OsManagedChild) -> bool {
    let clock = symbiote_runtime::SystemClock::new();
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if super::kill_and_reap(child, &clock).is_ok() {
            return true;
        }
        thread::sleep(Duration::from_millis(5));
    }
    false
}

fn drain_output_stream(
    stream: super::ChildOutputStream,
    stream_name: &str,
) -> Result<Vec<u8>, ProcessError> {
    let mut slot = stream.into_slot();
    let deadline = Instant::now() + Duration::from_secs(60);
    while !slot.poll(stream_name)? {
        if Instant::now() >= deadline {
            return Err(ProcessError::IoFailed(format!("timed out draining {stream_name} stream")));
        }
        thread::sleep(Duration::from_millis(1));
    }
    Ok(slot.into_bytes())
}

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

    mod is_complete {
        use super::*;

        proptest! {
            #[test]
            fn partitions_complete_and_early_exit_for_every_member(idx in 0usize..3) {
                let state = StdinDeliveryState::members()[idx];
                prop_assert_ne!(state.is_complete(), state.was_interrupted_by_early_exit());
                prop_assert_eq!(StdinDeliveryState::parse(state.as_str()), Ok(state));
            }
        }
    }

    mod was_interrupted_by_early_exit {
        use super::*;

        proptest! {
            #[test]
            fn implies_had_payload_for_every_member(idx in 0usize..3) {
                let state = StdinDeliveryState::members()[idx];
                if state.was_interrupted_by_early_exit() {
                    prop_assert!(state.had_payload());
                }
            }
        }
    }

    mod had_payload {
        use super::*;

        proptest! {
            #[test]
            fn false_iff_not_provided(idx in 0usize..3) {
                let state = StdinDeliveryState::members()[idx];
                prop_assert_eq!(state.had_payload(), state != StdinDeliveryState::NotProvided);
            }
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

    fn witness_for_basis(basis: TerminationProofBasis) -> ConfirmedTermination {
        match basis {
            TerminationProofBasis::CgroupV2Empty => ConfirmedTermination::from_cgroup_v2_reaped(),
            TerminationProofBasis::LeaderAndGroupReaped => ConfirmedTermination::from_reaped_group(
                ContainmentTier::ProcessGroupOnly,
                SessionEscapeStatus::UnverifiedProcessGroupOnly,
            ),
            TerminationProofBasis::LeaderReapedGroupAbsent => {
                ConfirmedTermination::from_reaped_group_absent(
                    ContainmentTier::ProcessGroupOnly,
                    SessionEscapeStatus::UnverifiedProcessGroupOnly,
                )
            }
            TerminationProofBasis::ThreadedWorkerExited => {
                ConfirmedTermination::from_threaded_worker_exit(
                    crate::runner::RunStopped::for_test(),
                )
            }
            TerminationProofBasis::OutputReaped => {
                ConfirmedTermination::from_output_reaped(ContainmentTier::ProcessGroupOnly)
            }
        }
    }

    mod is_os_group_proof {
        use super::*;

        proptest! {
            #[test]
            fn matches_confirmed_termination_classification_for_every_member(idx in 0usize..5) {
                let basis = TerminationProofBasis::members()[idx];
                let witness = witness_for_basis(basis);
                prop_assert_eq!(witness.is_os_group_confirmed(), basis.is_os_group_proof());
                prop_assert_eq!(TerminationProofBasis::parse(basis.as_str()), Ok(basis));
            }
        }
    }

    mod is_full_tree_containment_proof {
        use super::*;

        proptest! {
            #[test]
            fn true_iff_cgroup_v2_empty(idx in 0usize..5) {
                let basis = TerminationProofBasis::members()[idx];
                let witness = witness_for_basis(basis);
                prop_assert_eq!(
                    basis.is_full_tree_containment_proof(),
                    basis == TerminationProofBasis::CgroupV2Empty
                );
                prop_assert_eq!(
                    witness.guarantees_full_tree_containment(),
                    basis.is_full_tree_containment_proof()
                );
            }
        }
    }
}

mod confirmed_termination {
    use super::*;

    mod basis {
        use super::*;

        proptest! {
            #[test]
            fn preserves_exact_construction_basis(idx in 0usize..5) {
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
                        ConfirmedTermination::from_threaded_worker_exit(crate::runner::RunStopped::for_test())
                    }
                    TerminationProofBasis::OutputReaped => {
                        let full = ConfirmedTermination::from_output_reaped(
                            ContainmentTier::FullContainment,
                        );
                        prop_assert_eq!(full.escape_status(), SessionEscapeStatus::Contained);
                        prop_assert_eq!(
                            crate::runner::CliTimeoutSecs::saturating_from_u16(0).as_u16(),
                            1
                        );
                        prop_assert_eq!(
                            crate::runner::CliTimeoutSecs::saturating_from_u16(3_601).as_u16(),
                            3_600
                        );
                        prop_assert_eq!(
                            crate::run_verdict::StoppedRun::<u8, u8>::Failed(1).verdict(false),
                            crate::run_verdict::RunVerdict::StoppedFor(1)
                        );
                        prop_assert_eq!(
                            crate::run_verdict::StoppedRun::<u8, u8>::Failed(1).verdict(true),
                            crate::run_verdict::RunVerdict::StoppedFor(1)
                        );
                        prop_assert_eq!(
                            crate::run_verdict::StoppedRun::<u8, u8>::Finished(1).verdict(false),
                            crate::run_verdict::RunVerdict::Result(1)
                        );
                        prop_assert_eq!(
                            crate::run_verdict::StoppedRun::<u8, u8>::Finished(1).verdict(true),
                            crate::run_verdict::RunVerdict::TimedOut
                        );
                        prop_assert_eq!(
                            crate::run_verdict::StoppedRun::<u8, u8>::Cancelled(1).verdict(false),
                            crate::run_verdict::RunVerdict::StoppedFor(1)
                        );
                        prop_assert_eq!(
                            crate::run_verdict::StoppedRun::<u8, u8>::Cancelled(1).verdict(true),
                            crate::run_verdict::RunVerdict::TimedOut
                        );
                        ConfirmedTermination::from_output_reaped(ContainmentTier::ProcessGroupOnly)
                    }
                };
                prop_assert_eq!(witness.basis(), basis);
            }
        }
    }

    mod containment_tier {
        use super::*;

        proptest! {
            #[test]
            fn process_group_only_never_upgrades_tier(tier_idx in 0usize..2, esc_idx in 0usize..3) {
                let tier = ContainmentTier::members()[tier_idx];
                let status = SessionEscapeStatus::members()[esc_idx];
                let group = ConfirmedTermination::from_reaped_group(tier, status);
                prop_assert!(
                    group.containment_tier().permits_escape_status(group.escape_status())
                );
                if tier.is_process_group_only() {
                    prop_assert_eq!(group.containment_tier(), ContainmentTier::ProcessGroupOnly);
                }
            }
        }
    }

    mod escape_status {
        use super::*;

        proptest! {
            #[test]
            fn process_group_only_never_produces_contained_status(
                tier_idx in 0usize..2,
                esc_idx in 0usize..3,
            ) {
                let tier = ContainmentTier::members()[tier_idx];
                let status = SessionEscapeStatus::members()[esc_idx];
                let absent = ConfirmedTermination::from_reaped_group_absent(tier, status);
                prop_assert!(
                    absent.containment_tier().permits_escape_status(absent.escape_status())
                );
                if tier.is_process_group_only() {
                    prop_assert!(!absent.escape_status().is_contained());
                }
            }
        }
    }

    mod is_os_group_confirmed {
        use super::*;

        proptest! {
            #[test]
            fn agrees_with_basis_predicate(tier_idx in 0usize..2, esc_idx in 0usize..3) {
                let tier = ContainmentTier::members()[tier_idx];
                let status = SessionEscapeStatus::members()[esc_idx];
                let group = ConfirmedTermination::from_reaped_group(tier, status);
                prop_assert_eq!(group.is_os_group_confirmed(), group.basis().is_os_group_proof());
            }
        }
    }

    mod guarantees_full_tree_containment {
        use super::*;

        proptest! {
            #[test]
            fn false_for_process_group_only_witnesses(tier_idx in 0usize..2, esc_idx in 0usize..3) {
                let tier = ContainmentTier::members()[tier_idx];
                let status = SessionEscapeStatus::members()[esc_idx];
                let group = ConfirmedTermination::from_reaped_group(tier, status);
                if tier.is_process_group_only() {
                    prop_assert!(!group.guarantees_full_tree_containment());
                }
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

    fn status_for_variant(variant: u8, body: String) -> ProcessStopStatus {
        match variant {
            0 => ProcessStopStatus::confirmed_with_output(ProcessOutput::new(
                ProcessExit::SUCCESS,
                body,
                String::new(),
            )),
            1 => ProcessStopStatus::ConfirmedStopped(ConfirmedTermination::from_reaped_group(
                ContainmentTier::ProcessGroupOnly,
                SessionEscapeStatus::UnverifiedProcessGroupOnly,
            )),
            2 => ProcessStopStatus::StillRunning,
            _ => ProcessStopStatus::Inconclusive,
        }
    }

    mod is_confirmed {
        use super::*;

        proptest! {
            #[test]
            fn confirmed_iff_termination_witness_present(variant in 0u8..4, body in "[a-z]{0,8}") {
                let status = status_for_variant(variant, body);
                prop_assert_eq!(status.is_confirmed(), status.termination().is_some());
                prop_assert_eq!(status.is_confirmed(), variant <= 1);
            }
        }
    }

    mod termination {
        use super::*;

        proptest! {
            #[test]
            fn returns_some_iff_status_is_confirmed(variant in 0u8..4, body in "[a-z]{0,8}") {
                let status = status_for_variant(variant, body);
                prop_assert_eq!(status.termination().is_some(), variant <= 1);
            }
        }
    }

    mod into_output {
        use super::*;

        proptest! {
            #[test]
            fn returns_output_iff_variant_is_confirmed_with_output(
                variant in 0u8..4,
                body in "[a-z]{0,8}",
            ) {
                let status = status_for_variant(variant, body.clone());
                let out = status.into_output();
                if variant == 0 {
                    prop_assert_eq!(out.map(|o| o.stdout), Some(body));
                } else {
                    prop_assert_eq!(out, None);
                }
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

    mod requires_direct_child_kill {
        use super::*;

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

    mod requires_zombie_probe {
        use super::*;

        proptest! {
            #[test]
            fn true_iff_permission_denied(idx in 0usize..GroupKillOutcome::COUNT) {
                let outcome = GroupKillOutcome::members()[idx];
                prop_assert_eq!(
                    outcome.requires_zombie_probe(),
                    outcome == GroupKillOutcome::PermissionDenied
                );
            }
        }
    }
}

mod group_probe_status {
    use proptest::prelude::*;
    use verin::ClosedSet as _;

    use super::super::GroupProbeStatus;

    mod confirms_no_live_members {
        use super::*;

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

    mod requires_post_reap_absence_probe {
        use super::*;

        proptest! {
            #[test]
            fn true_iff_restricted_visibility(idx in 0usize..GroupProbeStatus::COUNT) {
                let status = GroupProbeStatus::members()[idx];
                prop_assert_eq!(
                    status.requires_post_reap_absence_probe(),
                    status == GroupProbeStatus::RestrictedVisibility
                );
            }
        }
    }
}

mod proc_stat_pgid {
    use proptest::prelude::*;

    use super::super::{MAX_POSIX_PID, PosixPid, ProcStatPgid};

    fn outcome_for_tag(tag: u8, group: u32) -> ProcStatPgid {
        match tag % 3 {
            0 => ProcStatPgid::Group(group),
            1 => ProcStatPgid::Gone,
            _ => ProcStatPgid::Malformed,
        }
    }

    mod belongs_to_group {
        use super::*;

        proptest! {
            #[test]
            fn partitions_every_outcome_against_target_pgid(
                tag in any::<u8>(),
                group in 0u32..=128,
                target_raw in 1u32..=128,
            ) {
                let Some(pgid) = PosixPid::try_from_u32(target_raw) else {
                    return Err(TestCaseError::fail("target_raw must be valid PosixPid"));
                };
                let outcome = outcome_for_tag(tag, group);
                let count = usize::from(outcome.belongs_to_group(pgid))
                    + usize::from(outcome.can_skip_in_group_scan(pgid))
                    + usize::from(outcome.is_malformed());
                prop_assert_eq!(count, 1);
                prop_assert_eq!(
                    outcome.belongs_to_group(pgid),
                    outcome == ProcStatPgid::Group(target_raw)
                );
            }
        }
    }

    mod can_skip_in_group_scan {
        use super::*;

        proptest! {
            #[test]
            fn always_skips_gone_and_zero_group_for_every_posix_pid(
                target_raw in 1u32..=MAX_POSIX_PID,
                other_raw in 0u32..=128,
            ) {
                let Some(pgid) = PosixPid::try_from_u32(target_raw) else {
                    return Err(TestCaseError::fail("target_raw must be valid PosixPid"));
                };
                prop_assert!(ProcStatPgid::Gone.can_skip_in_group_scan(pgid));
                prop_assert!(ProcStatPgid::Group(0).can_skip_in_group_scan(pgid));
                prop_assert!(!ProcStatPgid::Group(target_raw).can_skip_in_group_scan(pgid));
                prop_assert_eq!(
                    ProcStatPgid::Group(other_raw).can_skip_in_group_scan(pgid),
                    other_raw != target_raw
                );
                prop_assert!(!ProcStatPgid::Malformed.can_skip_in_group_scan(pgid));
            }
        }
    }

    mod is_malformed {
        use super::*;

        proptest! {
            #[test]
            fn true_iff_malformed_variant(tag in any::<u8>(), group in any::<u32>()) {
                let outcome = outcome_for_tag(tag, group);
                prop_assert_eq!(outcome.is_malformed(), outcome == ProcStatPgid::Malformed);
            }
        }
    }
}

mod proc_status_zombie_probe {
    use proptest::prelude::*;
    use verin::ClosedSet as _;

    use super::super::ProcStatusZombieProbe;

    mod allows_group_scan_continue {
        use super::*;

        proptest! {
            #[test]
            fn closed_set_predicates_partition_all_variants(
                idx in 0usize..ProcStatusZombieProbe::COUNT,
            ) {
                let probe = ProcStatusZombieProbe::members()[idx];
                let count = usize::from(probe.allows_group_scan_continue())
                    + usize::from(probe.has_live_member())
                    + usize::from(probe.is_malformed());
                prop_assert_eq!(count, 1);
                prop_assert_eq!(probe.index(), idx);
                prop_assert_eq!(ProcStatusZombieProbe::parse(probe.as_str()), Ok(probe));
            }
        }
    }

    mod has_live_member {
        use super::*;

        proptest! {
            #[test]
            fn true_iff_alive_variant(idx in 0usize..ProcStatusZombieProbe::COUNT) {
                let probe = ProcStatusZombieProbe::members()[idx];
                prop_assert_eq!(probe.has_live_member(), probe == ProcStatusZombieProbe::Alive);
            }
        }
    }

    mod is_malformed {
        use super::*;

        proptest! {
            #[test]
            fn true_iff_malformed_variant(idx in 0usize..ProcStatusZombieProbe::COUNT) {
                let probe = ProcStatusZombieProbe::members()[idx];
                prop_assert_eq!(probe.is_malformed(), probe == ProcStatusZombieProbe::Malformed);
            }
        }
    }
}

mod child_stdin_stream {
    use proptest::prelude::*;

    use super::super::ChildStdinStream;

    mod from_writer {
        use super::*;

        proptest! {
            #[test]
            fn writes_arbitrary_ascii_payload(body in "[a-z0-9]{1,24}") {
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

                let expected = body.into_bytes();
                let written = Arc::new(Mutex::new(Vec::new()));
                let stream =
                    ChildStdinStream::from_writer(SharedBuf(Arc::clone(&written)), expected.clone());
                let finished = matches!(
                    stream.map(ChildStdinStream::into_slot),
                    Ok(super::super::super::streams::StreamSlot::Pending { rx, .. })
                        if matches!(rx.recv(), Ok(Ok(())))
                );
                prop_assert!(finished);
                let actual = written
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone();
                prop_assert_eq!(actual, expected);
            }
        }
    }

    mod ready {
        use super::*;

        proptest! {
            #[test]
            fn ready_error_debug_never_exposes_pending_state(detail in "[a-z0-9 ]{1,24}") {
                let stream = ChildStdinStream::ready(Err(std::io::Error::other(detail)));
                let dbg = format!("{stream:?}");
                prop_assert!(dbg.contains("Ready(Err)"));
            }
        }
    }

    mod pending {
        use super::*;

        proptest! {
            #[test]
            fn pending_debug_reports_pending_variant(_seed in any::<u8>()) {
                let (_tx, rx) = std::sync::mpsc::sync_channel::<std::io::Result<()>>(1);
                let stream = ChildStdinStream::pending(rx);
                let dbg = format!("{stream:?}");
                prop_assert!(dbg.contains("Pending"));
            }
        }
    }
}

mod child_output_sender {
    use proptest::prelude::*;

    use super::super::{ChildOutputStream, ProcessError};

    mod send_bytes {
        use super::*;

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
                prop_assert_eq!(slot.into_bytes(), expected);
            }
        }
    }

    mod finish {
        use super::*;

        proptest! {
            #[test]
            fn signals_eof_without_error(bytes in prop::collection::vec(any::<u8>(), 0..=32)) {
                let (tx, stream) = ChildOutputStream::paired();
                prop_assert!(tx.send_bytes(bytes.clone()));
                tx.finish();
                let mut slot = stream.into_slot();
                prop_assert_eq!(slot.poll("stdout"), Ok(true));
                prop_assert_eq!(slot.into_bytes(), bytes);
            }
        }
    }

    mod fail {
        use super::*;

        proptest! {
            #[test]
            fn propagates_io_error_detail(detail in "[a-z0-9-]{1,16}") {
                let (err_tx, err_stream) = ChildOutputStream::paired();
                err_tx.fail(std::io::Error::other(detail.clone()));
                let mut err_slot = err_stream.into_slot();
                prop_assert!(matches!(
                    err_slot.poll("stderr"),
                    Err(ProcessError::IoFailed(ref msg)) if msg.contains(&detail)
                ));
            }
        }
    }
}

mod child_output_stream {
    use proptest::prelude::*;

    use super::super::{ChildOutputStream, ProcessError};

    mod from_reader {
        use super::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(8))]

            #[test]
            fn constructs_reader_stream_for_arbitrary_bytes(bytes in prop::collection::vec(any::<u8>(), 0..=32)) {
                let stream = ChildOutputStream::from_reader(std::io::Cursor::new(bytes.clone()));
                prop_assert!(stream.is_ok());
                if let Ok(stream) = stream {
                    let mut slot = stream.into_slot();
                    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
                    while slot.poll("stdout") == Ok(false) {
                        prop_assert!(
                            std::time::Instant::now() < deadline,
                            "timed out reading cursor stream"
                        );
                        std::thread::sleep(std::time::Duration::from_millis(1));
                    }
                    prop_assert_eq!(slot.poll("stdout"), Ok(true));
                    prop_assert_eq!(slot.into_bytes(), bytes);
                }
            }
        }
    }

    mod ready {
        use super::*;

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

    mod ready_error {
        use super::*;

        proptest! {
            #[test]
            fn marks_error_state_for_any_detail(detail in "[a-z0-9-]{1,16}") {
                let stream = ChildOutputStream::ready_error(detail.clone());
                let dbg = format!("{stream:?}");
                prop_assert!(dbg.contains("has_error: true"));
                let mut slot = stream.into_slot();
                let is_io_failed = matches!(
                    slot.poll("stderr"),
                    Err(ProcessError::IoFailed(ref msg)) if msg.contains(&detail)
                );
                prop_assert!(is_io_failed);
            }
        }
    }

    mod paired {
        use super::*;

        proptest! {
            #[test]
            fn round_trips_bytes_over_paired_channel(bytes in prop::collection::vec(any::<u8>(), 0..=32)) {
                let (tx, stream) = ChildOutputStream::paired();
                prop_assert!(tx.send_bytes(bytes.clone()));
                tx.finish();
                let mut slot = stream.into_slot();
                prop_assert_eq!(slot.poll("stdout"), Ok(true));
                prop_assert_eq!(slot.into_bytes(), bytes);
            }
        }
    }
}

mod os_process_control {
    use proptest::prelude::*;

    use crate::cgroup::CgroupV2Root;
    use crate::env_policy::ChildEnvPolicy;

    use super::super::{
        CommandArgs, CommandSpec, CommandStdin, ContainmentTier, OsProcessControl,
        ProcessControlPort as _, ProgramName,
    };

    mod new {
        use super::*;

        proptest! {
            #[test]
            fn starts_without_cgroup_root(_seed in any::<u8>()) {
                let control = OsProcessControl::new();
                prop_assert_eq!(control.cgroup_v2_root(), None);
            }
        }
    }

    mod with_cgroup_v2_root {
        use super::*;

        proptest! {
            #[test]
            fn retains_configured_cgroup_root(seg in "[a-z0-9_-]{1,12}") {
                if let Ok(root) = CgroupV2Root::try_new(format!("/sys/fs/cgroup/{seg}")) {
                    let configured = OsProcessControl::with_cgroup_v2_root(root.clone());
                    prop_assert_eq!(configured.cgroup_v2_root(), Some(&root));
                }
            }
        }
    }

    mod cgroup_v2_root {
        use super::*;

        proptest! {
            #[test]
            fn returns_some_when_configured_and_none_otherwise(seg in "[a-z0-9_-]{1,12}") {
                let default_control = OsProcessControl::new();
                prop_assert_eq!(default_control.cgroup_v2_root(), None);
                if let Ok(root) = CgroupV2Root::try_new(format!("/sys/fs/cgroup/{seg}")) {
                    let configured = OsProcessControl::with_cgroup_v2_root(root.clone());
                    prop_assert_eq!(configured.cgroup_v2_root(), Some(&root));
                }
            }
        }
    }

    mod process_control_port {
        use super::*;

        fn true_spec() -> Option<CommandSpec> {
            Some(CommandSpec {
                program: ProgramName::try_new("/bin/sh".to_owned()).ok()?,
                args: CommandArgs::try_new(vec!["-c".to_owned(), "printf ok".to_owned()]).ok()?,
                stdin: CommandStdin::empty(),
                working_dir: None,
            })
        }

        mod containment_tier {
            use super::*;

            proptest! {
                #[test]
                fn never_falsely_claims_full_containment_for_nonexistent_root(seg in "[a-z0-9_-]{1,12}") {
                    prop_assert_eq!(
                        OsProcessControl::new().containment_tier(),
                        ContainmentTier::ProcessGroupOnly
                    );
                    if let Ok(root) = CgroupV2Root::try_new(format!("/sys/fs/cgroup/{seg}")) {
                        let configured = OsProcessControl::with_cgroup_v2_root(root);
                        prop_assert_eq!(
                            configured.containment_tier(),
                            ContainmentTier::ProcessGroupOnly
                        );
                    }
                }
            }
        }

        mod spawn_child {
            use super::*;

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(4))]

                #[test]
                fn spawns_and_reaps_child_cleanly(_seed in any::<u8>()) {
                    let mut control = OsProcessControl::new();
                    if let Some(spec) = true_spec() {
                        let spawned = control.spawn_child(&spec, &ChildEnvPolicy::minimal());
                        prop_assert!(spawned.is_ok());
                        if let Ok(mut child) = spawned {
                            prop_assert!(super::super::super::reap_real_child(&mut child));
                        }
                    }
                }
            }
        }

        mod start_stdin {
            use super::*;

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(4))]

                #[test]
                fn returns_none_for_empty_stdin(_seed in any::<u8>()) {
                    let mut control = OsProcessControl::new();
                    if let Some(spec) = true_spec()
                        && let Ok(mut child) = control.spawn_child(&spec, &ChildEnvPolicy::minimal())
                    {
                        prop_assert!(control.start_stdin(&mut child, &spec.stdin).ok().flatten().is_none());
                        prop_assert!(super::super::super::reap_real_child(&mut child));
                    }
                }
            }
        }

        mod start_stdout {
            use super::*;

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(4))]

                #[test]
                fn takes_stdout_pipe_at_most_once(_seed in any::<u8>()) {
                    let mut control = OsProcessControl::new();
                    if let Some(spec) = true_spec()
                        && let Ok(mut child) = control.spawn_child(&spec, &ChildEnvPolicy::minimal())
                    {
                        let stdout_stream = control.start_stdout(&mut child).ok().flatten();
                        prop_assert!(stdout_stream.is_some());
                        prop_assert!(control.start_stdout(&mut child).ok().flatten().is_none());
                        prop_assert!(super::super::super::reap_real_child(&mut child));
                        if let Some(stream) = stdout_stream {
                            prop_assert!(
                                super::super::super::drain_output_stream(stream, "stdout").is_ok()
                            );
                        }
                    }
                }
            }
        }

        mod start_stderr {
            use super::*;

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(4))]

                #[test]
                fn takes_stderr_pipe_at_most_once(_seed in any::<u8>()) {
                    let mut control = OsProcessControl::new();
                    if let Some(spec) = true_spec()
                        && let Ok(mut child) = control.spawn_child(&spec, &ChildEnvPolicy::minimal())
                    {
                        let stderr_stream = control.start_stderr(&mut child).ok().flatten();
                        prop_assert!(stderr_stream.is_some());
                        prop_assert!(control.start_stderr(&mut child).ok().flatten().is_none());
                        prop_assert!(super::super::super::reap_real_child(&mut child));
                        if let Some(stream) = stderr_stream {
                            prop_assert_eq!(
                                super::super::super::drain_output_stream(stream, "stderr"),
                                Ok(Vec::new())
                            );
                        }
                    }
                }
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

mod posix_pid {
    use super::*;

    mod core {
        use super::*;

        mod str {
            use super::*;

            mod from_str {
                use super::*;

                proptest! {
                    #[test]
                    fn agrees_with_try_from_u32_for_decimal_strings(raw in any::<u32>()) {
                        let parsed = raw.to_string().parse::<PosixPid>();
                        match PosixPid::try_from_u32(raw) {
                            Some(expected) => prop_assert_eq!(parsed.ok(), Some(expected)),
                            None => prop_assert!(parsed.is_err()),
                        }
                    }

                    #[test]
                    fn rejects_non_decimal_strings(raw in "[a-zA-Z _-]{1,16}") {
                        prop_assert!(raw.parse::<PosixPid>().is_err());
                    }
                }
            }
        }
    }
}

mod os_managed_child {
    use proptest::prelude::*;

    use crate::env_policy::ChildEnvPolicy;

    use super::super::{
        CommandArgs, CommandSpec, CommandStdin, ContainmentTier, GroupProbeStatus,
        LeaderPollStatus, ManagedChildPort as _, OsManagedChild, OsProcessControl,
        ProcessControlPort as _, ProgramName,
    };

    fn spawn_sleep_child() -> Option<OsManagedChild> {
        spawn_shell_child("exec sleep 30")
    }

    fn spawn_shell_child(script: &str) -> Option<OsManagedChild> {
        let mut control = OsProcessControl::new();
        let spec = CommandSpec {
            program: ProgramName::try_new("/bin/sh".to_owned()).ok()?,
            args: CommandArgs::try_new(vec!["-c".to_owned(), script.to_owned()]).ok()?,
            stdin: CommandStdin::empty(),
            working_dir: None,
        };
        control.spawn_child(&spec, &ChildEnvPolicy::minimal()).ok()
    }

    mod managed_child_port {
        use super::*;

        mod poll_leader_state {
            use super::*;

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(4))]

                #[test]
                fn observes_running_while_active(_seed in any::<u8>()) {
                    if let Some(mut child) = spawn_sleep_child() {
                        prop_assert_eq!(child.poll_leader_state().ok(), Some(LeaderPollStatus::Running));
                        prop_assert!(super::super::super::reap_real_child(&mut child));
                    }
                }

                #[cfg(target_os = "macos")]
                #[test]
                fn preserves_exit_until_reaped(code in any::<u8>(), polls in 2..=5) {
                    use std::time::{Duration, Instant};

                    use crate::runner::{ExitCode, ProcessExit};

                    for (script, expected) in [
                        (format!("read line; exit {code}"), ProcessExit::Exited(ExitCode::new(code))),
                        ("read line; kill -KILL $$".to_owned(), ProcessExit::Signaled),
                    ] {
                        let mut child = spawn_shell_child(&script).expect("shell child");

                        for _ in 0..polls {
                            prop_assert_eq!(child.poll_leader_state()?, LeaderPollStatus::Running);
                        }
                        drop(child.child.stdin.take());
                        let deadline = Instant::now() + Duration::from_secs(60);
                        let mut state = child.poll_leader_state()?;
                        while state == LeaderPollStatus::Running {
                            prop_assert!(Instant::now() < deadline, "child still running: {script}");
                            std::thread::yield_now();
                            state = child.poll_leader_state()?;
                        }

                        prop_assert_eq!(state, LeaderPollStatus::ExitedUnreaped);
                        prop_assert_eq!(child.poll_leader_state()?, LeaderPollStatus::ExitedUnreaped);
                        prop_assert_eq!(child.try_wait_exit()?, Some(expected));
                        prop_assert_eq!(
                            child.poll_leader_state().unwrap_err().raw_os_error(),
                            Some(rustix::io::Errno::CHILD.raw_os_error())
                        );
                    }
                }
            }
        }

        mod try_wait_exit {
            use super::*;

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(4))]

                #[test]
                fn returns_none_while_active(_seed in any::<u8>()) {
                    if let Some(mut child) = spawn_sleep_child() {
                        prop_assert_eq!(child.try_wait_exit().ok(), Some(None));
                        prop_assert!(super::super::super::reap_real_child(&mut child));
                    }
                }
            }
        }

        mod kill_process_group {
            use super::*;

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(4))]

                #[test]
                fn signals_process_group_without_error(_seed in any::<u8>()) {
                    if let Some(mut child) = spawn_sleep_child() {
                        prop_assert!(child.kill_process_group().is_ok());
                        prop_assert!(super::super::super::reap_real_child(&mut child));
                    }
                }
            }
        }

        mod kill_direct_child {
            use super::*;

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(4))]

                #[test]
                fn kills_direct_child_without_error(_seed in any::<u8>()) {
                    if let Some(mut child) = spawn_sleep_child() {
                        prop_assert!(child.kill_direct_child().is_ok());
                        prop_assert!(super::super::super::reap_real_child(&mut child));
                    }
                }
            }
        }

        mod probe_group_has_only_zombies {
            use super::*;

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(4))]

                #[test]
                fn returns_false_for_live_sleep_child(_seed in any::<u8>()) {
                    if let Some(mut child) = spawn_sleep_child() {
                        prop_assert_eq!(child.probe_group_has_only_zombies().ok(), Some(false));
                        prop_assert!(super::super::super::reap_real_child(&mut child));
                    }
                }
            }
        }

        mod probe_group_stopped {
            use super::*;

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(4))]

                #[test]
                fn confirms_no_live_members_after_reap(_seed in any::<u8>()) {
                    if let Some(mut child) = spawn_sleep_child() {
                        prop_assert!(super::super::super::reap_real_child(&mut child));
                        prop_assert_eq!(
                            child.probe_group_stopped().ok(),
                            Some(GroupProbeStatus::NoLiveMembers)
                        );
                    }
                }
            }
        }

        mod probe_reaped_group_absent {
            use super::*;

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(4))]

                #[test]
                fn reports_absent_after_reap(_seed in any::<u8>()) {
                    if let Some(mut child) = spawn_sleep_child() {
                        prop_assert!(super::super::super::reap_real_child(&mut child));
                        prop_assert_eq!(child.probe_reaped_group_absent().ok(), Some(true));
                    }
                }
            }
        }

        mod containment_tier {
            use super::*;

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(4))]

                #[test]
                fn reports_process_group_only_without_cgroup(_seed in any::<u8>()) {
                    if let Some(mut child) = spawn_sleep_child() {
                        prop_assert_eq!(child.containment_tier(), ContainmentTier::ProcessGroupOnly);
                        prop_assert!(super::super::super::reap_real_child(&mut child));
                    }
                }
            }
        }

        mod finalize_containment {
            use super::*;

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(4))]

                #[test]
                fn succeeds_after_reap(_seed in any::<u8>()) {
                    if let Some(mut child) = spawn_sleep_child() {
                        prop_assert!(super::super::super::reap_real_child(&mut child));
                        prop_assert!(child.finalize_containment().is_ok());
                    }
                }
            }
        }
    }
}

mod std_process_runner {
    use super::super::{
        ProcStatPgid, parse_proc_stat_pgid, proc_mountinfo_has_unrestricted_visibility,
    };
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

    mod new {
        use proptest::prelude::*;

        use super::super::super::{CliTimeoutSecs, StdProcessRunner};

        proptest! {
            #[test]
            fn defaults_to_default_timeout(_seed in any::<u8>()) {
                let runner = StdProcessRunner::new();
                prop_assert_eq!(runner.timeout(), CliTimeoutSecs::DEFAULT);
            }
        }
    }

    mod with_clock {
        use proptest::prelude::*;
        use symbiote_runtime::{ClockPort as _, ManualClock, MonotonicInstant};

        use super::super::super::StdProcessRunner;

        proptest! {
            #[test]
            fn preserves_injected_clock_instant(ms in 0u64..100_000) {
                let clock = ManualClock::new();
                let _ = clock.advance_millis(ms);
                let runner = StdProcessRunner::with_clock(clock);
                prop_assert_eq!(runner.clock().now(), MonotonicInstant::from_millis(ms));
            }
        }
    }

    mod with_clock_and_timeout {
        use proptest::prelude::*;
        use symbiote_runtime::ManualClock;

        use super::super::super::{CliTimeoutSecs, MAX_CLI_TIMEOUT_SECS, StdProcessRunner};

        proptest! {
            #[test]
            fn preserves_explicit_timeout(secs in 1u16..=MAX_CLI_TIMEOUT_SECS) {
                if let Some(nz) = core::num::NonZeroU16::new(secs)
                    && let Ok(timeout) = CliTimeoutSecs::try_new(nz)
                {
                    let runner =
                        StdProcessRunner::with_clock_and_timeout(ManualClock::new(), timeout);
                    prop_assert_eq!(runner.timeout(), timeout);
                }
            }
        }
    }

    mod with_timeout {
        use proptest::prelude::*;

        use super::super::super::{CliTimeoutSecs, MAX_CLI_TIMEOUT_SECS, StdProcessRunner};

        proptest! {
            #[test]
            fn updates_timeout_to_any_valid_value(secs in 1u16..=MAX_CLI_TIMEOUT_SECS) {
                if let Some(nz) = core::num::NonZeroU16::new(secs)
                    && let Ok(timeout) = CliTimeoutSecs::try_new(nz)
                {
                    let runner = StdProcessRunner::new().with_timeout(timeout);
                    prop_assert_eq!(runner.timeout(), timeout);
                }
            }
        }
    }

    mod with_env_policy {
        use proptest::prelude::*;

        use crate::env_policy::ChildEnvPolicy;

        use super::super::super::StdProcessRunner;

        proptest! {
            #[test]
            fn records_configured_env_policy(use_proxy in any::<bool>()) {
                let policy = if use_proxy {
                    ChildEnvPolicy::network_proxy_and_ca()
                } else {
                    ChildEnvPolicy::minimal()
                };
                let runner = StdProcessRunner::new().with_env_policy(policy.clone());
                prop_assert_eq!(runner.env_policy(), &policy);
            }
        }
    }

    mod timeout {
        use proptest::prelude::*;

        use super::super::super::{CliTimeoutSecs, MAX_CLI_TIMEOUT_SECS, StdProcessRunner};

        proptest! {
            #[test]
            fn returns_exact_configured_timeout(secs in 1u16..=MAX_CLI_TIMEOUT_SECS) {
                if let Some(nz) = core::num::NonZeroU16::new(secs)
                    && let Ok(timeout) = CliTimeoutSecs::try_new(nz)
                {
                    let runner = StdProcessRunner::new().with_timeout(timeout);
                    prop_assert_eq!(runner.timeout(), timeout);
                }
            }
        }
    }

    mod env_policy {
        use proptest::prelude::*;

        use crate::env_policy::ChildEnvPolicy;

        use super::super::super::StdProcessRunner;

        proptest! {
            #[test]
            fn defaults_to_minimal_zero_secret_policy(_seed in any::<u8>()) {
                let runner = StdProcessRunner::new();
                prop_assert_eq!(runner.env_policy(), &ChildEnvPolicy::minimal());
            }
        }
    }

    mod clock {
        use proptest::prelude::*;
        use symbiote_runtime::{ClockPort as _, ManualClock, MonotonicInstant};

        use super::super::super::StdProcessRunner;

        proptest! {
            #[test]
            fn exposes_current_clock_time(ms in 0u64..100_000) {
                let clock = ManualClock::new();
                let _ = clock.advance_millis(ms);
                let runner = StdProcessRunner::with_clock(clock);
                prop_assert_eq!(runner.clock().now(), MonotonicInstant::from_millis(ms));
            }
        }
    }

    mod process_runner {
        use std::sync::atomic::AtomicBool;

        use proptest::prelude::*;

        use crate::env_policy::ChildEnvPolicy;

        use super::super::super::{
            CliTimeoutSecs, CommandArgs, CommandSpec, CommandStdin, MAX_CLI_TIMEOUT_SECS,
            ProcessError, ProcessRunner, ProgramName, StdProcessRunner,
        };

        fn echo_spec(token: &str) -> Option<CommandSpec> {
            Some(CommandSpec {
                program: ProgramName::try_new("/bin/sh".to_owned()).ok()?,
                args: CommandArgs::try_new(vec!["-c".to_owned(), format!("printf '%s' '{token}'")])
                    .ok()?,
                stdin: CommandStdin::empty(),
                working_dir: None,
            })
        }

        mod max_timeout {
            use super::*;

            proptest! {
                #[test]
                fn returns_some_configured_timeout(secs in 1u16..=MAX_CLI_TIMEOUT_SECS) {
                    if let Some(nz) = core::num::NonZeroU16::new(secs)
                        && let Ok(timeout) = CliTimeoutSecs::try_new(nz)
                    {
                        let runner = StdProcessRunner::new().with_timeout(timeout);
                        prop_assert_eq!(ProcessRunner::max_timeout(&runner), Some(timeout));
                    }
                }
            }
        }

        mod run {
            use super::*;
            use symbiote_adapter_cli::{ProcessExit, ProcessOutput};

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(4))]

                #[test]
                fn releases_a_full_queue_when_starting_the_worker_fails(last in "[a-z]{1,128}") {
                    symbiote_adapter_cli::worker_log::test_support::check_failed_start(&last);
                }

                #[cfg(unix)]
                #[test]
                fn accepts_the_leaders_last_line_without_eof(text in "[a-z🦀]{1,128}") {
                    let answer = format!(r#"{{"type":"agent_message","text":"{text}"}}"#);
                    let log = format!("{{\"type\":\"turn.started\"}}\n{answer}");
                    let (mut runner, spec, pipe) = symbiote_adapter_cli::worker_log::test_support::held_open(&log);

                    let result = runner.run(&spec);

                    prop_assert_eq!(result, Ok(ProcessOutput::new(ProcessExit::SUCCESS, answer, "")));
                    prop_assert!(!pipe.send_bytes(b"late".to_vec()));
                }

                #[test]
                fn drains_the_last_line_from_a_full_queue(text in "[a-z🦀]{1,128}") {
                    let answer = format!(r#"{{"type":"agent_message","text":"{text}"}}"#);
                    let (mut runner, spec, reader) = symbiote_adapter_cli::worker_log::test_support::full_queue(&answer);

                    let result = runner.run(&spec);

                    prop_assert_eq!(result, Ok(ProcessOutput::new(ProcessExit::SUCCESS, answer, "")));
                    prop_assert_eq!(
                        reader.recv_timeout(std::time::Duration::from_secs(5)),
                        Err(std::sync::mpsc::RecvTimeoutError::Disconnected)
                    );
                }

                #[test]
                fn captures_stdout_for_alphanumeric_token(token in "[a-z0-9]{1,8}") {
                    let mut runner = StdProcessRunner::new();
                    if let Some(spec) = echo_spec(&token) {
                        let out = runner.run(&spec);
                        prop_assert_eq!(out.map(|o| o.stdout), Ok(token));
                    }
                }
            }
        }

        mod run_with_timeout {
            use super::*;

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(4))]

                #[test]
                fn captures_stdout_with_explicit_timeout(token in "[a-z0-9]{1,8}") {
                    let mut runner = StdProcessRunner::new();
                    if let Some(spec) = echo_spec(&token) {
                        let out = runner.run_with_timeout(&spec, CliTimeoutSecs::const_new::<5>());
                        prop_assert_eq!(out.map(|o| o.stdout), Ok(token));
                    }
                }
            }
        }

        mod run_with_budget {
            use super::*;

            proptest! {
                #[test]
                fn zero_budget_always_times_out_before_spawn(secs in 1u16..=MAX_CLI_TIMEOUT_SECS) {
                    if let Some(nz) = core::num::NonZeroU16::new(secs)
                        && let Ok(timeout) = CliTimeoutSecs::try_new(nz)
                        && let Some(spec) = echo_spec("ok")
                    {
                        let mut runner = StdProcessRunner::new();
                        let timed_out = matches!(
                            runner.run_with_budget(&spec, timeout, 0),
                            Err(ProcessError::TimedOut { .. })
                        );
                        prop_assert!(timed_out);
                    }
                }
            }
        }

        mod run_cancellable {
            use super::*;

            proptest! {
                #[test]
                fn pre_cancelled_flag_returns_ok_none(_seed in any::<u8>()) {
                    let mut runner = StdProcessRunner::new();
                    if let Some(spec) = echo_spec("ok") {
                        let cancelled = AtomicBool::new(true);
                        prop_assert_eq!(runner.run_cancellable(&spec, &cancelled), Ok(None));
                    }
                }
            }
        }

        mod run_cancellable_with_timeout {
            use super::*;

            proptest! {
                #[test]
                fn pre_cancelled_flag_returns_ok_none(secs in 1u16..=MAX_CLI_TIMEOUT_SECS) {
                    if let Some(nz) = core::num::NonZeroU16::new(secs)
                        && let Ok(timeout) = CliTimeoutSecs::try_new(nz)
                        && let Some(spec) = echo_spec("ok")
                    {
                        let mut runner = StdProcessRunner::new();
                        let cancelled = AtomicBool::new(true);
                        prop_assert_eq!(
                            runner.run_cancellable_with_timeout(&spec, timeout, &cancelled),
                            Ok(None)
                        );
                    }
                }
            }
        }

        mod run_cancellable_with_budget {
            use super::*;

            proptest! {
                #[test]
                fn pre_cancelled_flag_returns_ok_none(budget_ms in 0u64..10_000) {
                    if let Some(spec) = echo_spec("ok") {
                        let mut runner = StdProcessRunner::new();
                        let cancelled = AtomicBool::new(true);
                        prop_assert_eq!(
                            runner.run_cancellable_with_budget(
                                &spec,
                                CliTimeoutSecs::const_new::<5>(),
                                budget_ms,
                                &cancelled,
                            ),
                            Ok(None)
                        );
                    }
                }
            }
        }

        mod run_with_stop_handle {
            use super::*;

            proptest! {
                #[test]
                fn pre_cancelled_flag_returns_ok_none(budget_ms in 0u64..10_000) {
                    if let Some(spec) = echo_spec("ok") {
                        let mut runner = StdProcessRunner::new();
                        let cancelled = AtomicBool::new(true);
                        prop_assert!(matches!(
                            runner.run_with_stop_handle(
                                &spec,
                                Some(CliTimeoutSecs::const_new::<5>()),
                                Some(budget_ms),
                                Some(&cancelled),
                            ),
                            Ok(None)
                        ));
                    }
                }
            }
        }

        mod run_with_env_policy {
            use super::*;

            proptest! {
                #[test]
                fn pre_cancelled_flag_preserves_default_policy(_seed in any::<u8>()) {
                    if let Some(spec) = echo_spec("ok") {
                        let mut runner = StdProcessRunner::new();
                        let cancelled = AtomicBool::new(true);
                        let policy = ChildEnvPolicy::network_proxy_and_ca();
                        prop_assert!(matches!(
                            runner.run_with_env_policy(
                                &spec,
                                &policy,
                                Some(CliTimeoutSecs::const_new::<5>()),
                                Some(1_000),
                                Some(&cancelled),
                            ),
                            Ok(None)
                        ));
                        prop_assert_eq!(runner.env_policy(), &ChildEnvPolicy::minimal());
                    }
                }
            }
        }
    }

    mod process_spawner {
        use proptest::prelude::*;

        use crate::env_policy::ChildEnvPolicy;

        use super::super::super::{
            CliTimeoutSecs, CommandArgs, CommandSpec, CommandStdin, MAX_CLI_TIMEOUT_SECS,
            ProcessError, ProcessFailure, ProcessSpawner, ProgramName, StdProcessRunner,
        };

        fn echo_spec(token: &str) -> Option<CommandSpec> {
            Some(CommandSpec {
                program: ProgramName::try_new("/bin/sh".to_owned()).ok()?,
                args: CommandArgs::try_new(vec!["-c".to_owned(), format!("printf '%s' '{token}'")])
                    .ok()?,
                stdin: CommandStdin::empty(),
                working_dir: None,
            })
        }

        mod max_timeout {
            use super::*;

            proptest! {
                #[test]
                fn returns_some_configured_timeout(secs in 1u16..=MAX_CLI_TIMEOUT_SECS) {
                    if let Some(nz) = core::num::NonZeroU16::new(secs)
                        && let Ok(timeout) = CliTimeoutSecs::try_new(nz)
                    {
                        let spawner = StdProcessRunner::new().with_timeout(timeout);
                        prop_assert_eq!(ProcessSpawner::max_timeout(&spawner), Some(timeout));
                    }
                }
            }
        }

        mod spawn {
            use super::*;

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(4))]

                #[test]
                fn spawns_handle_that_kills_cleanly(token in "[a-z0-9]{1,8}") {
                    let mut spawner = StdProcessRunner::new();
                    if let Some(spec) = echo_spec(&token) {
                        let spawned = spawner.spawn(&spec);
                        prop_assert!(spawned.is_ok());
                        if let Ok(mut handle) = spawned {
                            prop_assert!(crate::runner::proptests::is_killed_in_time(&mut handle));
                        }
                    }
                }
            }
        }

        mod spawn_with_timeout {
            use super::*;

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(4))]

                #[test]
                fn spawns_handle_under_timeout(token in "[a-z0-9]{1,8}") {
                    let mut spawner = StdProcessRunner::new();
                    if let Some(spec) = echo_spec(&token) {
                        let spawned =
                            spawner.spawn_with_timeout(&spec, CliTimeoutSecs::const_new::<5>());
                        prop_assert!(spawned.is_ok());
                        if let Ok(mut handle) = spawned {
                            prop_assert!(crate::runner::proptests::is_killed_in_time(&mut handle));
                        }
                    }
                }
            }
        }

        mod spawn_with_budget {
            use super::*;

            proptest! {
                #[test]
                fn rejects_zero_budget_without_spawning(secs in 1u16..=MAX_CLI_TIMEOUT_SECS) {
                    if let Some(nz) = core::num::NonZeroU16::new(secs)
                        && let Ok(timeout) = CliTimeoutSecs::try_new(nz)
                        && let Some(spec) = echo_spec("ok")
                    {
                        let mut spawner = StdProcessRunner::new();
                        let timed_out = matches!(
                            spawner.spawn_with_budget(&spec, timeout, 0),
                            Err(ProcessError::TimedOut { .. })
                        );
                        prop_assert!(timed_out);
                    }
                }
            }
        }

        mod spawn_with_stop_handle {
            use super::*;

            proptest! {
                #[test]
                fn returns_confirmed_timeout_on_zero_budget(secs in 1u16..=MAX_CLI_TIMEOUT_SECS) {
                    if let Some(nz) = core::num::NonZeroU16::new(secs)
                        && let Ok(timeout) = CliTimeoutSecs::try_new(nz)
                        && let Some(spec) = echo_spec("ok")
                    {
                        let mut spawner = StdProcessRunner::new();
                        let timed_out = matches!(
                            spawner.spawn_with_stop_handle(&spec, Some(timeout), Some(0)),
                            Err(ProcessFailure::Terminal(ProcessError::TimedOut { .. }))
                        );
                        prop_assert!(timed_out);
                    }
                }
            }
        }

        mod spawn_with_env_policy {
            use super::*;

            proptest! {
                #[test]
                fn rejects_zero_budget_without_mutating_default_policy(_seed in any::<u8>()) {
                    if let Some(spec) = echo_spec("ok") {
                        let mut spawner = StdProcessRunner::new();
                        let policy = ChildEnvPolicy::network_proxy_and_ca();
                        let timed_out = matches!(
                            spawner.spawn_with_env_policy(
                                &spec,
                                &policy,
                                Some(CliTimeoutSecs::const_new::<5>()),
                                Some(0),
                            ),
                            Err(ProcessFailure::Terminal(ProcessError::TimedOut { .. }))
                        );
                        prop_assert!(timed_out);
                        prop_assert_eq!(spawner.env_policy(), &ChildEnvPolicy::minimal());
                    }
                }
            }
        }
    }

    proptest! {
        #[test]
        fn parse_proc_stat_pgid_handles_arbitrary_raw_comm_bytes(
            pid in 1u32..100_000,
            comm in prop::collection::vec(any::<u8>(), 0..=32),
            ppid in 0u32..100_000,
            pgid in 0u32..100_000,
            sid in 1u32..100_000,
        ) {
            let mut record = format!("{pid} (").into_bytes();
            record.extend_from_slice(&comm);
            record.extend_from_slice(format!(") S {ppid} {pgid} {sid}\n").as_bytes());
            prop_assert_eq!(parse_proc_stat_pgid(&record), ProcStatPgid::Group(pgid));

            let mut gone_record = format!("{pid} (").into_bytes();
            gone_record.extend_from_slice(&comm);
            gone_record.extend_from_slice(b") X 0 -1 -1 0 -1\n");
            prop_assert_eq!(parse_proc_stat_pgid(&gone_record), ProcStatPgid::Gone);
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

mod std_spawned_process {
    use proptest::prelude::*;

    use super::super::{
        CommandArgs, CommandSpec, CommandStdin, ProcessSpawner as _, ProgramName,
        SpawnedProcess as _, StdProcessRunner,
    };

    mod drop {
        use super::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(4))]

            #[test]
            fn reaps_the_child_and_releases_a_reader_on_its_last_send(last in "[a-z]{1,512}") {
                let (mut runner, spec, reader) = symbiote_adapter_cli::worker_log::test_support::full_queue(&last);
                let (reaped, exit) = std::sync::mpsc::channel();
                runner.control_mut().reaped = Some(reaped);
                let handle = runner.spawn(&spec).expect("scripted worker");

                drop(handle);

                prop_assert_eq!(exit.try_recv(), Ok(()));
                prop_assert_eq!(
                    reader.recv_timeout(std::time::Duration::from_secs(5)),
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected)
                );
            }
        }
    }

    fn sleep_spec() -> Option<CommandSpec> {
        Some(CommandSpec {
            program: ProgramName::try_new("/bin/sh".to_owned()).ok()?,
            args: CommandArgs::try_new(vec!["-c".to_owned(), "exec sleep 30".to_owned()]).ok()?,
            stdin: CommandStdin::empty(),
            working_dir: None,
        })
    }

    mod spawned_process {
        use super::*;

        mod try_wait {
            use std::io;
            use std::sync::Arc;

            use symbiote_runtime::ManualClock;

            use super::*;
            use crate::{
                ChildEnvPolicy, ChildOutputStream, ChildStdinStream, GroupKillOutcome,
                GroupProbeStatus, LeaderPollStatus, ManagedChildPort, ProcessControlPort,
                ProcessError, ProcessExit, ProcessRunner as _,
            };

            struct PropPostExitFaultChild {
                live_forever: bool,
                leader_never_reaps: bool,
            }

            impl ManagedChildPort for PropPostExitFaultChild {
                fn poll_leader_state(&mut self) -> io::Result<LeaderPollStatus> {
                    Ok(LeaderPollStatus::ExitedUnreaped)
                }
                fn try_wait_exit(&mut self) -> io::Result<Option<ProcessExit>> {
                    if self.leader_never_reaps { Ok(None) } else { Ok(Some(ProcessExit::SUCCESS)) }
                }
                fn kill_process_group(&mut self) -> io::Result<GroupKillOutcome> {
                    Ok(GroupKillOutcome::Signaled)
                }
                fn kill_direct_child(&mut self) -> io::Result<()> {
                    Ok(())
                }
                fn probe_group_stopped(&mut self) -> io::Result<GroupProbeStatus> {
                    if self.live_forever {
                        Ok(GroupProbeStatus::LiveMembersRemain)
                    } else {
                        Ok(GroupProbeStatus::NoLiveMembers)
                    }
                }
                fn adopt_orphan_on_drop(&self) -> bool {
                    false
                }
            }

            struct PropPostExitFaultControl {
                live_forever: bool,
                leader_never_reaps: bool,
            }

            impl ProcessControlPort for PropPostExitFaultControl {
                type Child = PropPostExitFaultChild;

                fn spawn_child(
                    &mut self,
                    _spec: &CommandSpec,
                    _env_policy: &ChildEnvPolicy,
                ) -> io::Result<Self::Child> {
                    Ok(PropPostExitFaultChild {
                        live_forever: self.live_forever,
                        leader_never_reaps: self.leader_never_reaps,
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
                    Ok(Some(ChildOutputStream::ready(b"answer".to_vec())))
                }
                fn start_stderr(
                    &mut self,
                    _child: &mut Self::Child,
                ) -> io::Result<Option<ChildOutputStream>> {
                    Ok(None)
                }
            }

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(4))]

                #[test]
                fn returns_none_while_sleep_is_running(_seed in any::<u8>()) {
                    let mut spawner = StdProcessRunner::new();
                    let handle = sleep_spec().and_then(|spec| spawner.spawn(&spec).ok());
                    prop_assert!(handle.is_some());
                    if let Some(mut handle) = handle {
                        prop_assert_eq!(handle.try_wait(), Ok(None));
                        prop_assert!(crate::runner::proptests::is_killed_in_time(&mut handle));
                    }
                }

                #[test]
                fn distinguishes_leader_not_reaped_from_post_exit_group_exhaustion(
                    _seed in any::<u8>(),
                ) {
                    let spec = CommandSpec {
                        program: ProgramName::AGY,
                        args: CommandArgs::empty(),
                        stdin: CommandStdin::empty(),
                        working_dir: None,
                    };

                    // LeaderNotReaped -> immediate IoFailed.
                    let mut unreaped_runner = StdProcessRunner::with_clock_and_control(
                        Arc::new(ManualClock::new()),
                        PropPostExitFaultControl { live_forever: false, leader_never_reaps: true },
                    );
                    if let Ok(mut handle) = unreaped_runner.spawn(&spec) {
                        prop_assert!(matches!(handle.try_wait(), Err(ProcessError::IoFailed(_))));
                    }

                    // Live group members forever -> run() exhausts post-exit retries with UnconfirmedTermination.
                    let mut stuck_runner = StdProcessRunner::with_clock_and_control(
                        Arc::new(ManualClock::new()),
                        PropPostExitFaultControl { live_forever: true, leader_never_reaps: false },
                    );
                    prop_assert!(matches!(
                        stuck_runner.run(&spec),
                        Err(ProcessError::UnconfirmedTermination(_))
                    ));
                }
            }
        }

        mod kill {
            use super::*;

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(4))]

                #[test]
                fn terminates_and_is_idempotent(_seed in any::<u8>()) {
                    let mut spawner = StdProcessRunner::new();
                    let handle = sleep_spec().and_then(|spec| spawner.spawn(&spec).ok());
                    prop_assert!(handle.is_some());
                    if let Some(mut handle) = handle {
                        prop_assert!(crate::runner::proptests::is_killed_in_time(&mut handle));
                        prop_assert_eq!(handle.kill(), Ok(()));
                    }
                }
            }
        }

        mod poll_stop_status {
            use super::*;

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(4))]

                #[test]
                fn confirms_stop_after_kill(_seed in any::<u8>()) {
                    let mut spawner = StdProcessRunner::new();
                    let handle = sleep_spec().and_then(|spec| spawner.spawn(&spec).ok());
                    prop_assert!(handle.is_some());
                    if let Some(mut handle) = handle {
                        prop_assert!(crate::runner::proptests::is_killed_in_time(&mut handle));
                        prop_assert!(handle.poll_stop_status().is_confirmed());
                    }
                }
            }
        }

        mod poll_stop_status_after_kill_exhaustion {
            use std::io;
            use std::sync::Arc;
            use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

            use symbiote_runtime::ManualClock;

            use super::*;
            use crate::{
                ChildEnvPolicy, ChildOutputStream, ChildStdinStream, CommandArgs, CommandSpec,
                CommandStdin, GroupKillOutcome, GroupProbeStatus, LeaderPollStatus,
                ManagedChildPort, ProcessControlPort, ProcessExit, ProcessStopStatus, ProgramName,
            };

            struct PropRestrictedChild {
                reaps: Arc<AtomicUsize>,
                kills: Arc<AtomicUsize>,
                descendant_alive: Arc<AtomicBool>,
                reaped: bool,
            }

            impl ManagedChildPort for PropRestrictedChild {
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

            struct PropRestrictedControl {
                reaps: Arc<AtomicUsize>,
                kills: Arc<AtomicUsize>,
                descendant_alive: Arc<AtomicBool>,
            }

            impl ProcessControlPort for PropRestrictedControl {
                type Child = PropRestrictedChild;
                fn spawn_child(
                    &mut self,
                    _spec: &CommandSpec,
                    _env_policy: &ChildEnvPolicy,
                ) -> io::Result<Self::Child> {
                    Ok(PropRestrictedChild {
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

            proptest! {
                #[test]
                fn reaps_once_and_confirms_iff_descendants_absent(
                    initial_alive in any::<bool>(),
                    extra_polls in 1usize..=4,
                ) {
                    let reaps = Arc::new(AtomicUsize::new(0));
                    let kills = Arc::new(AtomicUsize::new(0));
                    let descendant_alive = Arc::new(AtomicBool::new(initial_alive));
                    let mut runner = StdProcessRunner::with_clock_and_control(
                        Arc::new(ManualClock::new()),
                        PropRestrictedControl {
                            reaps: Arc::clone(&reaps),
                            kills: Arc::clone(&kills),
                            descendant_alive: Arc::clone(&descendant_alive),
                        },
                    );
                    if let Ok(program) = ProgramName::try_new("cli".to_owned()) {
                        let spec = CommandSpec {
                            program,
                            args: CommandArgs::empty(),
                            stdin: CommandStdin::empty(),
                            working_dir: None,
                        };
                        if let Ok(mut handle) = runner.spawn(&spec) {
                            prop_assert!(handle.kill().is_err());
                            prop_assert_eq!(handle.poll_stop_status(), ProcessStopStatus::Inconclusive);
                            prop_assert_eq!(reaps.load(Ordering::Acquire), 0);

                            if initial_alive {
                                for _ in 0..extra_polls {
                                    prop_assert_eq!(
                                        handle.poll_stop_status_after_kill_exhaustion(),
                                        ProcessStopStatus::StillRunning
                                    );
                                }
                                prop_assert_eq!(reaps.load(Ordering::Acquire), 1);
                                descendant_alive.store(false, Ordering::Release);
                            }
                            prop_assert!(handle.poll_stop_status_after_kill_exhaustion().is_confirmed());
                            prop_assert_eq!(reaps.load(Ordering::Acquire), 1);
                            prop_assert_eq!(kills.load(Ordering::Acquire), 1);
                        }
                    }
                }
            }
        }

        mod adopt_orphan_on_drop {
            use super::*;

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(4))]

                #[test]
                fn returns_true_for_os_spawned_child(_seed in any::<u8>()) {
                    let mut spawner = StdProcessRunner::new();
                    let handle = sleep_spec().and_then(|spec| spawner.spawn(&spec).ok());
                    prop_assert!(handle.is_some());
                    if let Some(mut handle) = handle {
                        prop_assert!(handle.adopt_orphan_on_drop());
                        prop_assert!(crate::runner::proptests::is_killed_in_time(&mut handle));
                    }
                }
            }
        }

        mod is_awaiting_post_exit_confirmation {
            use std::io;
            use std::sync::Arc;

            use symbiote_runtime::ManualClock;

            use super::*;
            use crate::{
                ChildEnvPolicy, ChildOutputStream, ChildStdinStream, CommandArgs, CommandSpec,
                CommandStdin, GroupKillOutcome, GroupProbeStatus, LeaderPollStatus,
                ManagedChildPort, ProcessControlPort, ProcessExit, ProgramName,
            };

            struct PropLifecycleChild {
                exited: bool,
                live_members: usize,
            }

            impl ManagedChildPort for PropLifecycleChild {
                fn poll_leader_state(&mut self) -> io::Result<LeaderPollStatus> {
                    if self.exited {
                        Ok(LeaderPollStatus::ExitedUnreaped)
                    } else {
                        Ok(LeaderPollStatus::Running)
                    }
                }
                fn try_wait_exit(&mut self) -> io::Result<Option<ProcessExit>> {
                    Ok(Some(ProcessExit::SUCCESS))
                }
                fn kill_process_group(&mut self) -> io::Result<GroupKillOutcome> {
                    Ok(GroupKillOutcome::Signaled)
                }
                fn kill_direct_child(&mut self) -> io::Result<()> {
                    Ok(())
                }
                fn probe_group_stopped(&mut self) -> io::Result<GroupProbeStatus> {
                    if self.live_members == 0 {
                        return Ok(GroupProbeStatus::NoLiveMembers);
                    }
                    self.live_members -= 1;
                    Ok(GroupProbeStatus::LiveMembersRemain)
                }
                fn adopt_orphan_on_drop(&self) -> bool {
                    false
                }
            }

            struct PropLifecycleControl {
                exited: bool,
                live_members: usize,
                stdout: Option<ChildOutputStream>,
            }

            impl ProcessControlPort for PropLifecycleControl {
                type Child = PropLifecycleChild;

                fn spawn_child(
                    &mut self,
                    _spec: &CommandSpec,
                    _env_policy: &ChildEnvPolicy,
                ) -> io::Result<Self::Child> {
                    Ok(PropLifecycleChild { exited: self.exited, live_members: self.live_members })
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
                    Ok(self.stdout.take())
                }
                fn start_stderr(
                    &mut self,
                    _child: &mut Self::Child,
                ) -> io::Result<Option<ChildOutputStream>> {
                    Ok(None)
                }
            }

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(8))]

                #[test]
                fn matches_lifecycle_phase_across_running_confirming_draining_and_confirmed(
                    extra_looks in 1usize..=20usize,
                ) {
                    let spec = CommandSpec {
                        program: ProgramName::AGY,
                        args: CommandArgs::empty(),
                        stdin: CommandStdin::empty(),
                        working_dir: None,
                    };

                    // Running -> false.
                    let mut run_runner = StdProcessRunner::with_clock_and_control(
                        Arc::new(ManualClock::new()),
                        PropLifecycleControl { exited: false, live_members: 0, stdout: None },
                    );
                    if let Ok(mut h) = run_runner.spawn(&spec) {
                        prop_assert!(!h.is_awaiting_post_exit_confirmation());
                        prop_assert_eq!(h.try_wait(), Ok(None));
                        prop_assert!(!h.is_awaiting_post_exit_confirmation());
                    }

                    // Active exited + slow descendant -> true until Confirmed -> false.
                    let mut slow_runner = StdProcessRunner::with_clock_and_control(
                        Arc::new(ManualClock::new()),
                        PropLifecycleControl {
                            exited: true,
                            live_members: 50 + extra_looks,
                            stdout: Some(ChildOutputStream::ready(b"ok".to_vec())),
                        },
                    );
                    if let Ok(mut h) = slow_runner.spawn(&spec) {
                        prop_assert!(!h.is_awaiting_post_exit_confirmation());
                        prop_assert_eq!(h.try_wait(), Ok(None));
                        prop_assert!(h.is_awaiting_post_exit_confirmation());
                        prop_assert!(matches!(h.try_wait(), Ok(Some(_))));
                        prop_assert!(!h.is_awaiting_post_exit_confirmation());
                    }

                    // Draining -> true until drain completes -> false.
                    let (tx, stdout) = ChildOutputStream::paired();
                    let mut drain_runner = StdProcessRunner::with_clock_and_control(
                        Arc::new(ManualClock::new()),
                        PropLifecycleControl {
                            exited: true,
                            live_members: 0,
                            stdout: Some(stdout),
                        },
                    );
                    if let Ok(mut h) = drain_runner.spawn(&spec) {
                        prop_assert!(h.kill().is_err());
                        prop_assert!(h.is_awaiting_post_exit_confirmation());
                        tx.finish();
                        prop_assert_eq!(h.kill(), Ok(()));
                        prop_assert!(!h.is_awaiting_post_exit_confirmation());
                    }
                }
            }
        }
    }
}

mod threaded_process_handle {
    use proptest::prelude::*;

    use super::super::{
        CliTimeoutSecs, CommandArgs, CommandSpec, CommandStdin, FakeProcessRunner, ProcessError,
        ProcessFailure, ProcessOutput, ProcessRunner, ProcessSpawner as _, ProcessStopStatus,
        ProgramName, SpawnedProcess as _, ThreadedProcessHandle, ThreadedProcessSpawner,
    };

    fn prop_process_error(kind: u8) -> ProcessError {
        match kind % 5 {
            0 => ProcessError::TimedOut { timeout: CliTimeoutSecs::const_new::<2>() },
            1 => ProcessError::IoFailed("pipe broken".to_owned()),
            2 => {
                ProcessError::SpawnFailed { program: "cli".to_owned(), detail: "eagain".to_owned() }
            }
            3 => ProcessError::NoScriptedResponse,
            _ => ProcessError::UnconfirmedTermination("unconfirmed".to_owned()),
        }
    }

    #[derive(Clone)]
    struct PropGatedHandlelessUnconfirmedRunner {
        error: ProcessError,
        entered_tx: Option<std::sync::mpsc::SyncSender<()>>,
        release_rx: Option<std::sync::Arc<std::sync::Mutex<Option<std::sync::mpsc::Receiver<()>>>>>,
    }

    impl ProcessRunner for PropGatedHandlelessUnconfirmedRunner {
        fn run(&mut self, _spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
            Err(self.error.clone())
        }

        fn run_with_stop_handle(
            &mut self,
            _spec: &CommandSpec,
            _timeout: Option<CliTimeoutSecs>,
            _budget_ms: Option<u64>,
            _cancelled: Option<&std::sync::atomic::AtomicBool>,
        ) -> Result<Option<ProcessOutput>, ProcessFailure> {
            if let Some(tx) = self.entered_tx.take() {
                let _ = tx.send(());
            }
            if let Some(rx_holder) = self.release_rx.take()
                && let Ok(mut guard) = rx_holder.lock()
                && let Some(rx) = guard.take()
            {
                let _ = rx.recv_timeout(std::time::Duration::from_secs(5));
            }
            Err(ProcessFailure::Unconfirmed { error: self.error.clone(), stop_handle: None })
        }
    }

    fn spawn_handleless_unconfirmed(
        error: ProcessError,
    ) -> Option<(
        ThreadedProcessHandle,
        std::sync::mpsc::Receiver<()>,
        std::sync::mpsc::SyncSender<()>,
    )> {
        let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let (release_tx, release_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let runner = PropGatedHandlelessUnconfirmedRunner {
            error,
            entered_tx: Some(entered_tx),
            release_rx: Some(std::sync::Arc::new(std::sync::Mutex::new(Some(release_rx)))),
        };
        let mut spawner = ThreadedProcessSpawner::new(runner);
        let spec = CommandSpec {
            program: ProgramName::try_new("cli".to_owned()).ok()?,
            args: CommandArgs::empty(),
            stdin: CommandStdin::empty(),
            working_dir: None,
        };
        let handle = spawner.spawn(&spec).ok()?;
        Some((handle, entered_rx, release_tx))
    }

    fn spawn_handle(stdout: String) -> Option<ThreadedProcessHandle> {
        let mut fake = FakeProcessRunner::new();
        fake.push_stdout(stdout);
        let mut spawner = ThreadedProcessSpawner::new(fake);
        let spec = CommandSpec {
            program: ProgramName::try_new("cli".to_owned()).ok()?,
            args: CommandArgs::empty(),
            stdin: CommandStdin::empty(),
            working_dir: None,
        };
        spawner.spawn(&spec).ok()
    }

    mod is_cancelled {
        use super::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(8))]

            #[test]
            fn becomes_true_after_kill(stdout in "[a-z]{1,8}") {
                if let Some(mut handle) = spawn_handle(stdout) {
                    prop_assert!(!handle.is_cancelled());
                    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
                    while handle.kill().is_err() {
                        prop_assert!(std::time::Instant::now() < deadline);
                        std::thread::sleep(std::time::Duration::from_millis(1));
                    }
                    prop_assert!(handle.is_cancelled());
                }
            }
        }
    }

    mod spawned_process {
        use super::*;

        mod try_wait {
            use super::*;

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(8))]

                #[test]
                fn returns_scripted_stdout_once(stdout in "[a-z]{1,8}") {
                    if let Some(mut handle) = spawn_handle(stdout.clone()) {
                        let deadline =
                            std::time::Instant::now() + std::time::Duration::from_secs(5);
                        let mut result = None;
                        while std::time::Instant::now() < deadline {
                            match handle.try_wait() {
                                Ok(Some(out)) => {
                                    result = Some(out.stdout);
                                    break;
                                }
                                Ok(None) => std::thread::sleep(std::time::Duration::from_millis(1)),
                                Err(_) => break,
                            }
                        }
                        prop_assert_eq!(result, Some(stdout));
                        prop_assert!(handle.try_wait().is_err());
                    }
                }

                #[test]
                fn preserves_handleless_unconfirmed_across_error_variants(err_kind in 0u8..5) {
                    #[derive(Clone)]
                    struct PropSilentExitRunner;
                    impl ProcessRunner for PropSilentExitRunner {
                        fn run(&mut self, _spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
                            Err(ProcessError::NoScriptedResponse)
                        }
                        fn run_with_stop_handle(
                            &mut self,
                            _spec: &CommandSpec,
                            _timeout: Option<CliTimeoutSecs>,
                            _budget_ms: Option<u64>,
                            _cancelled: Option<&std::sync::atomic::AtomicBool>,
                        ) -> Result<Option<ProcessOutput>, ProcessFailure> {
                            Ok(None)
                        }
                    }

                    let expected = prop_process_error(err_kind);
                    if let Some((mut handle, entered_rx, release_tx)) =
                        spawn_handleless_unconfirmed(expected.clone())
                    {
                        prop_assert_eq!(
                            entered_rx.recv_timeout(std::time::Duration::from_secs(5)),
                            Ok(())
                        );
                        prop_assert_eq!(handle.try_wait(), Ok(None));
                        prop_assert_eq!(release_tx.send(()), Ok(()));
                        let deadline =
                            std::time::Instant::now() + std::time::Duration::from_secs(5);
                        let mut observed = None;
                        while std::time::Instant::now() < deadline {
                            match handle.try_wait() {
                                Ok(None) => std::thread::sleep(std::time::Duration::from_millis(1)),
                                Ok(Some(_)) => break,
                                Err(err) => {
                                    observed = Some(err);
                                    break;
                                }
                            }
                        }
                        prop_assert_eq!(observed, Some(expected));
                        let repoll_unconfirmed = matches!(
                            handle.try_wait(),
                            Err(ProcessError::UnconfirmedTermination(_))
                        );
                        prop_assert!(repoll_unconfirmed);
                        prop_assert_eq!(handle.poll_stop_status(), ProcessStopStatus::Inconclusive);
                    }

                    if let Ok(program) = ProgramName::try_new("cli".to_owned()) {
                        let spec = CommandSpec {
                            program,
                            args: CommandArgs::empty(),
                            stdin: CommandStdin::empty(),
                            working_dir: None,
                        };
                        let mut silent_spawner = ThreadedProcessSpawner::new(PropSilentExitRunner);
                        if let Ok(mut silent) = silent_spawner.spawn(&spec) {
                            let deadline =
                                std::time::Instant::now() + std::time::Duration::from_secs(5);
                            let mut observed = None;
                            while std::time::Instant::now() < deadline {
                                match silent.try_wait() {
                                    Ok(None) => {
                                        std::thread::sleep(std::time::Duration::from_millis(1));
                                    }
                                    Ok(Some(_)) => break,
                                    Err(err) => {
                                        observed = Some(err);
                                        break;
                                    }
                                }
                            }
                            prop_assert_eq!(
                                observed,
                                Some(ProcessError::IoFailed(
                                    "worker thread exited without output".to_owned()
                                ))
                            );
                        }
                    }
                }
            }
        }

        mod kill {
            use super::*;

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(8))]

                #[test]
                fn converges_to_ok(stdout in "[a-z]{1,8}") {
                    if let Some(mut handle) = spawn_handle(stdout) {
                        let deadline =
                            std::time::Instant::now() + std::time::Duration::from_secs(5);
                        while handle.kill().is_err() {
                            prop_assert!(std::time::Instant::now() < deadline);
                            std::thread::sleep(std::time::Duration::from_millis(1));
                        }
                        prop_assert!(crate::runner::proptests::is_killed_in_time(&mut handle));
                    }
                }

                #[test]
                fn cancelled_handleless_unconfirmed_never_confirms(err_kind in 0u8..5) {
                    if let Some((mut handle, entered_rx, release_tx)) =
                        spawn_handleless_unconfirmed(prop_process_error(err_kind))
                    {
                        prop_assert_eq!(
                            entered_rx.recv_timeout(std::time::Duration::from_secs(5)),
                            Ok(())
                        );
                        prop_assert!(handle.kill().is_err());
                        prop_assert_eq!(release_tx.send(()), Ok(()));
                        let deadline =
                            std::time::Instant::now() + std::time::Duration::from_secs(5);
                        while handle.poll_stop_status() == ProcessStopStatus::StillRunning {
                            prop_assert!(std::time::Instant::now() < deadline);
                            std::thread::sleep(std::time::Duration::from_millis(1));
                        }
                        prop_assert_eq!(handle.poll_stop_status(), ProcessStopStatus::Inconclusive);
                        let is_unconfirmed =
                            matches!(handle.kill(), Err(ProcessError::UnconfirmedTermination(_)));
                        prop_assert!(is_unconfirmed);
                    }
                }
            }
        }

        mod poll_stop_status {
            use super::*;

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(8))]

                #[test]
                fn reaches_confirmed_after_kill(stdout in "[a-z]{1,8}") {
                    if let Some(mut handle) = spawn_handle(stdout) {
                        let deadline =
                            std::time::Instant::now() + std::time::Duration::from_secs(5);
                        while handle.kill().is_err() {
                            prop_assert!(std::time::Instant::now() < deadline);
                            std::thread::sleep(std::time::Duration::from_millis(1));
                        }
                        prop_assert!(handle.poll_stop_status().is_confirmed());
                    }
                }

                #[test]
                fn stays_inconclusive_for_handleless_unconfirmed(
                    err_kind in 0u8..5,
                    cancel_first in any::<bool>(),
                ) {
                    if let Some((mut handle, entered_rx, release_tx)) =
                        spawn_handleless_unconfirmed(prop_process_error(err_kind))
                    {
                        prop_assert_eq!(
                            entered_rx.recv_timeout(std::time::Duration::from_secs(5)),
                            Ok(())
                        );
                        if cancel_first {
                            prop_assert!(handle.kill().is_err());
                        }
                        prop_assert_eq!(release_tx.send(()), Ok(()));
                        let deadline =
                            std::time::Instant::now() + std::time::Duration::from_secs(5);
                        while handle.poll_stop_status() == ProcessStopStatus::StillRunning {
                            prop_assert!(std::time::Instant::now() < deadline);
                            std::thread::sleep(std::time::Duration::from_millis(1));
                        }
                        prop_assert_eq!(handle.poll_stop_status(), ProcessStopStatus::Inconclusive);
                    }
                }
            }
        }

        mod poll_stop_status_after_kill_exhaustion {
            use crate::{
                BoxedSpawnedProcess, ContainmentTier, SessionEscapeStatus, SpawnedProcess,
            };

            use super::*;

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(8))]

                #[test]
                fn delegates_post_exhaustion_poll_for_retained_handle(confirm_after in any::<bool>()) {
                    struct PropExhaustionHandle(bool);
                    impl SpawnedProcess for PropExhaustionHandle {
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
                            if self.0 {
                                ProcessStopStatus::ConfirmedStopped(
                                    crate::runner::ConfirmedTermination::from_reaped_group(
                                        ContainmentTier::ProcessGroupOnly,
                                        SessionEscapeStatus::UnverifiedProcessGroupOnly,
                                    ),
                                )
                            } else {
                                ProcessStopStatus::StillRunning
                            }
                        }
                        fn adopt_orphan_on_drop(&self) -> bool {
                            false
                        }
                    }

                    #[derive(Clone)]
                    struct PropExhaustionRunner(bool);
                    impl ProcessRunner for PropExhaustionRunner {
                        fn run(&mut self, _spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
                            Err(ProcessError::UnconfirmedTermination("EPERM".to_owned()))
                        }
                        fn run_with_stop_handle(
                            &mut self,
                            _spec: &CommandSpec,
                            _timeout: Option<CliTimeoutSecs>,
                            _budget_ms: Option<u64>,
                            _cancelled: Option<&std::sync::atomic::AtomicBool>,
                        ) -> Result<Option<ProcessOutput>, ProcessFailure> {
                            Err(ProcessFailure::with_unconfirmed_stop(
                                ProcessError::UnconfirmedTermination("EPERM".to_owned()),
                                BoxedSpawnedProcess::new(Box::new(
                                    PropExhaustionHandle(self.0),
                                )),
                            ))
                        }
                    }

                    if let Ok(program) = ProgramName::try_new("cli".to_owned()) {
                        let spec = CommandSpec {
                            program,
                            args: CommandArgs::empty(),
                            stdin: CommandStdin::empty(),
                            working_dir: None,
                        };
                        let mut spawner = ThreadedProcessSpawner::new(PropExhaustionRunner(confirm_after));
                        if let Ok(mut handle) = spawner.spawn(&spec) {
                            let deadline =
                                std::time::Instant::now() + std::time::Duration::from_secs(5);
                            while handle.poll_stop_status() == ProcessStopStatus::StillRunning {
                                prop_assert!(std::time::Instant::now() < deadline);
                                std::thread::sleep(std::time::Duration::from_millis(1));
                            }
                            prop_assert_eq!(handle.poll_stop_status(), ProcessStopStatus::Inconclusive);
                            let post = handle.poll_stop_status_after_kill_exhaustion();
                            if confirm_after {
                                prop_assert!(post.is_confirmed());
                            } else {
                                prop_assert_eq!(post, ProcessStopStatus::StillRunning);
                            }
                        }
                    }
                }
            }
        }

        mod retain_resource {
            use super::*;

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(8))]

                #[test]
                fn returns_resource_after_worker_stops(val in any::<u8>()) {
                    if let Some(mut handle) = spawn_handle("ok".to_owned()) {
                        let deadline =
                            std::time::Instant::now() + std::time::Duration::from_secs(5);
                        while handle.kill().is_err() {
                            prop_assert!(std::time::Instant::now() < deadline);
                            std::thread::sleep(std::time::Duration::from_millis(1));
                        }
                        prop_assert!(handle.retain_resource(Box::new(val)).is_some());
                    }
                }
            }
        }

        mod adopt_orphan_on_drop {
            use super::*;

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(8))]

                #[test]
                fn returns_true_for_running_threaded_handle(_seed in any::<u8>()) {
                    if let Some(mut handle) = spawn_handle("ok".to_owned()) {
                        prop_assert!(handle.adopt_orphan_on_drop());
                        let deadline =
                            std::time::Instant::now() + std::time::Duration::from_secs(5);
                        while handle.kill().is_err() {
                            prop_assert!(std::time::Instant::now() < deadline);
                            std::thread::sleep(std::time::Duration::from_millis(1));
                        }
                    }
                }
            }
        }
    }
}

mod threaded_process_spawner {
    mod new {
        use proptest::prelude::*;

        use super::super::super::{FakeProcessRunner, ThreadedProcessSpawner};

        proptest! {
            #[test]
            fn wraps_runner_with_empty_recordings(_seed in any::<u8>()) {
                let spawner = ThreadedProcessSpawner::new(FakeProcessRunner::new());
                prop_assert!(spawner.runner().recorded().is_empty());
            }
        }
    }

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

    mod runner {
        use proptest::prelude::*;

        use super::super::super::{FakeProcessRunner, ThreadedProcessSpawner};

        proptest! {
            #[test]
            fn borrows_inner_runner(_seed in any::<u8>()) {
                let spawner = ThreadedProcessSpawner::new(FakeProcessRunner::new());
                prop_assert!(spawner.runner().recorded().is_empty());
            }
        }
    }

    mod runner_mut {
        use proptest::prelude::*;

        use super::super::super::{FakeProcessRunner, ThreadedProcessSpawner};

        proptest! {
            #[test]
            fn mutates_inner_runner_queue(stdout in "[a-z]{1,8}") {
                let mut spawner = ThreadedProcessSpawner::new(FakeProcessRunner::new());
                spawner.runner_mut().push_stdout(stdout);
                prop_assert!(spawner.runner().recorded().is_empty());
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

    mod process_spawner {
        use proptest::prelude::*;

        use crate::env_policy::ChildEnvPolicy;

        use super::super::super::{
            CliTimeoutSecs, CommandArgs, CommandSpec, CommandStdin, FakeProcessRunner,
            MAX_CLI_TIMEOUT_SECS, ProcessError, ProcessSpawner as _, ProgramName,
            SpawnedProcess as _, ThreadedProcessSpawner,
        };

        fn cli_spec() -> Option<CommandSpec> {
            Some(CommandSpec {
                program: ProgramName::try_new("cli".to_owned()).ok()?,
                args: CommandArgs::empty(),
                stdin: CommandStdin::empty(),
                working_dir: None,
            })
        }

        mod max_timeout {
            use super::*;

            proptest! {
                #[test]
                fn delegates_none_for_fake_runner(_seed in any::<u8>()) {
                    let spawner = ThreadedProcessSpawner::new(FakeProcessRunner::new());
                    prop_assert_eq!(spawner.max_timeout(), None);
                }
            }
        }

        mod spawn {
            use super::*;

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(8))]

                #[test]
                fn spawns_handle_that_stops_cleanly(stdout in "[a-z]{1,8}") {
                    let mut fake = FakeProcessRunner::new();
                    fake.push_stdout(stdout);
                    let mut spawner = ThreadedProcessSpawner::new(fake);
                    if let Some(spec) = cli_spec() {
                        let spawned = spawner.spawn(&spec);
                        prop_assert!(spawned.is_ok());
                        if let Ok(mut handle) = spawned {
                            let deadline =
                                std::time::Instant::now() + std::time::Duration::from_secs(5);
                            while handle.kill().is_err() {
                                prop_assert!(std::time::Instant::now() < deadline);
                                std::thread::sleep(std::time::Duration::from_millis(1));
                            }
                        }
                    }
                }
            }
        }

        mod spawn_with_timeout {
            use super::*;

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(8))]

                #[test]
                fn spawns_handle_with_timeout(secs in 1u16..=MAX_CLI_TIMEOUT_SECS) {
                    if let Some(nz) = core::num::NonZeroU16::new(secs)
                        && let Ok(timeout) = CliTimeoutSecs::try_new(nz)
                        && let Some(spec) = cli_spec()
                    {
                        let mut fake = FakeProcessRunner::new();
                        fake.push_stdout("ok");
                        let mut spawner = ThreadedProcessSpawner::new(fake);
                        let spawned = spawner.spawn_with_timeout(&spec, timeout);
                        prop_assert!(spawned.is_ok());
                        if let Ok(mut handle) = spawned {
                            let deadline =
                                std::time::Instant::now() + std::time::Duration::from_secs(5);
                            while handle.kill().is_err() {
                                prop_assert!(std::time::Instant::now() < deadline);
                                std::thread::sleep(std::time::Duration::from_millis(1));
                            }
                        }
                    }
                }
            }
        }

        fn poll_handle_done(
            handle: &mut super::super::super::ThreadedProcessHandle,
        ) -> Result<super::super::super::ProcessOutput, ProcessError> {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            loop {
                match handle.try_wait() {
                    Ok(Some(out)) => return Ok(out),
                    Ok(None) => {
                        if std::time::Instant::now() >= deadline {
                            return Err(ProcessError::IoFailed(
                                "poll deadline exceeded".to_owned(),
                            ));
                        }
                        std::thread::sleep(std::time::Duration::from_millis(1));
                    }
                    Err(err) => return Err(err),
                }
            }
        }

        mod spawn_with_budget {
            use super::*;

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(8))]

                #[test]
                fn times_out_zero_budget(secs in 1u16..=MAX_CLI_TIMEOUT_SECS) {
                    if let Some(nz) = core::num::NonZeroU16::new(secs)
                        && let Ok(timeout) = CliTimeoutSecs::try_new(nz)
                        && let Some(spec) = cli_spec()
                    {
                        let mut spawner = ThreadedProcessSpawner::new(FakeProcessRunner::new());
                        let launched = spawner.spawn_with_budget(&spec, timeout, 0);
                        prop_assert!(launched.is_ok());
                        if let Ok(mut handle) = launched {
                            let timed_out = matches!(
                                poll_handle_done(&mut handle),
                                Err(ProcessError::TimedOut { .. })
                            );
                            prop_assert!(timed_out);
                        }
                    }
                }
            }
        }

        mod spawn_with_stop_handle {
            use super::*;

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(8))]

                #[test]
                fn times_out_zero_budget(secs in 1u16..=MAX_CLI_TIMEOUT_SECS) {
                    if let Some(nz) = core::num::NonZeroU16::new(secs)
                        && let Ok(timeout) = CliTimeoutSecs::try_new(nz)
                        && let Some(spec) = cli_spec()
                    {
                        let mut spawner = ThreadedProcessSpawner::new(FakeProcessRunner::new());
                        let launched = spawner.spawn_with_stop_handle(&spec, Some(timeout), Some(0));
                        prop_assert!(launched.is_ok());
                        if let Ok(mut handle) = launched {
                            let timed_out = matches!(
                                poll_handle_done(&mut handle),
                                Err(ProcessError::TimedOut { .. })
                            );
                            prop_assert!(timed_out);
                        }
                    }
                }
            }
        }

        mod spawn_with_env_policy {
            use super::*;

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(8))]

                #[test]
                fn times_out_zero_budget_with_env_policy(use_proxy in any::<bool>()) {
                    if let Some(spec) = cli_spec() {
                        let policy = if use_proxy {
                            ChildEnvPolicy::network_proxy_and_ca()
                        } else {
                            ChildEnvPolicy::minimal()
                        };
                        let mut spawner = ThreadedProcessSpawner::new(FakeProcessRunner::new());
                        let launched = spawner.spawn_with_env_policy(
                            &spec,
                            &policy,
                            Some(CliTimeoutSecs::const_new::<5>()),
                            Some(0),
                        );
                        prop_assert!(launched.is_ok());
                        if let Ok(mut handle) = launched {
                            let timed_out = matches!(
                                poll_handle_done(&mut handle),
                                Err(ProcessError::TimedOut { .. })
                            );
                            prop_assert!(timed_out);
                        }
                    }
                }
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

        mod poll_stop_status_after_kill_exhaustion {
            use super::*;

            proptest! {
                #[test]
                fn forwards_post_exhaustion_stop_status(running in any::<bool>()) {
                    struct PropDistinctExhaustion(bool);
                    impl super::super::super::super::SpawnedProcess for PropDistinctExhaustion {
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
                            if self.0 {
                                ProcessStopStatus::StillRunning
                            } else {
                                ProcessStopStatus::ConfirmedStopped(
                                    super::super::super::super::ConfirmedTermination::from_reaped_group(
                                        super::super::super::super::ContainmentTier::ProcessGroupOnly,
                                        super::super::super::super::SessionEscapeStatus::UnverifiedProcessGroupOnly,
                                    ),
                                )
                            }
                        }
                    }

                    let mut boxed = BoxedSpawnedProcess::new(Box::new(PropDistinctExhaustion(running)));
                    prop_assert_eq!(boxed.poll_stop_status(), ProcessStopStatus::Inconclusive);
                    let post = boxed.poll_stop_status_after_kill_exhaustion();
                    if running {
                        prop_assert_eq!(post, ProcessStopStatus::StillRunning);
                    } else {
                        prop_assert!(post.is_confirmed());
                    }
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

    struct PropRecordingBudgetRunner {
        ceiling: Option<CliTimeoutSecs>,
        payload: String,
        recorded_timeout: Option<CliTimeoutSecs>,
        recorded_budget_ms: Option<u64>,
        calls: usize,
    }

    impl ProcessRunner for PropRecordingBudgetRunner {
        fn max_timeout(&self) -> Option<CliTimeoutSecs> {
            self.ceiling
        }

        fn run(&mut self, _spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
            self.calls += 1;
            Ok(ProcessOutput::new(ProcessExit::SUCCESS, self.payload.clone(), String::new()))
        }

        fn run_with_budget(
            &mut self,
            _spec: &CommandSpec,
            timeout: CliTimeoutSecs,
            budget_ms: u64,
        ) -> Result<ProcessOutput, ProcessError> {
            self.calls += 1;
            self.recorded_timeout = Some(timeout);
            self.recorded_budget_ms = Some(budget_ms);
            Ok(ProcessOutput::new(ProcessExit::SUCCESS, self.payload.clone(), String::new()))
        }

        fn run_with_stop_handle(
            &mut self,
            _spec: &CommandSpec,
            timeout: Option<CliTimeoutSecs>,
            budget_ms: Option<u64>,
            _cancelled: Option<&AtomicBool>,
        ) -> Result<Option<ProcessOutput>, crate::runner::ProcessFailure> {
            self.calls += 1;
            self.recorded_timeout = timeout;
            self.recorded_budget_ms = budget_ms;
            Ok(Some(ProcessOutput::new(ProcessExit::SUCCESS, self.payload.clone(), String::new())))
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
            use std::sync::Arc;

            use symbiote_runtime::ManualClock;

            use super::*;

            proptest! {
                #[test]
                fn rejects_zero_budget_and_forwards_clamped_budget_with_injected_clock(
                    payload in "[a-z0-9]{0,16}",
                    ceiling_secs in prop::option::of(1u16..=6),
                    limit_secs in 1u16..=6,
                    budget_ms in 0u64..=7_000,
                ) {
                    if let (Some(spec), Some(limit)) = (
                        prop_spec("budget"),
                        NonZeroU16::new(limit_secs).and_then(|nz| CliTimeoutSecs::try_new(nz).ok()),
                    ) {
                        let ceiling = ceiling_secs
                            .and_then(NonZeroU16::new)
                            .and_then(|nz| CliTimeoutSecs::try_new(nz).ok());
                        let clock = Arc::new(ManualClock::new());
                        let mut shared = SharedProcessRunner::with_clock(
                            PropRecordingBudgetRunner {
                                ceiling,
                                payload: payload.clone(),
                                recorded_timeout: None,
                                recorded_budget_ms: None,
                                calls: 0,
                            },
                            clock,
                        );
                        let expected_limit = ceiling.map_or(limit, |cap| limit.min(cap));
                        let expected_budget = expected_limit.as_millis().min(budget_ms);
                        let out = shared.run_with_budget(&spec, limit, budget_ms);
                        if budget_ms == 0 {
                            prop_assert_eq!(out, Err(ProcessError::TimedOut { timeout: expected_limit }));
                            prop_assert_eq!(shared.inspect(|r| r.calls), Ok(0));
                        } else {
                            prop_assert_eq!(out.as_ref().map(|o| o.stdout.as_str()), Ok(payload.as_str()));
                            prop_assert_eq!(
                                shared.inspect(|r| (r.calls, r.recorded_timeout, r.recorded_budget_ms)),
                                Ok((1, Some(expected_limit), Some(expected_budget)))
                            );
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
            use std::sync::Arc;

            use symbiote_runtime::ManualClock;

            use super::*;

            proptest! {
                #[test]
                fn enforces_zero_budget_and_cancellation_with_injected_clock(
                    payload in "[a-z0-9]{0,16}",
                    ceiling_secs in prop::option::of(1u16..=6),
                    limit_secs in 1u16..=6,
                    budget_ms in 0u64..=7_000,
                    is_cancelled in any::<bool>(),
                ) {
                    if let (Some(spec), Some(limit)) = (
                        prop_spec("cancel-budget"),
                        NonZeroU16::new(limit_secs).and_then(|nz| CliTimeoutSecs::try_new(nz).ok()),
                    ) {
                        let ceiling = ceiling_secs
                            .and_then(NonZeroU16::new)
                            .and_then(|nz| CliTimeoutSecs::try_new(nz).ok());
                        let clock = Arc::new(ManualClock::new());
                        let mut shared = SharedProcessRunner::with_clock(
                            PropRecordingBudgetRunner {
                                ceiling,
                                payload: payload.clone(),
                                recorded_timeout: None,
                                recorded_budget_ms: None,
                                calls: 0,
                            },
                            clock,
                        );
                        let expected_limit = ceiling.map_or(limit, |cap| limit.min(cap));
                        let expected_budget = expected_limit.as_millis().min(budget_ms);
                        let out = shared.run_cancellable_with_budget(
                            &spec,
                            limit,
                            budget_ms,
                            &AtomicBool::new(is_cancelled),
                        );
                        if is_cancelled {
                            prop_assert_eq!(out, Ok(None));
                            prop_assert_eq!(shared.inspect(|r| r.calls), Ok(0));
                        } else if budget_ms == 0 {
                            prop_assert_eq!(out, Err(ProcessError::TimedOut { timeout: expected_limit }));
                            prop_assert_eq!(shared.inspect(|r| r.calls), Ok(0));
                        } else {
                            prop_assert_eq!(
                                out.as_ref().map(|o| o.as_ref().map(|p| p.stdout.as_str())),
                                Ok(Some(payload.as_str()))
                            );
                            prop_assert_eq!(
                                shared.inspect(|r| (r.calls, r.recorded_timeout, r.recorded_budget_ms)),
                                Ok((1, Some(expected_limit), Some(expected_budget)))
                            );
                        }
                    }
                }
            }
        }

        mod run_with_stop_handle {
            use std::sync::Arc;

            use symbiote_runtime::ManualClock;

            use super::*;

            proptest! {
                #[test]
                fn enforces_zero_budget_and_cancellation_with_injected_clock(
                    payload in "[a-z0-9]{0,16}",
                    ceiling_secs in prop::option::of(1u16..=6),
                    limit_secs in 1u16..=6,
                    budget_ms in prop::option::of(0u64..=7_000),
                    is_cancelled in any::<bool>(),
                ) {
                    if let (Some(spec), Some(limit)) = (
                        prop_spec("stop-handle"),
                        NonZeroU16::new(limit_secs).and_then(|nz| CliTimeoutSecs::try_new(nz).ok()),
                    ) {
                        let ceiling = ceiling_secs
                            .and_then(NonZeroU16::new)
                            .and_then(|nz| CliTimeoutSecs::try_new(nz).ok());
                        let clock = Arc::new(ManualClock::new());
                        let mut shared = SharedProcessRunner::with_clock(
                            PropRecordingBudgetRunner {
                                ceiling,
                                payload: payload.clone(),
                                recorded_timeout: None,
                                recorded_budget_ms: None,
                                calls: 0,
                            },
                            clock,
                        );
                        let expected_limit = ceiling.map_or(limit, |cap| limit.min(cap));
                        let expected_budget = budget_ms
                            .map_or_else(|| expected_limit.as_millis(), |ms| expected_limit.as_millis().min(ms));
                        let flag = AtomicBool::new(is_cancelled);
                        let out = shared.run_with_stop_handle(
                            &spec,
                            Some(limit),
                            budget_ms,
                            Some(&flag),
                        );
                        if is_cancelled {
                            prop_assert!(matches!(out, Ok(None)));
                            prop_assert_eq!(shared.inspect(|r| r.calls), Ok(0));
                        } else if budget_ms == Some(0) {
                            let timed_out = matches!(
                                out,
                                Err(crate::runner::ProcessFailure::Terminal(
                                    ProcessError::TimedOut { timeout }
                                )) if timeout == expected_limit
                            );
                            prop_assert!(timed_out);
                            prop_assert_eq!(shared.inspect(|r| r.calls), Ok(0));
                        } else {
                            prop_assert_eq!(
                                out.as_ref().ok().and_then(|o| o.as_ref()).map(|p| p.stdout.as_str()),
                                Some(payload.as_str())
                            );
                            prop_assert_eq!(
                                shared.inspect(|r| (r.calls, r.recorded_timeout, r.recorded_budget_ms)),
                                Ok((1, Some(expected_limit), Some(expected_budget)))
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
                prop_assert!(args.is_ok());
                if let Ok(args) = args {
                    prop_assert_eq!(args.as_slice(), &[a, b][..]);
                }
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

    mod poll_stop_status_after_kill_exhaustion {
        use super::*;

        proptest! {
            #[test]
            fn default_delegates_to_poll_stop_status(code in any::<u8>(), running in any::<bool>()) {
                struct PropCustomPollHandle(bool);
                impl SpawnedProcess for PropCustomPollHandle {
                    fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
                        Ok(None)
                    }
                    fn kill(&mut self) -> Result<(), ProcessError> {
                        Ok(())
                    }
                    fn poll_stop_status(&mut self) -> ProcessStopStatus {
                        if self.0 {
                            ProcessStopStatus::StillRunning
                        } else {
                            ProcessStopStatus::Inconclusive
                        }
                    }
                }

                let mut default_handle = PropDefaultStopHandle { code, try_wait_calls: 0 };
                prop_assert_eq!(
                    default_handle.poll_stop_status_after_kill_exhaustion(),
                    ProcessStopStatus::Inconclusive
                );
                prop_assert_eq!(default_handle.try_wait_calls, 0);

                let mut custom = PropCustomPollHandle(running);
                let expected = if running {
                    ProcessStopStatus::StillRunning
                } else {
                    ProcessStopStatus::Inconclusive
                };
                prop_assert_eq!(custom.poll_stop_status_after_kill_exhaustion(), expected);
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

mod liveness_policy {
    use super::super::{CliTimeoutSecs, LivenessPolicy, LivenessState, LivenessTimeoutSecs};
    use super::*;

    proptest! {
        #[test]
        fn hard_timeout_always_dominates_and_disabled_never_stalls(
            hard_raw in 1u16..=3_600u16,
            live_raw in prop::option::of(1u16..=3_600u16),
            total_ms in 0u64..=4_000_000u64,
            idle_ms in 0u64..=4_000_000u64,
        ) {
            let Ok(hard) = core::num::NonZeroU16::new(hard_raw).ok_or(()).and_then(|nz| CliTimeoutSecs::try_new(nz).map_err(|_| ())) else {
                return Err(TestCaseError::fail("valid hard timeout rejected"));
            };
            let live = live_raw.and_then(|raw| core::num::NonZeroU16::new(raw).and_then(|nz| LivenessTimeoutSecs::try_new(nz).ok()));
            let policy = LivenessPolicy::new(hard, live);
            let state = policy.evaluate_elapsed_ms(total_ms, idle_ms);
            if total_ms >= hard.as_millis() {
                prop_assert_eq!(state, LivenessState::HardTimedOut);
            } else if let Some(l) = live {
                if idle_ms >= l.as_millis() {
                    prop_assert_eq!(state, LivenessState::Stalled);
                } else {
                    prop_assert_eq!(state, LivenessState::Active);
                }
            } else {
                prop_assert_eq!(state, LivenessState::Active);
            }
            if let Some(eff_ms) = policy.effective_liveness_ms() {
                prop_assert!(eff_ms <= hard.as_millis());
            }
        }
    }
}

/// Kill as the worker does: the end of the output can take as long as the product waits for it. But
/// a child that ends at this very moment is no reason to report that the kill is not permitted.
#[cfg(unix)]
fn is_killed_in_time(handle: &mut impl crate::SpawnedProcess) -> bool {
    let started = std::time::Instant::now();
    while let Err(error) = handle.kill() {
        let refused = error.to_string().contains("not permitted");
        if refused || started.elapsed() >= std::time::Duration::from_secs(10) {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    true
}

mod batch_c2_runner_leaf_contracts {
    use core::hash::{Hash as _, Hasher as _};
    use core::num::{NonZeroU8, NonZeroU16};
    use core::str::FromStr as _;
    use core::sync::atomic::AtomicBool;
    use core::time::Duration;
    use std::collections::VecDeque;
    use std::collections::hash_map::DefaultHasher;
    use std::ffi::OsString;
    use std::io::{self, Read as _, Write as _};
    use std::sync::{Arc, Mutex, mpsc};

    use schemars::JsonSchema as _;
    use symbiote_provider_contract::PromptText;
    use symbiote_runtime::ManualClock;

    use super::*;
    use crate::cgroup::{
        CgroupControlFile, CgroupLeafName, CgroupV2Fs, CgroupV2Leaf, CgroupV2Root,
    };
    use crate::env_policy::{ChildEnvPolicy, OperationalEnvVarName, SharedBuildCacheMode};
    use crate::runner::containment::{
        ContainmentTier, ProcessError, ProcessFailure, ProcessOutput, SessionEscapeStatus,
        StdinDeliveryState,
    };
    use crate::runner::input_writer::{RoomyPipe, Wanted, write_while_wanted};
    use crate::runner::output_reader::{
        LeaderExit, LeaderOutputRead, ReadyPipe, never_wait, read_bounded_stream_chunks,
        read_watched_stream_chunks,
    };
    use crate::runner::ports::{
        BoxedSpawnedProcess, ManagedChildPort, ProcessControlPort, ProcessRunner, ProcessSpawner,
        SpawnedProcess, build_std_command, build_std_command_with_env, is_allowed_child_env_key,
        refuse_launcher_injection, spawn_in_cgroup_leaf, spawn_in_cgroup_leaf_with_env,
    };
    use crate::runner::process_group::{GroupKillOutcome, LeaderPollStatus};
    use crate::runner::run_end::RunEnd;
    use crate::runner::streams::{
        ChildOutputStream, ChildStdinStream, OutputStreamSlot, PIPE_HOLDS_AT_MOST, StreamChunk,
        StreamSlots, output_limit_exceeded_detail,
    };
    use crate::runner::types::{
        CliTimeoutSecs, CommandArgs, CommandSpec, CommandStdin, ExitCode, FailedProcessExit,
        LivenessPolicy, LivenessTimeoutSecs, MAX_PROCESS_OUTPUT_BYTES, NonZeroExitCode,
        ProcessExit, ProgramName, ValidCommandStdin, WorkingDir,
    };
    use crate::runner::wrappers::{FakeProcessRunner, SharedProcessRunner};

    struct ScriptedRoomyPipe {
        room: VecDeque<io::Result<bool>>,
        writes: VecDeque<io::Result<usize>>,
        written: Vec<u8>,
    }

    impl io::Write for ScriptedRoomyPipe {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            match self.writes.pop_front() {
                Some(Ok(n)) => {
                    let take = n.min(buf.len());
                    self.written.extend_from_slice(&buf[..take]);
                    Ok(take)
                }
                Some(Err(err)) => Err(err),
                None => {
                    self.written.extend_from_slice(buf);
                    Ok(buf.len())
                }
            }
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl RoomyPipe for ScriptedRoomyPipe {
        fn has_room(&self, _wait_ms: u8) -> io::Result<bool> {
            Ok(true)
        }
    }

    struct MutexRoomyPipe(Arc<Mutex<ScriptedRoomyPipe>>);

    impl io::Write for MutexRoomyPipe {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner).write(buf)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl RoomyPipe for MutexRoomyPipe {
        fn has_room(&self, _wait_ms: u8) -> io::Result<bool> {
            self.0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .room
                .pop_front()
                .unwrap_or(Ok(true))
        }
    }

    struct ScriptedReadyPipeState {
        ready: VecDeque<io::Result<bool>>,
        reads: VecDeque<io::Result<Vec<u8>>>,
        on_step: VecDeque<Box<dyn FnOnce() + Send>>,
    }

    struct ScriptedReadyPipe(Arc<Mutex<ScriptedReadyPipeState>>);

    impl io::Read for ScriptedReadyPipe {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let next = self
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .reads
                .pop_front()
                .unwrap_or_else(|| Ok(Vec::new()));
            match next {
                Ok(bytes) => {
                    let n = bytes.len().min(buf.len());
                    buf[..n].copy_from_slice(&bytes[..n]);
                    Ok(n)
                }
                Err(err) => Err(err),
            }
        }
    }

    impl ReadyPipe for ScriptedReadyPipe {
        fn is_ready(&self, _wait_ms: u8) -> io::Result<bool> {
            let (res, hook) = {
                let mut g = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                (g.ready.pop_front().unwrap_or(Ok(true)), g.on_step.pop_front())
            };
            if let Some(f) = hook {
                f();
            }
            res
        }
    }

    struct MinimalRunner {
        calls: usize,
    }

    impl ProcessRunner for MinimalRunner {
        fn run(&mut self, _spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
            self.calls += 1;
            Ok(ProcessOutput::new(ProcessExit::SUCCESS, "ok", ""))
        }
    }

    struct MinimalSpawnHandle;

    impl SpawnedProcess for MinimalSpawnHandle {
        fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
            Ok(Some(ProcessOutput::new(ProcessExit::SUCCESS, "ok", "")))
        }

        fn kill(&mut self) -> Result<(), ProcessError> {
            Ok(())
        }
    }

    struct MinimalSpawner;

    impl ProcessSpawner for MinimalSpawner {
        type Handle = MinimalSpawnHandle;

        fn spawn(&mut self, _spec: &CommandSpec) -> Result<Self::Handle, ProcessError> {
            Ok(MinimalSpawnHandle)
        }
    }

    struct MinimalManagedChild(ContainmentTier);

    impl ManagedChildPort for MinimalManagedChild {
        fn poll_leader_state(&mut self) -> io::Result<LeaderPollStatus> {
            Ok(LeaderPollStatus::Reaped(ProcessExit::SUCCESS))
        }

        fn try_wait_exit(&mut self) -> io::Result<Option<ProcessExit>> {
            Ok(Some(ProcessExit::SUCCESS))
        }

        fn kill_process_group(&mut self) -> io::Result<GroupKillOutcome> {
            Ok(GroupKillOutcome::Signaled)
        }

        fn kill_direct_child(&mut self) -> io::Result<()> {
            Ok(())
        }

        fn containment_tier(&self) -> ContainmentTier {
            self.0
        }
    }

    struct DefaultTierManagedChild;

    impl ManagedChildPort for DefaultTierManagedChild {
        fn poll_leader_state(&mut self) -> io::Result<LeaderPollStatus> {
            Ok(LeaderPollStatus::Reaped(ProcessExit::SUCCESS))
        }

        fn try_wait_exit(&mut self) -> io::Result<Option<ProcessExit>> {
            Ok(Some(ProcessExit::SUCCESS))
        }

        fn kill_process_group(&mut self) -> io::Result<GroupKillOutcome> {
            Ok(GroupKillOutcome::Signaled)
        }

        fn kill_direct_child(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    struct DefaultControlPort;

    impl ProcessControlPort for DefaultControlPort {
        type Child = DefaultTierManagedChild;

        fn spawn_child(
            &mut self,
            _spec: &CommandSpec,
            _env_policy: &ChildEnvPolicy,
        ) -> io::Result<Self::Child> {
            Err(io::Error::other("unused"))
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

    struct OkCgroupFs;

    impl CgroupV2Fs for OkCgroupFs {
        fn create_leaf_dir(&self, _leaf_dir: &std::path::Path) -> io::Result<()> {
            Ok(())
        }

        fn remove_leaf_dir(&self, _leaf_dir: &std::path::Path) -> io::Result<()> {
            Ok(())
        }

        fn control_file_exists(
            &self,
            _leaf_dir: &std::path::Path,
            _file: CgroupControlFile,
        ) -> bool {
            true
        }

        fn write_control_file(
            &self,
            _leaf_dir: &std::path::Path,
            _file: CgroupControlFile,
            _bytes: &[u8],
        ) -> io::Result<()> {
            Ok(())
        }

        fn read_control_file(
            &self,
            _leaf_dir: &std::path::Path,
            _file: CgroupControlFile,
        ) -> io::Result<String> {
            Ok(String::new())
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(16))]

        #[test]
        fn runner_types_containment_run_end_and_wrappers_enforce_all_contracts(
            code_raw in 1u8..=255,
            timeout_raw in 1u16..=600,
            prog_seg in "[a-z0-9]{1,8}",
        ) {
            // 1. containment.rs defaults & run_end.rs unconfirmed paths!
            prop_assert_eq!(StdinDeliveryState::default(), StdinDeliveryState::NotProvided);
            prop_assert_eq!(ContainmentTier::default(), ContainmentTier::ProcessGroupOnly);
            prop_assert_eq!(SessionEscapeStatus::default(), SessionEscapeStatus::UnverifiedProcessGroupOnly);
            let unconf = ProcessFailure::Terminal(ProcessError::RunnerPanicked).confirm_stop();
            prop_assert!(unconf.is_err());
            let end_panicked = RunEnd::panicked().without_result();
            prop_assert!(matches!(end_panicked, RunEnd::Unconfirmed(_)), "unconfirmed stays unconfirmed");

            // 2. types.rs full trait/constructor/serde/schema surface!
            prop_assert_eq!(CliTimeoutSecs::from_str(&timeout_raw.to_string()).ok().map(CliTimeoutSecs::as_u16), Some(timeout_raw));
            prop_assert!(CliTimeoutSecs::from_str("0").is_err());
            if let Some(ct) = NonZeroU16::new(timeout_raw).and_then(|nz| CliTimeoutSecs::try_new(nz).ok()) {
                prop_assert_eq!(ct.as_duration(), Duration::from_secs(u64::from(timeout_raw)));
                let lp = LivenessPolicy::new(ct, Some(LivenessTimeoutSecs::default()));
                prop_assert_eq!(lp.hard_timeout(), ct);
            }
            prop_assert_eq!(LivenessTimeoutSecs::from_str(&timeout_raw.to_string()).ok().map(LivenessTimeoutSecs::as_u16), Some(timeout_raw));
            prop_assert!(LivenessTimeoutSecs::from_str("0").is_err());
            prop_assert_eq!(LivenessTimeoutSecs::default().as_duration(), Duration::from_secs(u64::from(LivenessTimeoutSecs::default().as_u16())));

            if let (Ok(pn), Ok(prompt)) = (
                ProgramName::try_from(format!("tool-{prog_seg}").as_str()),
                PromptText::try_new(format!("hello-{prog_seg}")),
            ) {
                prop_assert_eq!(ProgramName::from_str(pn.as_str()), Ok(pn.clone()));
                prop_assert_eq!(pn.to_string(), pn.as_str());
                let pdbg = format!("{pn:?}");
                prop_assert!(pdbg.contains("ProgramName"));
                prop_assert_eq!(pn.partial_cmp(&pn), Some(core::cmp::Ordering::Equal));
                let mut h = DefaultHasher::new();
                pn.hash(&mut h);
                let _ = h.finish();
                let pj = serde_json::to_string(&pn).ok();
                prop_assert_eq!(pj.as_deref().and_then(|s| serde_json::from_str::<ProgramName>(s).ok()), Some(pn));
                prop_assert!(schemars::schema_for!(ProgramName).as_object().is_some());

                let args_res = CommandArgs::from_array(["--flag".to_owned()]);
                prop_assert!(args_res.is_ok(), "{args_res:?}");
                if let Ok(args) = args_res {
                    let aslice: &[crate::runner::CommandArg] = &args;
                    prop_assert_eq!(aslice.len(), 1);
                    prop_assert!(CommandArgs::empty().is_empty());
                    let aj = serde_json::to_string(&args).ok();
                    prop_assert_eq!(aj.as_deref().and_then(|s| serde_json::from_str::<CommandArgs>(s).ok()), Some(args));
                    prop_assert!(schemars::schema_for!(CommandArgs).as_object().is_some());
                }

                if let Ok(vcs) = ValidCommandStdin::try_new("secret".to_owned()) {
                    let vdbg = format!("{vcs:?}");
                    prop_assert!(vdbg.contains("redacted"));
                }
                let cs_def = CommandStdin::default();
                prop_assert_eq!(cs_def, CommandStdin::empty());
                let cs_owned = CommandStdin::from(prompt.clone());
                let cs_ref = CommandStdin::from(&prompt);
                let cs_borrow = CommandStdin::from_prompt(&prompt);
                prop_assert_eq!(cs_owned.clone(), cs_ref);
                prop_assert_eq!(cs_borrow.as_str(), prompt.as_str());
                let arr_args_res = CommandArgs::from_array([prompt.as_str().to_owned()]);
                prop_assert!(arr_args_res.is_ok(), "{arr_args_res:?}");
                if let Ok(arr_args) = arr_args_res {
                    prop_assert_eq!(arr_args.len(), 1);
                }
                prop_assert!(CommandArgs::try_new(vec![String::new(); crate::runner::MAX_COMMAND_ARGS + 1]).is_err());
                prop_assert!(CommandStdin::try_new("x".repeat(crate::runner::MAX_COMMAND_STDIN_BYTES + 1)).is_err());
                let model = symbiote_provider_contract::ModelName::try_new("test-model".to_owned()).ok();
                let extra_non_empty = crate::provider::CliArg::try_new("--extra".to_owned())
                    .ok()
                    .and_then(|a| crate::provider::ExtraCliArgs::try_new(vec![a]).ok())
                    .unwrap_or_else(crate::provider::ExtraCliArgs::empty);
                let prompt_arg = crate::runner::CommandArg::try_from(&prompt)
                    .map_err(|err| TestCaseError::fail(err.to_string()))?;
                let prov_full = CommandArgs::from_provider_parts(
                    &[crate::static_command_arg!("--flag")],
                    Some((
                        crate::provider::BuiltInOption::OutputSchema,
                        crate::static_command_arg!("s.json"),
                    )),
                    model.as_ref(),
                    prompt_arg.clone(),
                    &extra_non_empty,
                );
                let prov_min = CommandArgs::from_provider_parts(
                    &[crate::static_command_arg!("--flag")],
                    None,
                    None,
                    prompt_arg,
                    &crate::provider::ExtraCliArgs::empty(),
                );
                prop_assert!(prov_full.len() > prov_min.len());
                let sref: &str = &cs_owned;
                prop_assert_eq!(sref, prompt.as_str());
                let cdbg = format!("{cs_owned:?}");
                let cdis = format!("{cs_owned}");
                prop_assert!(cdbg.contains("redacted") && cdis.contains("redacted"));
                prop_assert_eq!(CommandStdin::from_str(prompt.as_str()), Ok(cs_owned));
            }

            let ec = ExitCode::new(code_raw);
            prop_assert_eq!(ExitCode::const_new::<1>().as_u8(), 1);
            prop_assert_eq!(ExitCode::from(code_raw), ec);
            prop_assert_eq!(ec.to_string(), code_raw.to_string());
            let ecj = serde_json::to_string(&ec).ok();
            prop_assert_eq!(ecj.as_deref().and_then(|s| serde_json::from_str::<ExitCode>(s).ok()), Some(ec));
            let _ = ExitCode::inline_schema();
            drop(ExitCode::schema_name());
            drop(ExitCode::schema_id());
            prop_assert!(schemars::schema_for!(ExitCode).as_object().is_some());

            prop_assert!(NonZeroExitCode::try_new(0).is_err());
            prop_assert_eq!(NonZeroExitCode::const_new::<1>().as_u8(), 1);
            if let Some(nz) = NonZeroU8::new(code_raw) {
                let nzec = NonZeroExitCode::new(nz);
                prop_assert_eq!(NonZeroExitCode::from(nz), nzec);
                prop_assert_eq!(NonZeroExitCode::try_new(code_raw), Ok(nzec));
                prop_assert_eq!(nzec.as_non_zero(), nz);
                prop_assert_eq!(nzec.as_u8(), code_raw);
                prop_assert_eq!(ExitCode::from(nzec), ec);
                prop_assert_eq!(nzec.to_string(), code_raw.to_string());
                let nzj = serde_json::to_string(&nzec).ok();
                prop_assert_eq!(nzj.as_deref().and_then(|s| serde_json::from_str::<NonZeroExitCode>(s).ok()), Some(nzec));
                let _ = NonZeroExitCode::inline_schema();
                drop(NonZeroExitCode::schema_name());
                drop(NonZeroExitCode::schema_id());
                prop_assert!(schemars::schema_for!(NonZeroExitCode).as_object().is_some());

                let f_ex = FailedProcessExit::Exited(nzec);
                let f_sig = FailedProcessExit::Signaled;
                prop_assert_eq!(f_ex.exit_code(), Some(nzec));
                prop_assert_eq!(f_sig.exit_code(), None);
                prop_assert_eq!(f_ex.into_process_exit(), ProcessExit::Exited(ec));
                prop_assert_eq!(f_sig.into_process_exit(), ProcessExit::Signaled);
                prop_assert!(!f_ex.to_string().is_empty() && !f_sig.to_string().is_empty());

                prop_assert_eq!(ProcessExit::SUCCESS.exit_code(), Some(ExitCode::SUCCESS));
                prop_assert_eq!(ProcessExit::Signaled.exit_code(), None);
                prop_assert_eq!(ProcessExit::SUCCESS.into_failed(), None);
                prop_assert_eq!(ProcessExit::Exited(ec).into_failed(), Some(f_ex));
                prop_assert_eq!(ProcessExit::Signaled.into_failed(), Some(f_sig));
                prop_assert!(ProcessExit::Exited(ec).to_string().contains("exit code"));
                prop_assert!(ProcessExit::Signaled.to_string().contains("signal"));
            }

            // 3. wrappers.rs: FakeProcessRunner + SharedProcessRunner!
            let Ok(echo_prog) = ProgramName::try_new("echo".to_owned()) else {
                return Err(TestCaseError::fail("echo program name must validate"));
            };
            let spec = CommandSpec {
                program: echo_prog,
                args: CommandArgs::empty(),
                stdin: CommandStdin::empty(),
                working_dir: None,
            };
            let mut fake = FakeProcessRunner::new();
            fake.push_stdout("one");
            fake.push_stdout("two");
            fake.push_error(ProcessError::IoFailed("scripted-err".to_owned()));
            prop_assert_eq!(fake.remaining(), 3);
            drop(fake.prepare_threaded_with(&spec, FakeProcessRunner::new()));
            prop_assert_eq!(fake.remaining(), 2);
            drop(fake.run_with_env_policy(&spec, &ChildEnvPolicy::minimal(), None, None, None));
            prop_assert_eq!(fake.recorded_env_policies().len(), 1);
            prop_assert!(matches!(fake.run(&spec), Err(ProcessError::IoFailed(_))), "push_error yields scripted error");

            let clock = Arc::new(ManualClock::new());
            let mut shared_sys = SharedProcessRunner::new(FakeProcessRunner::with_responses([
                Ok(ProcessOutput::new(ProcessExit::SUCCESS, "sys", "")),
            ]));
            prop_assert_eq!(shared_sys.max_timeout(), None);
            prop_assert!(shared_sys.run(&spec).is_ok());

            let mut shared_base = FakeProcessRunner::new();
            for _ in 0..8 {
                shared_base.push_stdout("ok");
            }
            let mut shared = SharedProcessRunner::with_clock(shared_base, Arc::clone(&clock));
            let _ = shared.clock();
            let shared_clone = shared.clone();
            prop_assert_eq!(shared_clone.inspect(FakeProcessRunner::remaining), Ok(8));

            let c_false = AtomicBool::new(false);
            let c_true = AtomicBool::new(true);
            let t5 = CliTimeoutSecs::const_new::<5>();
            prop_assert!(shared.run(&spec).is_ok());
            prop_assert!(shared.run_with_timeout(&spec, t5).is_ok());
            prop_assert!(shared.run_with_budget(&spec, t5, 1_000).is_ok());
            prop_assert!(matches!(shared.run_with_budget(&spec, t5, 0), Err(ProcessError::TimedOut { .. })), "zero budget times out");
            prop_assert!(shared.run_cancellable(&spec, &c_false).ok().flatten().is_some());
            prop_assert_eq!(shared.run_cancellable(&spec, &c_true), Ok(None));
            prop_assert!(shared.run_cancellable_with_timeout(&spec, t5, &c_false).ok().flatten().is_some());
            prop_assert!(shared.run_cancellable_with_budget(&spec, t5, 1_000, &c_false).ok().flatten().is_some());
            prop_assert!(matches!(
                shared.run_cancellable_with_budget(&spec, t5, 0, &c_false),
                Err(ProcessError::TimedOut { .. })
            ), "zero cancellable budget times out");
            prop_assert!(shared.run_with_env_policy(&spec, &ChildEnvPolicy::minimal(), None, None, None).is_ok());

            // Cancel while waiting for SharedProcessRunner lock via set_after_pre_lock_signal!
            let c_delayed = Arc::new(AtomicBool::new(false));
            let (pre_tx, pre_rx) = mpsc::sync_channel::<()>(1);
            let (hold_tx, hold_rx) = mpsc::sync_channel::<()>(1);
            let (entered_tx, entered_rx) = mpsc::sync_channel::<()>(1);
            let shared_holder = shared.clone();
            let holder_thread = std::thread::spawn(move || {
                drop(shared_holder.inspect(|_| {
                    let _ = entered_tx.send(());
                    let _ = hold_rx.recv();
                }));
            });
            let _ = entered_rx.recv();
            shared.set_after_pre_lock_signal(pre_tx);
            let mut shared_waiter = shared.clone();
            let spec_w = spec.clone();
            let c_w = Arc::clone(&c_delayed);
            let waiter_thread = std::thread::spawn(move || {
                shared_waiter.run_cancellable(&spec_w, &c_w)
            });
            let _ = pre_rx.recv();
            c_delayed.store(true, core::sync::atomic::Ordering::Release);
            let _ = hold_tx.send(());
            drop(holder_thread.join());
            prop_assert_eq!(waiter_thread.join().ok(), Some(Ok(None)));

            // Poison SharedProcessRunner lock without panic! macro -> inspect, run, run_cancellable all return Err!
            let shared_poison = shared.clone();
            let poison_thread = std::thread::spawn(move || {
                drop(shared_poison.inspect(|r| {
                    assert_eq!(r.remaining(), usize::MAX);
                }));
            });
            drop(poison_thread.join());
            prop_assert!(shared.inspect(FakeProcessRunner::remaining).is_err());
            prop_assert!(shared.run(&spec).is_err());
            prop_assert!(shared.run_cancellable(&spec, &c_false).is_err());
        }

        #[test]
        fn input_writer_output_reader_streams_helper_and_ports_enforce_all_contracts(
            payload_seg in "[a-z0-9]{1,12}",
        ) {
            // 1. input_writer.rs: real PipeWriter::has_room + write_while_wanted (multi-chunk, not-ready, Interrupted, WouldBlock, unwatched, fatal error)!
            if let Ok((mut r_end, w_end)) = io::pipe() {
                prop_assert!(never_wait(&r_end).is_ok());
                prop_assert_eq!(r_end.is_ready(0).ok(), Some(false));
                prop_assert_eq!(w_end.has_room(10).ok(), Some(true));
                let mut w_end_mut = w_end;
                prop_assert!(w_end_mut.write_all(b"x").is_ok());
                prop_assert_eq!(r_end.is_ready(10).ok(), Some(true));
                let mut one = [0u8; 1];
                prop_assert_eq!(r_end.read(&mut one).ok(), Some(1));
            }

            let wanted = Wanted::default();
            let weak = wanted.watch();
            let state = Arc::new(Mutex::new(ScriptedRoomyPipe {
                room: VecDeque::from([
                    Ok(false),
                    Ok(true),
                    Ok(true),
                    Ok(true),
                ]),
                writes: VecDeque::from([
                    Err(io::Error::new(io::ErrorKind::Interrupted, "intr")),
                    Err(io::Error::new(io::ErrorKind::WouldBlock, "wb")),
                    Ok(512),
                    Ok(100),
                ]),
                written: Vec::new(),
            }));
            let big_payload = vec![b'a'; 600];
            prop_assert!(write_while_wanted(MutexRoomyPipe(Arc::clone(&state)), &big_payload, &weak).is_ok());
            prop_assert_eq!(state.lock().unwrap_or_else(std::sync::PoisonError::into_inner).written.len(), 600);

            // Fatal write error -> returns Err!
            let state_err = Arc::new(Mutex::new(ScriptedRoomyPipe {
                room: VecDeque::from([Ok(true)]),
                writes: VecDeque::from([Err(io::Error::new(io::ErrorKind::BrokenPipe, "bp"))]),
                written: Vec::new(),
            }));
            prop_assert!(write_while_wanted(MutexRoomyPipe(state_err), b"abc", &weak).is_err());

            // Unwatched -> returns Err!
            drop(wanted);
            let state_unw = Arc::new(Mutex::new(ScriptedRoomyPipe {
                room: VecDeque::new(),
                writes: VecDeque::new(),
                written: Vec::new(),
            }));
            prop_assert!(write_while_wanted(MutexRoomyPipe(state_unw), b"abc", &weak).is_err());

            // 2. output_reader.rs: read_watched_stream_chunks (all branches!) + read_bounded_stream_chunks (ok, over limit, err, disconnected)!
            let leader = Arc::new(Mutex::new(Some(LeaderExit::default())));
            let watch = leader
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .as_ref()
                .map(LeaderExit::watch);
            if let Some(watch) = watch {
                let (tx, rx) = mpsc::channel();
                let l1 = Arc::clone(&leader);
                let l2 = Arc::clone(&leader);
                let rstate = Arc::new(Mutex::new(ScriptedReadyPipeState {
                    ready: VecDeque::from([
                        Ok(false), // MayRun -> LookAgain
                        Err(io::Error::new(io::ErrorKind::Interrupted, "i")), // MayRun -> Interrupted
                        Ok(true),  // MayRun -> Read (WouldBlock via WaitsAgain -> retry!)
                        Ok(true),  // MayRun -> Read (Data "hi"), hook marks leader exited!
                        Ok(true),  // Exited -> ask -> Read (Data "!")
                        Ok(false), // Exited -> ask -> Tell(LeaderOutputRead)!
                        Ok(false), // Exited (told=true) -> wait_for_output -> LookAgain, hook drops leader -> Unwatched!
                    ]),
                    reads: VecDeque::from([
                        Err(io::Error::new(io::ErrorKind::WouldBlock, "wb")),
                        Ok(b"hi".to_vec()),
                        Ok(b"!".to_vec()),
                    ]),
                    on_step: VecDeque::from([
                        Box::new(|| {}) as Box<dyn FnOnce() + Send>,
                        Box::new(|| {}),
                        Box::new(|| {}),
                        Box::new(move || {
                            if let Some(l) = l1.lock().unwrap_or_else(std::sync::PoisonError::into_inner).as_ref() {
                                l.tell();
                            }
                        }),
                        Box::new(|| {}),
                        Box::new(|| {}),
                        Box::new(move || {
                            drop(l2.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take());
                        }),
                    ]),
                }));
                read_watched_stream_chunks(ScriptedReadyPipe(rstate), 1024, &tx, &watch);
                let mut saw_mark = false;
                while let Ok(chunk) = rx.try_recv() {
                    if matches!(chunk, StreamChunk::LeaderOutputRead(_)) {
                        saw_mark = true;
                    }
                }
                prop_assert!(saw_mark);
            }

            // CannotTell error branch (before & after exit), non-WouldBlock read error, over-limit in watched pipe,
            // and unified read_bounded_stream_chunks (both under & over limit on same concrete Reader types)!
            let leader_ct = LeaderExit::default();
            let watch_ct = leader_ct.watch();
            let (tx_ct, rx_ct) = mpsc::channel();
            let rstate_ct = Arc::new(Mutex::new(ScriptedReadyPipeState {
                ready: VecDeque::from([Err(io::Error::other("poll-err"))]),
                reads: VecDeque::new(),
                on_step: VecDeque::new(),
            }));
            read_watched_stream_chunks(ScriptedReadyPipe(rstate_ct), 1024, &tx_ct, &watch_ct);
            prop_assert!(matches!(rx_ct.try_recv(), Ok(StreamChunk::CannotTell(_))), "must emit CannotTell");

            let leader_ask_err = LeaderExit::default();
            leader_ask_err.tell();
            let (tx_ae, rx_ae) = mpsc::channel();
            let rstate_ae = Arc::new(Mutex::new(ScriptedReadyPipeState {
                ready: VecDeque::from([Err(io::Error::other("ask-err"))]),
                reads: VecDeque::new(),
                on_step: VecDeque::new(),
            }));
            read_watched_stream_chunks(ScriptedReadyPipe(rstate_ae), 1024, &tx_ae, &leader_ask_err.watch());
            prop_assert!(matches!(rx_ae.try_recv(), Ok(StreamChunk::CannotTell(_))), "ask error emits CannotTell");

            let leader_we = LeaderExit::default();
            let (tx_we, rx_we) = mpsc::channel();
            let rstate_we = Arc::new(Mutex::new(ScriptedReadyPipeState {
                ready: VecDeque::from([Ok(true)]),
                reads: VecDeque::from([Err(io::Error::other("hard-read-err"))]),
                on_step: VecDeque::new(),
            }));
            read_watched_stream_chunks(ScriptedReadyPipe(rstate_we), 1024, &tx_we, &leader_we.watch());
            prop_assert!(matches!(rx_we.try_recv(), Ok(StreamChunk::Err(_))), "non-WouldBlock read error emits Err");

            let leader_wol = LeaderExit::default();
            let (tx_wol, rx_wol) = mpsc::channel();
            let rstate_wol = Arc::new(Mutex::new(ScriptedReadyPipeState {
                ready: VecDeque::from([Ok(true)]),
                reads: VecDeque::from([Ok(b"12345".to_vec())]),
                on_step: VecDeque::new(),
            }));
            read_watched_stream_chunks(ScriptedReadyPipe(rstate_wol), 3, &tx_wol, &leader_wol.watch());
            prop_assert!(matches!(rx_wol.try_recv(), Ok(StreamChunk::Err(_))), "watched over-limit emits Err");

            // Watched EOF (Ok(0)) on ScriptedReadyPipe!
            let leader_weof = LeaderExit::default();
            let (tx_weof, rx_weof) = mpsc::channel();
            let rstate_weof = Arc::new(Mutex::new(ScriptedReadyPipeState {
                ready: VecDeque::from([Ok(true), Ok(true)]),
                reads: VecDeque::from([Ok(b"ok".to_vec()), Ok(Vec::new())]),
                on_step: VecDeque::new(),
            }));
            read_watched_stream_chunks(ScriptedReadyPipe(rstate_weof), 1024, &tx_weof, &leader_weof.watch());
            prop_assert!(matches!(rx_weof.try_recv(), Ok(StreamChunk::Data(_))), "watched data");
            prop_assert!(matches!(rx_weof.try_recv(), Ok(StreamChunk::Eof)), "watched eof");

            let (tx_b_ok, rx_b_ok) = mpsc::channel();
            read_bounded_stream_chunks(io::Cursor::new(b"12345".as_slice()), 10, &tx_b_ok);
            prop_assert!(matches!(rx_b_ok.try_recv(), Ok(StreamChunk::Data(_))), "under-limit emits Data");
            let (tx_b, rx_b) = mpsc::channel();
            read_bounded_stream_chunks(io::Cursor::new(b"12345".as_slice()), 3, &tx_b);
            prop_assert!(matches!(rx_b.try_recv(), Ok(StreamChunk::Err(_))), "over-limit emits Err");

            let (tx_be, rx_be) = mpsc::channel();
            let bad_r = ScriptedReadyPipe(Arc::new(Mutex::new(ScriptedReadyPipeState {
                ready: VecDeque::new(),
                reads: VecDeque::from([
                    Err(io::Error::new(io::ErrorKind::Interrupted, "i")),
                    Ok(b"ab".to_vec()),
                    Ok(b"12345".to_vec()),
                ]),
                on_step: VecDeque::new(),
            })));
            read_bounded_stream_chunks(bad_r, 4, &tx_be);
            prop_assert!(matches!(rx_be.try_recv(), Ok(StreamChunk::Data(_))), "first chunk fits");
            prop_assert!(matches!(rx_be.try_recv(), Ok(StreamChunk::Err(_))), "second chunk exceeds max_bytes");

            let (tx_beof, rx_beof) = mpsc::channel();
            let eof_r = ScriptedReadyPipe(Arc::new(Mutex::new(ScriptedReadyPipeState {
                ready: VecDeque::new(),
                reads: VecDeque::from([Ok(b"ok".to_vec()), Ok(Vec::new())]),
                on_step: VecDeque::new(),
            })));
            read_bounded_stream_chunks(eof_r, 1024, &tx_beof);
            prop_assert!(matches!(rx_beof.try_recv(), Ok(StreamChunk::Data(_))), "bounded data");
            prop_assert!(matches!(rx_beof.try_recv(), Ok(StreamChunk::Eof)), "bounded eof");

            let (tx_be2, rx_be2) = mpsc::channel();
            let bad_r2 = ScriptedReadyPipe(Arc::new(Mutex::new(ScriptedReadyPipeState {
                ready: VecDeque::new(),
                reads: VecDeque::from([Err(io::Error::other("read-err"))]),
                on_step: VecDeque::new(),
            })));
            read_bounded_stream_chunks(bad_r2, 1024, &tx_be2);
            prop_assert!(matches!(rx_be2.try_recv(), Ok(StreamChunk::Err(_))), "read error emits Err");

            // 3. streams.rs: OutputStreamSlot, StreamSlots, ChildStdinStream, ChildOutputSender!
            prop_assert!(output_limit_exceeded_detail(10).contains("10"));
            let (_stx, srx) = mpsc::channel::<io::Result<()>>();
            let cs_p = ChildStdinStream::pending(srx);
            let cs_ok = ChildStdinStream::ready(Ok(()));
            let cs_err = ChildStdinStream::ready(Err(io::Error::other("e")));
            let dbg_p = format!("{cs_p:?}");
            let dbg_ok = format!("{cs_ok:?}");
            let dbg_err = format!("{cs_err:?}");
            prop_assert!(dbg_p.contains("Pending") && dbg_ok.contains("Ready(Ok)") && dbg_err.contains("Ready(Err)"));
            let writer_done = matches!(
                ChildStdinStream::from_writer(Vec::new(), b"hi".to_vec())
                    .map(ChildStdinStream::into_slot),
                Ok(crate::runner::streams::StreamSlot::Pending { rx, .. })
                    if matches!(rx.recv_timeout(Duration::from_secs(5)), Ok(Ok(())))
            );
            prop_assert!(writer_done);
            if let Ok((mut pr, pw)) = io::pipe() {
                let pipe_stream = ChildStdinStream::from_pipe(pw, b"hi".to_vec());
                let pipe_done = matches!(
                    pipe_stream.map(ChildStdinStream::into_slot),
                    Ok(crate::runner::streams::StreamSlot::Pending { rx, .. })
                        if matches!(rx.recv_timeout(Duration::from_secs(5)), Ok(Ok(())))
                );
                prop_assert!(pipe_done);
                let mut received = Vec::new();
                prop_assert_eq!(pr.read_to_end(&mut received).ok(), Some(2));
                prop_assert_eq!(received, b"hi");
            }

            let (sender, _ostream) = ChildOutputStream::paired();
            prop_assert!(sender.leader_output_was_read());

            // OutputStreamSlot ready_ok (ok + over limit), ready_err, watched + kept_coming > PIPE_HOLDS_AT_MOST + CannotTell + Disconnected + Err + Data over limit!
            let mut slot_over = OutputStreamSlot::ready_ok(vec![0u8; MAX_PROCESS_OUTPUT_BYTES + 1]);
            prop_assert!(slot_over.poll("stdout").is_err());
            prop_assert_eq!(slot_over.observed_bytes(), 0);
            prop_assert!(slot_over.into_bytes().is_empty());

            let mut slot_rerr = OutputStreamSlot::ready_err("boom".to_owned());
            prop_assert!(slot_rerr.poll("stdout").is_err());

            let (wtx, wrx) = mpsc::channel();
            let mut wslots = StreamSlots::empty();
            wslots.stdout = Some(OutputStreamSlot::watched(wrx, LeaderExit::default()));
            wslots.stderr = Some(OutputStreamSlot::pending(mpsc::channel().1));
            wslots.tell_leader_exit();
            prop_assert!(!wslots.has_whole_answer());
            prop_assert!(wslots.answer_may_still_be_whole());
            drop(wtx.send(StreamChunk::Data(vec![b'x'; PIPE_HOLDS_AT_MOST + 1])));
            drop(wslots.poll_all());
            prop_assert!(!wslots.answer_may_still_be_whole());
            // Subsequent poll hits kept_coming() == true early return!
            drop(wslots.poll_all());
            let _ = wslots.observed_output_bytes();
            let (out_b, _) = wslots.take_ready_outputs();
            prop_assert!(out_b.len() > PIPE_HOLDS_AT_MOST);
            wslots.clear();

            let mut non_watched = StreamSlots {
                stdin: None,
                stdout: Some(OutputStreamSlot::pending(mpsc::channel().1)),
                stderr: None,
            };
            prop_assert!(!non_watched.answer_may_still_be_whole());
            let mut out_err_slots = StreamSlots {
                stdin: None,
                stdout: Some(OutputStreamSlot::ready_err("stdout-err".to_owned())),
                stderr: None,
            };
            prop_assert!(out_err_slots.poll_all().is_err());
            let mut err_err_slots = StreamSlots {
                stdin: None,
                stdout: None,
                stderr: Some(OutputStreamSlot::ready_err("stderr-err".to_owned())),
            };
            prop_assert!(err_err_slots.poll_all().is_err());

            // StreamSlots poll_all across all stdin and output states!
            for (stdin_opt, expect_ok) in [
                (Some(ChildStdinStream::ready(Ok(()))), true),
                (Some(ChildStdinStream::ready(Err(io::Error::new(io::ErrorKind::BrokenPipe, "bp")))), true),
                (Some(ChildStdinStream::ready(Err(io::Error::other("io")))), false),
            ] {
                let mut sl = StreamSlots { stdin: stdin_opt.map(ChildStdinStream::into_slot), stdout: None, stderr: None };
                prop_assert_eq!(sl.poll_all().is_ok(), expect_ok);
            }
            for pending_res in [
                Some(Ok(())),
                Some(Err(io::Error::new(io::ErrorKind::BrokenPipe, "bp"))),
                Some(Err(io::Error::other("io"))),
                None,
            ] {
                let (ptx, prx) = mpsc::channel();
                if let Some(r) = pending_res {
                    drop(ptx.send(r));
                } else {
                    drop(ptx);
                }
                let mut sl = StreamSlots { stdin: Some(ChildStdinStream::pending(prx).into_slot()), stdout: None, stderr: None };
                drop(sl.poll_all());
            }
            // OutputStreamSlot: CannotTell, Data over limit, Err, Disconnected, LeaderOutputRead + Complete!
            for chunk_case in 0u8..5 {
                let (ctx, crx) = mpsc::channel();
                let mut slot = OutputStreamSlot::pending(crx);
                match chunk_case {
                    0 => { drop(ctx.send(StreamChunk::CannotTell(io::Error::other("ct")))); }
                    1 => { drop(ctx.send(StreamChunk::Data(vec![0u8; MAX_PROCESS_OUTPUT_BYTES + 1]))); }
                    2 => { drop(ctx.send(StreamChunk::Err(io::Error::other("e")))); }
                    3 => { drop(ctx); }
                    _ => {
                        drop(ctx.send(StreamChunk::LeaderOutputRead(LeaderOutputRead::scripted())));
                        drop(ctx.send(StreamChunk::Data(b"ok".to_vec())));
                        drop(ctx.send(StreamChunk::Eof));
                    }
                }
                let res = slot.poll("stdout");
                if chunk_case == 4 {
                    prop_assert_eq!(res, Ok(true));
                    prop_assert_eq!(slot.poll("stdout"), Ok(true));
                } else {
                    prop_assert!(res.is_err());
                }
            }

            // 4. ports.rs: default ProcessRunner, ProcessSpawner, BoxedSpawnedProcess::observed_output_bytes,
            //    build_std_command, spawn_in_cgroup_leaf, refuse_launcher_injection, ManagedChildPort & ProcessControlPort defaults!
            let Ok(echo_prog) = ProgramName::try_new("echo".to_owned()) else {
                return Err(TestCaseError::fail("echo program name must validate"));
            };
            let spec = CommandSpec {
                program: echo_prog,
                args: CommandArgs::empty(),
                stdin: CommandStdin::empty(),
                working_dir: WorkingDir::try_new("/tmp".to_owned()).ok(),
            };
            let mut mr = MinimalRunner { calls: 0 };
            let c_f = AtomicBool::new(false);
            let c_t = AtomicBool::new(true);
            let t5 = CliTimeoutSecs::const_new::<5>();
            prop_assert!(mr.run_with_env_policy(&spec, &ChildEnvPolicy::minimal(), Some(t5), Some(1_000), Some(&c_f)).is_ok());
            prop_assert!(mr.run_with_stop_handle(&spec, None, Some(1_000), Some(&c_f)).is_ok());
            prop_assert!(mr.run_with_stop_handle(&spec, Some(t5), None, Some(&c_f)).is_ok());
            prop_assert!(mr.run_with_stop_handle(&spec, None, None, Some(&c_f)).is_ok());
            prop_assert!(
                matches!(mr.run_with_stop_handle(&spec, None, None, Some(&c_t)), Ok(None)),
                "pre-cancelled run_with_stop_handle returns Ok(None)"
            );
            prop_assert!(mr.run_with_stop_handle(&spec, None, Some(0), None).is_err());
            prop_assert!(mr.run_with_stop_handle(&spec, Some(t5), Some(1_000), None).is_ok());
            prop_assert!(mr.run_with_stop_handle(&spec, None, Some(1_000), None).is_ok());
            prop_assert!(mr.run_with_stop_handle(&spec, Some(t5), None, None).is_ok());
            prop_assert!(mr.run_with_stop_handle(&spec, None, None, None).is_ok());
            prop_assert_eq!(mr.run_cancellable(&spec, &c_t), Ok(None));

            let boxed_sp = BoxedSpawnedProcess::new(Box::new(MinimalSpawnHandle));
            prop_assert_eq!(boxed_sp.observed_output_bytes(), 0);

            let mut ms = MinimalSpawner;
            prop_assert_eq!(ms.max_timeout(), None);
            prop_assert!(ms.spawn_with_env_policy(&spec, &ChildEnvPolicy::minimal(), Some(t5), Some(1_000)).is_ok());
            prop_assert!(ms.spawn_with_stop_handle(&spec, None, Some(1_000)).is_ok());
            prop_assert!(ms.spawn_with_stop_handle(&spec, Some(t5), None).is_ok());
            prop_assert!(ms.spawn_with_stop_handle(&spec, None, None).is_ok());
            prop_assert!(ms.spawn_with_stop_handle(&spec, None, Some(0)).is_err());

            #[cfg(unix)]
            {
                use std::os::unix::ffi::OsStringExt as _;
                let bad_os = OsString::from_vec(vec![0xff, 0xfe]);
                prop_assert!(!is_allowed_child_env_key(&bad_os, &ChildEnvPolicy::minimal()));
            }
            let cache_pol = ChildEnvPolicy::minimal().with_build_cache(SharedBuildCacheMode::Sccache);
            drop(build_std_command(&spec, &cache_pol));
            let cmd_with_env = build_std_command_with_env(
                &spec,
                &cache_pol,
                vec![(OsString::from("PATH"), OsString::from("/bin:/usr/bin")), (OsString::from("SECRET_KEY"), OsString::from("no"))],
            );
            prop_assert!(refuse_launcher_injection(&cmd_with_env).is_ok());

            // spawn_in_cgroup_leaf + refuse_launcher_injection + require_executable (LD_PRELOAD, missing program, absolute /bin/echo, PATH echo, no PATH)!
            if let (Ok(cg_root), Ok(cg_leaf_name), Ok(ld_var)) = (
                CgroupV2Root::try_new("/sys/fs/cgroup/symbiote".to_owned()),
                CgroupLeafName::try_new(format!("cg-{payload_seg}")),
                OperationalEnvVarName::try_new("LD_PRELOAD".to_owned()),
            ) {
                if let Ok(pol_ld) = ChildEnvPolicy::minimal().try_with_operational_var(ld_var)
                    && let Ok(leaf_ld) = CgroupV2Leaf::prepare(&cg_root, &cg_leaf_name, OkCgroupFs)
                {
                    prop_assert!(spawn_in_cgroup_leaf_with_env(
                        &spec,
                        &pol_ld,
                        leaf_ld,
                        vec![(OsString::from("LD_PRELOAD"), OsString::from("/x.so"))],
                    ).is_err());
                }
                if let Ok(missing_prog) = ProgramName::try_new("/nonexistent/symbiote-bin".to_owned())
                    && let Ok(leaf_m) = CgroupV2Leaf::prepare(&cg_root, &cg_leaf_name, OkCgroupFs)
                {
                    let mspec = CommandSpec { program: missing_prog, ..spec.clone() };
                    prop_assert!(spawn_in_cgroup_leaf(&mspec, &ChildEnvPolicy::minimal(), leaf_m).is_err());
                }
                if let Ok(abs_prog) = ProgramName::try_new("/bin/echo".to_owned())
                    && let Ok(leaf_ok) = CgroupV2Leaf::prepare(&cg_root, &cg_leaf_name, OkCgroupFs)
                {
                    let aspec = CommandSpec { program: abs_prog, working_dir: None, ..spec.clone() };
                    if let Ok((mut child, _leaf)) = spawn_in_cgroup_leaf_with_env(&aspec, &ChildEnvPolicy::minimal(), leaf_ok, Vec::new()) {
                        drop(child.wait());
                    }
                }
                if let Ok(leaf_path) = CgroupV2Leaf::prepare(&cg_root, &cg_leaf_name, OkCgroupFs) {
                    let pspec = CommandSpec { working_dir: None, ..spec.clone() };
                    if let Ok((mut child, _leaf)) = spawn_in_cgroup_leaf_with_env(
                        &pspec,
                        &ChildEnvPolicy::minimal(),
                        leaf_path,
                        vec![(OsString::from("PATH"), OsString::from("/bin:/usr/bin"))],
                    ) {
                        drop(child.wait());
                    }
                }
                if let Ok(missing_bare) = ProgramName::try_new("symbiote-not-on-path".to_owned())
                    && let Ok(leaf_nb) = CgroupV2Leaf::prepare(&cg_root, &cg_leaf_name, OkCgroupFs)
                {
                    let nbspec = CommandSpec { program: missing_bare, working_dir: None, ..spec.clone() };
                    prop_assert!(spawn_in_cgroup_leaf_with_env(
                        &nbspec,
                        &ChildEnvPolicy::minimal(),
                        leaf_nb,
                        vec![(OsString::from("PATH"), OsString::from("/nonexistent-symbiote-dir"))],
                    ).is_err());
                }
                if let Ok(mut entered_leaf) = CgroupV2Leaf::prepare(&cg_root, &cg_leaf_name, OkCgroupFs)
                    && entered_leaf.enter_by_launcher().is_ok()
                {
                    let es = CommandSpec { working_dir: None, ..spec.clone() };
                    prop_assert!(spawn_in_cgroup_leaf_with_env(
                        &es,
                        &ChildEnvPolicy::minimal(),
                        entered_leaf,
                        vec![(OsString::from("PATH"), OsString::from("/bin:/usr/bin"))],
                    ).is_err());
                }
                // Non-executable file + directory path for require_executable, and nonexistent working_dir for command.spawn()?!
                let tmp_noexec = std::env::temp_dir().join(format!("sym-noexec-{}-{payload_seg}", std::process::id()));
                drop(std::fs::write(&tmp_noexec, b"not-exec"));
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt as _;
                    drop(std::fs::set_permissions(&tmp_noexec, std::fs::Permissions::from_mode(0o644)));
                }
                if let Ok(noexec_prog) = ProgramName::try_new(tmp_noexec.to_string_lossy().into_owned())
                    && let Ok(leaf_ne) = CgroupV2Leaf::prepare(&cg_root, &cg_leaf_name, OkCgroupFs)
                {
                    let nespec = CommandSpec { program: noexec_prog, working_dir: None, ..spec.clone() };
                    prop_assert!(spawn_in_cgroup_leaf_with_env(&nespec, &ChildEnvPolicy::minimal(), leaf_ne, Vec::new()).is_err());
                }
                drop(std::fs::remove_file(&tmp_noexec));
                if let Ok(dir_prog) = ProgramName::try_new("/tmp".to_owned())
                    && let Ok(leaf_d) = CgroupV2Leaf::prepare(&cg_root, &cg_leaf_name, OkCgroupFs)
                {
                    let dspec = CommandSpec { program: dir_prog, working_dir: None, ..spec.clone() };
                    prop_assert!(spawn_in_cgroup_leaf_with_env(&dspec, &ChildEnvPolicy::minimal(), leaf_d, Vec::new()).is_err());
                }
                if let (Ok(abs_prog), Ok(bad_cwd), Ok(leaf_cwd)) = (
                    ProgramName::try_new("/bin/echo".to_owned()),
                    WorkingDir::try_new("/nonexistent-symbiote-cwd-dir".to_owned()),
                    CgroupV2Leaf::prepare(&cg_root, &cg_leaf_name, OkCgroupFs),
                ) {
                    let cspec = CommandSpec { program: abs_prog, working_dir: Some(bad_cwd), ..spec };
                    prop_assert!(spawn_in_cgroup_leaf_with_env(&cspec, &ChildEnvPolicy::minimal(), leaf_cwd, Vec::new()).is_err());
                }
            }

            let mc_full = MinimalManagedChild(ContainmentTier::FullContainment);
            let mut mc_pg = DefaultTierManagedChild;
            prop_assert_eq!(mc_full.session_escape_status(), SessionEscapeStatus::Contained);
            prop_assert_eq!(mc_pg.containment_tier(), ContainmentTier::ProcessGroupOnly);
            prop_assert_eq!(mc_pg.session_escape_status(), SessionEscapeStatus::UnverifiedProcessGroupOnly);
            prop_assert_eq!(mc_pg.probe_group_has_only_zombies().ok(), Some(false));
            prop_assert!(mc_pg.probe_group_stopped().is_err());
            prop_assert!(mc_pg.probe_reaped_group_absent().is_err());
            prop_assert!(mc_pg.adopt_orphan_on_drop());
            prop_assert!(mc_pg.finalize_containment().is_ok());
            let ctrl = DefaultControlPort;
            prop_assert_eq!(ctrl.containment_tier(), ContainmentTier::ProcessGroupOnly);
        }
    }
}

mod batch_c3_runner_core_contracts {
    use std::collections::VecDeque;
    use std::ffi::OsString;
    use std::fs;
    use std::io;
    use std::process::Command;
    use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
    use std::sync::{Arc, Mutex, mpsc};

    use proptest::prelude::*;
    use symbiote_runtime::{ClockPort, ManualClock, MonotonicInstant, SystemClock};

    use super::super::*;
    use crate::cgroup::CgroupV2Root;
    use crate::env_policy::ChildEnvPolicy;
    use crate::orphans::{FailedTries, Orphan};
    use crate::runner::lifecycle::{
        ActiveChild, ChildReapState, ManagedLifecycle, ManagedProcess,
        cleanup_managed_on_init_error, confirm_managed_abort, drive_managed_to_completion,
        drive_managed_to_completion_uncancellable, execute_group_kill, kill_and_reap,
    };
    use crate::runner::output_reader::LeaderExit;
    use crate::runner::streams::{OutputStreamSlot, StreamChunk, StreamSlots};

    struct ScriptedChildInner {
        poll_leader: VecDeque<io::Result<LeaderPollStatus>>,
        try_wait: VecDeque<io::Result<Option<ProcessExit>>>,
        kill_group: VecDeque<io::Result<GroupKillOutcome>>,
        kill_direct: VecDeque<io::Result<()>>,
        only_zombies: VecDeque<io::Result<bool>>,
        probe_stopped: VecDeque<io::Result<GroupProbeStatus>>,
        probe_absent: VecDeque<io::Result<bool>>,
        finalize: VecDeque<io::Result<()>>,
        tier: ContainmentTier,
        adopt_on_drop: bool,
        on_poll_leader: Option<Box<dyn FnMut() + Send>>,
        on_try_wait: Option<Box<dyn FnMut() + Send>>,
    }

    impl ScriptedChildInner {
        fn new() -> Self {
            Self {
                poll_leader: VecDeque::new(),
                try_wait: VecDeque::new(),
                kill_group: VecDeque::new(),
                kill_direct: VecDeque::new(),
                only_zombies: VecDeque::new(),
                probe_stopped: VecDeque::new(),
                probe_absent: VecDeque::new(),
                finalize: VecDeque::new(),
                tier: ContainmentTier::ProcessGroupOnly,
                adopt_on_drop: false,
                on_poll_leader: None,
                on_try_wait: None,
            }
        }
    }

    #[derive(Clone)]
    struct ScriptedManagedChild(Arc<Mutex<ScriptedChildInner>>);

    impl ScriptedManagedChild {
        fn new() -> (Self, Arc<Mutex<ScriptedChildInner>>) {
            let inner = Arc::new(Mutex::new(ScriptedChildInner::new()));
            (Self(Arc::clone(&inner)), inner)
        }
    }

    impl ManagedChildPort for ScriptedManagedChild {
        fn poll_leader_state(&mut self) -> io::Result<LeaderPollStatus> {
            let mut g = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(cb) = g.on_poll_leader.as_mut() {
                cb();
            }
            g.poll_leader.pop_front().unwrap_or(Ok(LeaderPollStatus::ExitedUnreaped))
        }

        fn try_wait_exit(&mut self) -> io::Result<Option<ProcessExit>> {
            let mut g = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(cb) = g.on_try_wait.as_mut() {
                cb();
            }
            g.try_wait.pop_front().unwrap_or(Ok(Some(ProcessExit::SUCCESS)))
        }

        fn kill_process_group(&mut self) -> io::Result<GroupKillOutcome> {
            let mut g = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            g.kill_group.pop_front().unwrap_or(Ok(GroupKillOutcome::Signaled))
        }

        fn kill_direct_child(&mut self) -> io::Result<()> {
            let mut g = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            g.kill_direct.pop_front().unwrap_or(Ok(()))
        }

        fn probe_group_has_only_zombies(&mut self) -> io::Result<bool> {
            let mut g = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            g.only_zombies.pop_front().unwrap_or(Ok(false))
        }

        fn probe_group_stopped(&mut self) -> io::Result<GroupProbeStatus> {
            let mut g = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            g.probe_stopped.pop_front().unwrap_or(Ok(GroupProbeStatus::NoLiveMembers))
        }

        fn probe_reaped_group_absent(&mut self) -> io::Result<bool> {
            let mut g = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            g.probe_absent.pop_front().unwrap_or(Ok(true))
        }

        fn containment_tier(&self) -> ContainmentTier {
            self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner).tier
        }

        fn adopt_orphan_on_drop(&self) -> bool {
            self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner).adopt_on_drop
        }

        fn finalize_containment(&mut self) -> io::Result<()> {
            let mut g = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            g.finalize.pop_front().unwrap_or(Ok(()))
        }
    }

    struct ScriptedControl {
        spawn_queue: VecDeque<io::Result<ScriptedManagedChild>>,
        stdin_res: VecDeque<io::Result<Option<ChildStdinStream>>>,
        stdout_res: VecDeque<io::Result<Option<ChildOutputStream>>>,
        stderr_res: VecDeque<io::Result<Option<ChildOutputStream>>>,
        tier: ContainmentTier,
    }

    impl ScriptedControl {
        fn new() -> Self {
            Self {
                spawn_queue: VecDeque::new(),
                stdin_res: VecDeque::new(),
                stdout_res: VecDeque::new(),
                stderr_res: VecDeque::new(),
                tier: ContainmentTier::ProcessGroupOnly,
            }
        }
    }

    impl ProcessControlPort for ScriptedControl {
        type Child = ScriptedManagedChild;

        fn containment_tier(&self) -> ContainmentTier {
            self.tier
        }

        fn spawn_child(
            &mut self,
            _spec: &CommandSpec,
            _env_policy: &ChildEnvPolicy,
        ) -> io::Result<Self::Child> {
            self.spawn_queue.pop_front().unwrap_or_else(|| Ok(ScriptedManagedChild::new().0))
        }

        fn start_stdin(
            &mut self,
            _child: &mut Self::Child,
            _stdin: &CommandStdin,
        ) -> io::Result<Option<ChildStdinStream>> {
            self.stdin_res.pop_front().unwrap_or(Ok(None))
        }

        fn start_stdout(
            &mut self,
            _child: &mut Self::Child,
        ) -> io::Result<Option<ChildOutputStream>> {
            self.stdout_res.pop_front().unwrap_or(Ok(None))
        }

        fn start_stderr(
            &mut self,
            _child: &mut Self::Child,
        ) -> io::Result<Option<ChildOutputStream>> {
            self.stderr_res.pop_front().unwrap_or(Ok(None))
        }
    }

    struct ScriptedStopHandle {
        kill_res: VecDeque<Result<(), ProcessError>>,
        poll_res: VecDeque<ProcessStopStatus>,
        exhaust_res: VecDeque<ProcessStopStatus>,
        adopt: bool,
    }

    impl SpawnedProcess for ScriptedStopHandle {
        fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
            Ok(None)
        }

        fn kill(&mut self) -> Result<(), ProcessError> {
            self.kill_res.pop_front().unwrap_or(Ok(()))
        }

        fn poll_stop_status(&mut self) -> ProcessStopStatus {
            self.poll_res.pop_front().unwrap_or(ProcessStopStatus::Inconclusive)
        }

        fn poll_stop_status_after_kill_exhaustion(&mut self) -> ProcessStopStatus {
            self.exhaust_res.pop_front().unwrap_or(ProcessStopStatus::Inconclusive)
        }

        fn adopt_orphan_on_drop(&self) -> bool {
            self.adopt
        }
    }

    enum ThreadedAction {
        Ok(Option<ProcessOutput>),
        Err(ProcessFailure),
        Panic,
        BlockThenOk {
            entered: mpsc::SyncSender<()>,
            release: mpsc::Receiver<()>,
            out: Option<ProcessOutput>,
        },
        SetCancelAndOk(ProcessOutput),
    }

    struct ScriptedThreadedRunner {
        max_to: Option<CliTimeoutSecs>,
        actions: Arc<Mutex<VecDeque<ThreadedAction>>>,
    }

    impl Clone for ScriptedThreadedRunner {
        fn clone(&self) -> Self {
            Self { max_to: self.max_to, actions: Arc::clone(&self.actions) }
        }
    }

    impl ProcessRunner for ScriptedThreadedRunner {
        fn max_timeout(&self) -> Option<CliTimeoutSecs> {
            self.max_to
        }

        fn run(&mut self, _spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
            Ok(ProcessOutput::new(ProcessExit::SUCCESS, "default", ""))
        }

        fn run_with_stop_handle(
            &mut self,
            _spec: &CommandSpec,
            _timeout: Option<CliTimeoutSecs>,
            _budget_ms: Option<u64>,
            cancelled: Option<&AtomicBool>,
        ) -> Result<Option<ProcessOutput>, ProcessFailure> {
            let action =
                self.actions.lock().unwrap_or_else(std::sync::PoisonError::into_inner).pop_front();
            match action {
                Some(ThreadedAction::Ok(out)) => Ok(out),
                Some(ThreadedAction::Err(fail)) => Err(fail),
                Some(ThreadedAction::Panic) => {
                    std::panic::resume_unwind(Box::new("scripted worker panic"))
                }
                Some(ThreadedAction::BlockThenOk { entered, release, out }) => {
                    let _ = entered.send(());
                    let _ = release.recv();
                    Ok(out)
                }
                Some(ThreadedAction::SetCancelAndOk(out)) => {
                    if let Some(flag) = cancelled {
                        flag.store(true, AtomicOrdering::Release);
                    }
                    Ok(Some(out))
                }
                None => Ok(Some(ProcessOutput::new(ProcessExit::SUCCESS, "ok", ""))),
            }
        }

        fn run_with_env_policy(
            &mut self,
            spec: &CommandSpec,
            _env_policy: &ChildEnvPolicy,
            timeout: Option<CliTimeoutSecs>,
            budget_ms: Option<u64>,
            cancelled: Option<&AtomicBool>,
        ) -> Result<Option<ProcessOutput>, ProcessFailure> {
            self.run_with_stop_handle(spec, timeout, budget_ms, cancelled)
        }
    }

    fn unified_start_streams(c: &mut ScriptedManagedChild, _s: &mut StreamSlots) -> io::Result<()> {
        c.finalize_containment()
    }

    fn make_managed(
        child: ScriptedManagedChild,
        clock: Arc<ManualClock>,
        deadline_ms: u64,
        streams: StreamSlots,
    ) -> ManagedProcess<ScriptedManagedChild, Arc<ManualClock>> {
        ManagedProcess {
            lifecycle: ManagedLifecycle::Active(ActiveChild::running(child)),
            streams,
            clock,
            deadline: MonotonicInstant::from_millis(deadline_ms),
            timeout: CliTimeoutSecs::const_new::<5>(),
            post_exit_grace_ms: 50,
            leader_probe_interval_ms: 10,
            last_leader_probe: None,
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(4))]

        #[test]
        fn process_group_parsers_and_probes_enforce_all_containment_contracts(
            pid_raw in 10u32..50_000,
        ) {
            // 1. classify_kill_output & classify_kill_zero_output!
            prop_assert_eq!(classify_kill_output(true, "").ok(), Some(GroupKillOutcome::Signaled));
            prop_assert_eq!(
                classify_kill_output(false, "kill: No such process").ok(),
                Some(GroupKillOutcome::NoSuchProcessGroup)
            );
            prop_assert_eq!(
                classify_kill_output(false, "kill: Operation not permitted").ok(),
                Some(GroupKillOutcome::PermissionDenied)
            );
            prop_assert!(classify_kill_output(false, "unknown").is_err());

            prop_assert_eq!(classify_kill_zero_output(true, "").ok(), Some(false));
            prop_assert_eq!(classify_kill_zero_output(false, "No such process").ok(), Some(true));
            prop_assert!(classify_kill_zero_output(false, "Operation not permitted").is_err());

            // 2. parse_ps_group_has_only_zombies & parse_ps_group_stop_state!
            let z_ok = format!("\n{pid_raw} {pid_raw} Z+\n{} {pid_raw} ?E\n", pid_raw + 1);
            prop_assert_eq!(parse_ps_group_has_only_zombies(&z_ok, pid_raw), Some(true));
            prop_assert_eq!(parse_ps_group_has_only_zombies("", pid_raw), Some(false));
            let z_no_leader = format!("{} {pid_raw} Z\n", pid_raw + 1);
            prop_assert_eq!(parse_ps_group_has_only_zombies(&z_no_leader, pid_raw), Some(false));
            let z_live = format!("{pid_raw} {pid_raw} S\n");
            prop_assert_eq!(parse_ps_group_has_only_zombies(&z_live, pid_raw), Some(false));
            prop_assert_eq!(parse_ps_group_has_only_zombies("bad 1 Z", pid_raw), None);
            prop_assert_eq!(parse_ps_group_has_only_zombies("1", pid_raw), None);
            prop_assert_eq!(parse_ps_group_has_only_zombies("1 bad Z", pid_raw), None);
            prop_assert_eq!(parse_ps_group_has_only_zombies("1 1", pid_raw), None);
            prop_assert_eq!(parse_ps_group_has_only_zombies(&format!("{pid_raw} {pid_raw} Z extra"), pid_raw), None);
            prop_assert_eq!(parse_ps_group_has_only_zombies(&format!("{pid_raw} {} Z", pid_raw + 1), pid_raw), None);

            let ps_z = format!("\n{pid_raw} {pid_raw} Z\n");
            prop_assert_eq!(parse_ps_group_stop_state(&ps_z, pid_raw), Some(GroupProbeStatus::NoLiveMembers));
            let ps_live = format!("{pid_raw} {pid_raw} S+\n");
            prop_assert_eq!(parse_ps_group_stop_state(&ps_live, pid_raw), Some(GroupProbeStatus::LiveMembersRemain));
            prop_assert_eq!(parse_ps_group_stop_state("", pid_raw), None);
            prop_assert_eq!(parse_ps_group_stop_state("x 1 Z", pid_raw), None);
            prop_assert_eq!(parse_ps_group_stop_state("1", pid_raw), None);
            prop_assert_eq!(parse_ps_group_stop_state("1 x Z", pid_raw), None);
            prop_assert_eq!(parse_ps_group_stop_state("1 1", pid_raw), None);
            prop_assert_eq!(parse_ps_group_stop_state(&format!("{pid_raw} {pid_raw} Z extra"), pid_raw), None);
            prop_assert_eq!(parse_ps_group_stop_state(&format!("{pid_raw} {} Z", pid_raw + 1), pid_raw), None);

            // 3. A missing process list cannot establish that a group has stopped.
            let rows = |text| Ok(Answer { succeeded: true, text });
            let probe = |ps, success, text| {
                resolve_macos_group_probe(ps, pid_raw, || classify_kill_zero_output(success, text))
            };
            let denied = format!("kill: -{pid_raw}: Operation not permitted\n");
            let absent = format!("kill: -{pid_raw}: No such process\n");
            prop_assert_eq!(probe(rows(ps_z), true, "")?, GroupProbeStatus::NoLiveMembers);
            prop_assert_eq!(probe(rows(ps_live), false, &absent)?, GroupProbeStatus::LiveMembersRemain);
            prop_assert!(probe(rows(String::new()), false, &absent).is_err());
            let failed = Ok(Answer { succeeded: false, text: String::new() });
            prop_assert_eq!(probe(failed, false, &absent)?, GroupProbeStatus::NoLiveMembers);
            for error in [io::ErrorKind::PermissionDenied, io::ErrorKind::TimedOut] {
                let missing = || Err(error.into());
                prop_assert_eq!(probe(missing(), true, "")?, GroupProbeStatus::LiveMembersRemain);
                prop_assert_eq!(probe(missing(), false, &denied)?, GroupProbeStatus::RestrictedVisibility);
                prop_assert_eq!(probe(missing(), false, &absent)?, GroupProbeStatus::NoLiveMembers);
                prop_assert!(probe(missing(), false, "").is_err());
            }
            #[cfg(target_os = "macos")]
            {
                use process_group::resolve_macos_group_kill;

                let pid = PosixPid::try_from_u32(pid_raw).expect("valid group id");
                let late = |check| resolve_macos_group_kill(Err(io::ErrorKind::TimedOut.into()), pid, check);
                prop_assert!(late(|_| Ok(true))?);
                prop_assert!(!late(|_| Ok(false))?);
                prop_assert!(!late(|_| Err(nix::errno::Errno::ECHILD.into()))?);
                prop_assert!(late(|_| Err(io::ErrorKind::Other.into())).is_err());
                prop_assert!(resolve_macos_group_kill(rows(z_ok), pid, |_| Ok(false))?);
                prop_assert!(!resolve_macos_group_kill(rows(z_live), pid, |_| Ok(true))?);
            }

            // 4. parse_proc_stat_pgid & proc_mountinfo_has_unrestricted_visibility!
            let stat_ok = format!("{pid_raw} (a)b) Z 1 {pid_raw} 0");
            prop_assert_eq!(parse_proc_stat_pgid(stat_ok.as_bytes()), ProcStatPgid::Group(pid_raw));
            prop_assert_eq!(parse_proc_stat_pgid(b"1 (a) X 0 -1 -1"), ProcStatPgid::Gone);
            prop_assert_eq!(parse_proc_stat_pgid(b"no-paren"), ProcStatPgid::Malformed);
            prop_assert_eq!(parse_proc_stat_pgid(&[b')', b' ', 0xff]), ProcStatPgid::Malformed);
            prop_assert_eq!(parse_proc_stat_pgid(b"1 (a)"), ProcStatPgid::Malformed);
            prop_assert_eq!(parse_proc_stat_pgid(b"1 (a) Z"), ProcStatPgid::Malformed);
            prop_assert_eq!(parse_proc_stat_pgid(b"1 (a) Z 1"), ProcStatPgid::Malformed);
            prop_assert_eq!(parse_proc_stat_pgid(b"1 (a) Z 1 bad"), ProcStatPgid::Malformed);
            prop_assert_eq!(parse_proc_stat_pgid(b"1 (a) Z 1 -2"), ProcStatPgid::Malformed);

            let valid_mi = "no-sep\n - proc\n1 - proc\n1 2 0:1 / /other rw - proc proc rw\n10 1 0:4 / /proc rw,hidepid=0 - proc proc rw,hidepid=off\n20 10 0:4 / /proc rw - proc proc rw\n";
            prop_assert!(proc_mountinfo_has_unrestricted_visibility(valid_mi));
            prop_assert!(!proc_mountinfo_has_unrestricted_visibility(""));
            prop_assert!(!proc_mountinfo_has_unrestricted_visibility("10 1 0:4 / /proc rw,hidepid=2 - proc proc rw\n"));
            prop_assert!(!proc_mountinfo_has_unrestricted_visibility("10 1 0:4 / /proc rw - tmpfs tmpfs rw\n"));
            prop_assert!(!proc_mountinfo_has_unrestricted_visibility("bad 1 0:4 / /proc rw - proc proc rw\n"));
            prop_assert!(!proc_mountinfo_has_unrestricted_visibility("10 bad 0:4 / /proc rw - proc proc rw\n"));
            prop_assert!(!proc_mountinfo_has_unrestricted_visibility("10 1 0:4 / /proc - proc proc rw\n"));
            prop_assert!(!proc_mountinfo_has_unrestricted_visibility("10 1 0:4 / /proc rw - \n"));
            prop_assert!(!proc_mountinfo_has_unrestricted_visibility("10 1 0:4 / /proc rw - proc proc\n"));
            // Duplicate mount_id, multiple active leaves, cycle, disconnected chain!
            prop_assert!(!proc_mountinfo_has_unrestricted_visibility("10 1 0:4 / /proc rw - proc proc rw\n10 1 0:4 / /proc rw - proc proc rw\n"));
            prop_assert!(!proc_mountinfo_has_unrestricted_visibility("10 1 0:4 / /proc rw - proc proc rw\n20 2 0:4 / /proc rw - proc proc rw\n"));
            prop_assert!(!proc_mountinfo_has_unrestricted_visibility("10 20 0:4 / /proc rw - proc proc rw\n20 10 0:4 / /proc rw - proc proc rw\n"));
            // Cycle with one tail + one cycle node: 30->10, 10->20, 20->10 -> visited > mounts.len()!
            prop_assert!(!proc_mountinfo_has_unrestricted_visibility("10 20 0:4 / /proc rw - proc proc rw\n20 10 0:4 / /proc rw - proc proc rw\n30 10 0:4 / /proc rw - proc proc rw\n"));
            // Disconnected: 30->1 (active), plus cycle 10<->20 -> visited == 1 != 3!
            prop_assert!(!proc_mountinfo_has_unrestricted_visibility("10 20 0:4 / /proc rw - proc proc rw\n20 10 0:4 / /proc rw - proc proc rw\n30 1 0:4 / /proc rw - proc proc rw\n"));
            // Line with <5 left fields (no mount_point)!
            prop_assert!(!proc_mountinfo_has_unrestricted_visibility("10 1 0:4 / - proc proc rw\n"));

            // 5. is_proc_vanished_error, parse_ps_leader_is_zombie, parse_proc_status_is_waitable_zombie, parse_ps_linux_is_waitable_zombie!
            prop_assert!(is_proc_vanished_error(&io::Error::new(io::ErrorKind::NotFound, "nf")));
            prop_assert!(is_proc_vanished_error(&io::Error::from_raw_os_error(3)));
            prop_assert!(!is_proc_vanished_error(&io::Error::new(io::ErrorKind::PermissionDenied, "pd")));

            prop_assert_eq!(parse_ps_leader_is_zombie("Z+\n"), Some(true));
            prop_assert_eq!(parse_ps_leader_is_zombie("S\n"), Some(false));
            prop_assert_eq!(parse_ps_leader_is_zombie(" \n "), None);
            prop_assert_eq!(parse_ps_leader_is_zombie("Z\nS\n"), None);

            prop_assert_eq!(
                parse_proc_status_is_waitable_zombie("State:\tZ (zombie)\nThreads:\t1\n"),
                ProcStatusZombieProbe::WaitableZombie
            );
            prop_assert_eq!(
                parse_proc_status_is_waitable_zombie("State:\tX (dead)\nThreads:\t1\n"),
                ProcStatusZombieProbe::WaitableZombie
            );
            prop_assert_eq!(
                parse_proc_status_is_waitable_zombie("State:\tZ\nThreads:\t2\n"),
                ProcStatusZombieProbe::Alive
            );
            prop_assert_eq!(
                parse_proc_status_is_waitable_zombie("State:\tS\nThreads:\t1\n"),
                ProcStatusZombieProbe::Alive
            );
            prop_assert_eq!(
                parse_proc_status_is_waitable_zombie("State:\tZ\nThreads:\t0\n"),
                ProcStatusZombieProbe::Gone
            );
            prop_assert_eq!(
                parse_proc_status_is_waitable_zombie("State:\tX (dead)\nThreads:\t0\n"),
                ProcStatusZombieProbe::Gone
            );
            prop_assert_eq!(
                parse_proc_status_is_waitable_zombie("State:\tZ\n"),
                ProcStatusZombieProbe::Malformed
            );
            prop_assert_eq!(
                parse_proc_status_is_waitable_zombie("Threads:\t0\n"),
                ProcStatusZombieProbe::Malformed
            );
            prop_assert_eq!(
                parse_proc_status_is_waitable_zombie("Threads:\t1\n"),
                ProcStatusZombieProbe::Malformed
            );

            prop_assert_eq!(parse_ps_linux_is_waitable_zombie("\nZ 1\n"), Some(true));
            prop_assert_eq!(parse_ps_linux_is_waitable_zombie("S 1\n"), Some(false));
            prop_assert_eq!(parse_ps_linux_is_waitable_zombie("Z 2\n"), Some(false));
            prop_assert_eq!(parse_ps_linux_is_waitable_zombie("Z 0\n"), None);
            prop_assert_eq!(parse_ps_linux_is_waitable_zombie("Z 1 extra\n"), None);
            prop_assert_eq!(parse_ps_linux_is_waitable_zombie("Z 1\nS 1\n"), None);
            prop_assert_eq!(parse_ps_linux_is_waitable_zombie(""), None);

            // 6. probe_linux_process_group_stopped_in + read_proc_dir_entries + probe_linux_leader_is_zombie_in!
            let Some(pgid) = PosixPid::try_from_u32(pid_raw) else {
                return Err(TestCaseError::fail("pid_raw must be valid PosixPid"));
            };
            let fake_proc = std::env::temp_dir().join(format!("symbiote-prop-proc-{}-{pid_raw}", std::process::id()));
            drop(fs::remove_dir_all(&fake_proc));
            prop_assert!(fs::create_dir_all(fake_proc.join("self")).is_ok());

            // is_absent true & Err
            prop_assert_eq!(
                probe_linux_process_group_stopped_in(&fake_proc, pgid, &mut || Ok(true), &mut read_proc_dir_entries).ok(),
                Some(GroupProbeStatus::NoLiveMembers)
            );
            prop_assert!(
                probe_linux_process_group_stopped_in(&fake_proc, pgid, &mut || Err(io::Error::other("e")), &mut read_proc_dir_entries).is_err()
            );
            // Missing mountinfo -> Err
            prop_assert!(
                probe_linux_process_group_stopped_in(&fake_proc, pgid, &mut || Ok(false), &mut read_proc_dir_entries).is_err()
            );
            // Restricted mountinfo -> RestrictedVisibility
            prop_assert!(fs::write(fake_proc.join("self/mountinfo"), "10 1 0:4 / /proc rw,hidepid=2 - proc proc rw\n").is_ok());
            prop_assert_eq!(
                probe_linux_process_group_stopped_in(&fake_proc, pgid, &mut || Ok(false), &mut read_proc_dir_entries).ok(),
                Some(GroupProbeStatus::RestrictedVisibility)
            );
            // Unrestricted mountinfo
            prop_assert!(fs::write(fake_proc.join("self/mountinfo"), "10 1 0:4 / /proc rw - proc proc rw\n").is_ok());
            // read_entries Err & entry Err & non-UTF-8 entry!
            prop_assert!(
                probe_linux_process_group_stopped_in(&fake_proc, pgid, &mut || Ok(false), &mut |_| Err(io::Error::other("dir"))).is_err()
            );
            prop_assert!(
                probe_linux_process_group_stopped_in(&fake_proc, pgid, &mut || Ok(false), &mut |_| Ok(vec![Err(io::Error::other("ent"))])).is_err()
            );
            #[cfg(unix)]
            {
                use std::os::unix::ffi::OsStringExt as _;
                let bad_name = OsString::from_vec(vec![0xff, 0xfe]);
                prop_assert_eq!(
                    probe_linux_process_group_stopped_in(&fake_proc, pgid, &mut || Ok(false), &mut |_| Ok(vec![Ok(bad_name.clone())])).ok(),
                    Some(GroupProbeStatus::NoLiveMembers)
                );
            }
            // Populate entries: non-numeric ("self"), vanished stat (pid+1), different pgid (pid+2), vanished status (pid+3), reaped stat pgid -1 (pid+4), reaped status Threads: 0 (pid+5), zombie (pid)!
            prop_assert!(fs::create_dir_all(fake_proc.join((pid_raw + 1).to_string())).is_ok());
            prop_assert!(fs::create_dir_all(fake_proc.join((pid_raw + 2).to_string())).is_ok());
            let stat_other = format!("{} (x) S 1 {} 0", pid_raw + 2, pid_raw + 99);
            prop_assert!(fs::write(fake_proc.join((pid_raw + 2).to_string()).join("stat"), stat_other).is_ok());
            prop_assert!(fs::create_dir_all(fake_proc.join((pid_raw + 3).to_string())).is_ok());
            let stat_vanished = format!("{} (x) Z 1 {pid_raw} 0", pid_raw + 3);
            prop_assert!(fs::write(fake_proc.join((pid_raw + 3).to_string()).join("stat"), stat_vanished).is_ok());
            prop_assert!(fs::create_dir_all(fake_proc.join((pid_raw + 4).to_string())).is_ok());
            let stat_reaped = format!("{} (gone) X 0 -1 -1 0 -1", pid_raw + 4);
            prop_assert!(fs::write(fake_proc.join((pid_raw + 4).to_string()).join("stat"), stat_reaped).is_ok());
            prop_assert!(fs::create_dir_all(fake_proc.join((pid_raw + 5).to_string())).is_ok());
            let stat_reaped_member = format!("{} (gone-member) Z 1 {pid_raw} 0", pid_raw + 5);
            prop_assert!(fs::write(fake_proc.join((pid_raw + 5).to_string()).join("stat"), stat_reaped_member).is_ok());
            prop_assert!(fs::write(fake_proc.join((pid_raw + 5).to_string()).join("status"), "State:\tX (dead)\nThreads:\t0\n").is_ok());
            prop_assert!(fs::create_dir_all(fake_proc.join(pid_raw.to_string())).is_ok());
            let stat_self = format!("{pid_raw} (x) Z 1 {pid_raw} 0");
            prop_assert!(fs::write(fake_proc.join(pid_raw.to_string()).join("stat"), stat_self).is_ok());
            prop_assert!(fs::write(fake_proc.join(pid_raw.to_string()).join("status"), "State:\tZ\nThreads:\t1\n").is_ok());
            prop_assert_eq!(
                probe_linux_process_group_stopped_in(&fake_proc, pgid, &mut || Ok(false), &mut read_proc_dir_entries).ok(),
                Some(GroupProbeStatus::NoLiveMembers)
            );
            // Live member -> LiveMembersRemain!
            prop_assert!(fs::write(fake_proc.join(pid_raw.to_string()).join("status"), "State:\tS\nThreads:\t1\n").is_ok());
            prop_assert_eq!(
                probe_linux_process_group_stopped_in(&fake_proc, pgid, &mut || Ok(false), &mut read_proc_dir_entries).ok(),
                Some(GroupProbeStatus::LiveMembersRemain)
            );
            // Malformed status -> Err!
            prop_assert!(fs::write(fake_proc.join(pid_raw.to_string()).join("status"), "bad").is_ok());
            prop_assert!(
                probe_linux_process_group_stopped_in(&fake_proc, pgid, &mut || Ok(false), &mut read_proc_dir_entries).is_err()
            );
            // Unreadable status (directory) -> Err!
            drop(fs::remove_file(fake_proc.join(pid_raw.to_string()).join("status")));
            prop_assert!(fs::create_dir_all(fake_proc.join(pid_raw.to_string()).join("status")).is_ok());
            prop_assert!(
                probe_linux_process_group_stopped_in(&fake_proc, pgid, &mut || Ok(false), &mut read_proc_dir_entries).is_err()
            );
            drop(fs::remove_dir_all(fake_proc.join(pid_raw.to_string()).join("status")));
            // Malformed stat -> Err!
            prop_assert!(fs::write(fake_proc.join(pid_raw.to_string()).join("stat"), "malformed").is_ok());
            prop_assert!(
                probe_linux_process_group_stopped_in(&fake_proc, pgid, &mut || Ok(false), &mut read_proc_dir_entries).is_err()
            );
            // Unreadable stat (directory) -> Err!
            drop(fs::remove_file(fake_proc.join(pid_raw.to_string()).join("stat")));
            prop_assert!(fs::create_dir_all(fake_proc.join(pid_raw.to_string()).join("stat")).is_ok());
            prop_assert!(
                probe_linux_process_group_stopped_in(&fake_proc, pgid, &mut || Ok(false), &mut read_proc_dir_entries).is_err()
            );
            // read_proc_dir_entries on missing path -> Err!
            prop_assert!(read_proc_dir_entries(&fake_proc.join("nonexistent")).is_err());

            // probe_linux_leader_is_zombie_in: WaitableZombie, Alive, Gone, Malformed, missing status -> ask_ps (err, failed, ok valid, ok malformed)!
            prop_assert!(fs::write(fake_proc.join(pid_raw.to_string()).join("status"), "State:\tZ\nThreads:\t1\n").is_ok());
            prop_assert_eq!(
                probe_linux_leader_is_zombie_in(&fake_proc, pgid, &mut |_| Err(io::Error::other("unused"))).ok(),
                Some(true)
            );
            prop_assert!(fs::write(fake_proc.join(pid_raw.to_string()).join("status"), "State:\tS\nThreads:\t1\n").is_ok());
            prop_assert_eq!(
                probe_linux_leader_is_zombie_in(&fake_proc, pgid, &mut |_| Err(io::Error::other("unused"))).ok(),
                Some(false)
            );
            prop_assert!(fs::write(fake_proc.join(pid_raw.to_string()).join("status"), "State:\tX (dead)\nThreads:\t0\n").is_ok());
            prop_assert_eq!(
                probe_linux_leader_is_zombie_in(&fake_proc, pgid, &mut |_| Err(io::Error::other("unused")))
                    .err()
                    .map(|err| err.kind()),
                Some(io::ErrorKind::NotFound)
            );
            prop_assert!(fs::write(fake_proc.join(pid_raw.to_string()).join("status"), "bad").is_ok());
            prop_assert_eq!(
                probe_linux_leader_is_zombie_in(&fake_proc, pgid, &mut |_| Err(io::Error::other("unused")))
                    .err()
                    .map(|err| err.kind()),
                Some(io::ErrorKind::Other)
            );
            drop(fs::remove_file(fake_proc.join(pid_raw.to_string()).join("status")));
            prop_assert!(
                probe_linux_leader_is_zombie_in(&fake_proc, pgid, &mut |_| Err(io::Error::other("ps-err"))).is_err()
            );
            let ps_fail = probe_linux_leader_is_zombie_in(&fake_proc, pgid, &mut |_| Ok(Answer { succeeded: false, text: String::new() }));
            prop_assert!(ps_fail.is_err());
            let ps_bad = probe_linux_leader_is_zombie_in(&fake_proc, pgid, &mut |_| Ok(Answer { succeeded: true, text: "bad".to_owned() }));
            prop_assert!(ps_bad.is_err());
            let ps_ok = probe_linux_leader_is_zombie_in(&fake_proc, pgid, &mut |_| Ok(Answer { succeeded: true, text: "Z 1\n".to_owned() }));
            prop_assert_eq!(ps_ok.ok(), Some(true));
            drop(fs::remove_dir_all(&fake_proc));

            // 7. status_to_process_exit for both Exited and Signaled + nonexistent PID probes on macOS!
            if let Ok(mut c) = Command::new("/bin/sleep").arg("10").spawn() {
                drop(c.kill());
                if let Ok(st) = c.wait() {
                    prop_assert_eq!(status_to_process_exit(st), ProcessExit::Signaled);
                }
            }
            #[cfg(target_os = "macos")]
            {
                prop_assert_eq!(process_group_has_only_zombies(PosixPid::MAX).ok(), Some(false));
            }
            prop_assert!(probe_leader_is_zombie(PosixPid::MAX).is_err());
        }

        #[test]
        fn keeps_the_exit_until_signal_zero_confirms_group_absence(code in any::<u8>()) {
            let (child, inner) = ScriptedManagedChild::new();
            let exit = ProcessExit::Exited(ExitCode::new(code));
            let denied = || classify_kill_zero_output(false, "Operation not permitted");
            {
                let mut script = inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                script.kill_group.push_back(Ok(GroupKillOutcome::PermissionDenied));
                script.only_zombies.push_back(Ok(true));
                script.probe_stopped.push_back(resolve_macos_group_probe(
                    Err(io::ErrorKind::TimedOut.into()), 42, denied,
                ));
                script.try_wait.push_back(Ok(Some(exit)));
                script.probe_absent.extend([
                    denied(),
                    classify_kill_zero_output(true, ""),
                    classify_kill_zero_output(false, "No such process"),
                ]);
            }
            let mut process = make_managed(child, Arc::new(ManualClock::new()), 50, StreamSlots::empty());

            prop_assert!(matches!(process.try_wait(), Err(ProcessError::IoFailed(_))));
            prop_assert_eq!(process.poll_stop_status(), ProcessStopStatus::StillRunning);
            let stopped = process.poll_stop_status();
            prop_assert_eq!(stopped.termination().map(ConfirmedTermination::basis),
                Some(TerminationProofBasis::LeaderReapedGroupAbsent));
            prop_assert_eq!(stopped.into_output(), Some(ProcessOutput::new(exit, "", "")));
        }

        #[test]
        fn managed_lifecycle_state_machine_enforces_all_reap_drain_and_abort_invariants(
            exit_raw in 0u8..=3,
        ) {
            let exit = ProcessExit::Exited(ExitCode::new(exit_raw));
            let clock = Arc::new(ManualClock::new());

            // 1. execute_group_kill: Signaled, NoSuchProcessGroup, PermissionDenied (zombies true/false/err), Err!
            {
                let (mut child, inner) = ScriptedManagedChild::new();
                {
                    let mut g = inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    g.kill_group.push_back(Ok(GroupKillOutcome::Signaled));
                    g.kill_group.push_back(Ok(GroupKillOutcome::NoSuchProcessGroup));
                    g.kill_group.push_back(Ok(GroupKillOutcome::PermissionDenied));
                    g.only_zombies.push_back(Ok(true));
                    g.kill_group.push_back(Ok(GroupKillOutcome::PermissionDenied));
                    g.only_zombies.push_back(Ok(false));
                    g.kill_group.push_back(Err(io::Error::other("kg-err")));
                }
                prop_assert!(execute_group_kill(&mut child).is_ok());
                prop_assert!(execute_group_kill(&mut child).is_ok());
                prop_assert!(execute_group_kill(&mut child).is_ok());
                prop_assert!(execute_group_kill(&mut child).is_err());
                prop_assert!(execute_group_kill(&mut child).is_err());
            }

            // 2. ActiveChild::poll_leader_exit + terminate across all ChildReapState transitions!
            {
                let (child, inner) = ScriptedManagedChild::new();
                {
                    let mut g = inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    g.poll_leader.push_back(Err(io::Error::other("pl")));
                    g.poll_leader.push_back(Ok(LeaderPollStatus::Running));
                    g.poll_leader.push_back(Ok(LeaderPollStatus::Reaped(exit)));
                }
                let mut ac = ActiveChild::running(child);
                prop_assert!(ac.poll_leader_exit(&clock).is_err());
                prop_assert_eq!(ac.poll_leader_exit(&clock).ok(), Some(None));
                prop_assert!(ac.poll_leader_exit(&clock).ok().flatten().is_some());
                // Subsequent poll on already-reaped state returns cached exited_at!
                prop_assert!(ac.poll_leader_exit(&clock).ok().flatten().is_some());

                // GroupKillSentUnreaped -> Reaped!
                let (child2, inner2) = ScriptedManagedChild::new();
                inner2.lock().unwrap_or_else(std::sync::PoisonError::into_inner).poll_leader.push_back(Ok(LeaderPollStatus::Reaped(exit)));
                let mut ac2 = ActiveChild::running(child2);
                ac2.reap_state = ChildReapState::GroupKillSentUnreaped;
                prop_assert!(ac2.poll_leader_exit(&clock).ok().flatten().is_some());
                prop_assert_eq!(ac2.reap_state, ChildReapState::LeaderReapedAfterGroupKill(exit));

                // terminate from FullyReaped: finalize Ok and Err!
                let (child3, inner3) = ScriptedManagedChild::new();
                {
                    let mut g = inner3.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    g.finalize.push_back(Ok(()));
                    g.finalize.push_back(Err(io::Error::other("fin")));
                }
                let mut ac3 = ActiveChild::running(child3);
                ac3.reap_state = ChildReapState::FullyReaped(exit);
                let mut mp3 = ManagedProcess {
                    lifecycle: ManagedLifecycle::Active(ac3),
                    streams: StreamSlots::empty(),
                    clock: Arc::clone(&clock),
                    deadline: MonotonicInstant::from_millis(1_000),
                    timeout: CliTimeoutSecs::const_new::<5>(),
                    post_exit_grace_ms: 50,
                    leader_probe_interval_ms: 10,
                    last_leader_probe: None,
                };
                prop_assert!(mp3.abort().is_ok());
                let (child3b, inner3b) = ScriptedManagedChild::new();
                inner3b.lock().unwrap_or_else(std::sync::PoisonError::into_inner).finalize.push_back(Err(io::Error::other("fin")));
                let mut ac3b = ActiveChild::running(child3b);
                ac3b.reap_state = ChildReapState::FullyReaped(exit);
                let mut mp3b = make_managed(ScriptedManagedChild::new().0, Arc::clone(&clock), 1_000, StreamSlots::empty());
                mp3b.lifecycle = ManagedLifecycle::Active(ac3b);
                prop_assert!(mp3b.abort().is_err());
            }

            // 3. reap_after_group_kill (via kill_and_reap & ManagedProcess::abort) across all branches:
            //    LeaderReapedUnkilled -> LeaderReapedAfterGroupKill (LiveMembersRemain + pause_reap_attempt yield/sleep -> RestrictedVisibility -> LeaderReapedAwaitingGroup -> probe_absent false/true/err, probe_stopped err, finalize err);
            //    GroupKillSentUnreaped (LiveMembersRemain, RestrictedVisibility -> try_wait None/Some/Err, NoLiveMembers -> try_wait None/Some/Err/exhausted, group_confirmed=false exhausted)!
            {
                // GroupKillSentUnreaped: 5 LiveMembersRemain (hits both yield and sleep in pause_reap_attempt!), then RestrictedVisibility + try_wait None + Some, then probe_absent false + true!
                let (mut ch, inner) = ScriptedManagedChild::new();
                {
                    let mut g = inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    for _ in 0..5 {
                        g.probe_stopped.push_back(Ok(GroupProbeStatus::LiveMembersRemain));
                    }
                    g.probe_stopped.push_back(Ok(GroupProbeStatus::RestrictedVisibility));
                    g.try_wait.push_back(Ok(None));
                    g.probe_stopped.push_back(Ok(GroupProbeStatus::RestrictedVisibility));
                    g.try_wait.push_back(Ok(Some(exit)));
                    g.probe_absent.push_back(Ok(false));
                    g.probe_absent.push_back(Ok(true));
                }
                prop_assert!(kill_and_reap(&mut ch, &clock).is_ok());

                // RestrictedVisibility -> try_wait Err; probe_stopped Err; probe_absent Err; finalize Err on absent & on normal;
                // NoLiveMembers -> try_wait None then Err; NoLiveMembers -> try_wait None x 50 (reap window exhausted);
                // LiveMembersRemain x 50 (group_confirmed=false exhausted)!
                for case_idx in 0u8..8 {
                    let (mut ch_c, inner_c) = ScriptedManagedChild::new();
                    {
                        let mut g = inner_c.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                        match case_idx {
                            0 => {
                                g.probe_stopped.push_back(Ok(GroupProbeStatus::RestrictedVisibility));
                                g.try_wait.push_back(Err(io::Error::other("tw")));
                            }
                            1 => {
                                g.probe_stopped.push_back(Err(io::Error::other("ps")));
                            }
                            2 => {
                                g.probe_stopped.push_back(Ok(GroupProbeStatus::RestrictedVisibility));
                                g.try_wait.push_back(Ok(Some(exit)));
                                g.probe_absent.push_back(Err(io::Error::other("pa")));
                            }
                            3 => {
                                g.probe_stopped.push_back(Ok(GroupProbeStatus::RestrictedVisibility));
                                g.try_wait.push_back(Ok(Some(exit)));
                                g.probe_absent.push_back(Ok(true));
                                g.finalize.push_back(Err(io::Error::other("fin")));
                            }
                            4 => {
                                g.probe_stopped.push_back(Ok(GroupProbeStatus::NoLiveMembers));
                                g.try_wait.push_back(Ok(None));
                                g.try_wait.push_back(Err(io::Error::other("tw2")));
                            }
                            5 => {
                                g.probe_stopped.push_back(Ok(GroupProbeStatus::NoLiveMembers));
                                g.try_wait.push_back(Ok(Some(exit)));
                                g.finalize.push_back(Err(io::Error::other("fin2")));
                            }
                            6 => {
                                g.probe_stopped.push_back(Ok(GroupProbeStatus::NoLiveMembers));
                                for _ in 0..=BOUNDED_REAP_ATTEMPTS {
                                    g.try_wait.push_back(Ok(None));
                                }
                            }
                            _ => {
                                for _ in 0..=BOUNDED_REAP_ATTEMPTS {
                                    g.probe_stopped.push_back(Ok(GroupProbeStatus::LiveMembersRemain));
                                }
                            }
                        }
                    }
                    prop_assert!(kill_and_reap(&mut ch_c, &clock).is_err());
                }

                // LeaderReapedUnkilled -> LeaderReapedAfterGroupKill paths (NoLiveMembers ok & fin err, LiveMembersRemain -> RestrictedVisibility -> absent true, probe_stopped err, kill_group err) + LeaderReapedAwaitingGroup!
                for case_idx in 0u8..6 {
                    let (ch_l, inner_l) = ScriptedManagedChild::new();
                    {
                        let mut g = inner_l.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                        match case_idx {
                            0 => {
                                g.probe_stopped.push_back(Ok(GroupProbeStatus::NoLiveMembers));
                            }
                            1 => {
                                g.probe_stopped.push_back(Ok(GroupProbeStatus::NoLiveMembers));
                                g.finalize.push_back(Err(io::Error::other("fin")));
                            }
                            2 => {
                                g.probe_stopped.push_back(Ok(GroupProbeStatus::LiveMembersRemain));
                                g.probe_stopped.push_back(Ok(GroupProbeStatus::RestrictedVisibility));
                                g.probe_absent.push_back(Ok(true));
                            }
                            3 => {
                                g.probe_stopped.push_back(Err(io::Error::other("ps")));
                            }
                            4 => {
                                g.kill_group.push_back(Err(io::Error::other("kg-l")));
                            }
                            _ => {
                                g.probe_absent.push_back(Ok(true));
                            }
                        }
                    }
                    let mut mp = make_managed(ch_l, Arc::clone(&clock), 1_000, StreamSlots::empty());
                    if let ManagedLifecycle::Active(a) = &mut mp.lifecycle {
                        a.reap_state = if case_idx == 5 {
                            ChildReapState::LeaderReapedAwaitingGroup(exit)
                        } else {
                            ChildReapState::LeaderReapedUnkilled(exit)
                        };
                    }
                    let res = mp.abort();
                    if case_idx == 0 || case_idx == 2 || case_idx == 5 {
                        prop_assert!(res.is_ok());
                        // Calling abort() and start_streams() when already Confirmed covers non-Active arms!
                        prop_assert!(mp.abort().is_ok());
                        prop_assert!(mp.start_streams(|_, _| Ok(())).is_ok());
                    } else {
                        prop_assert!(res.is_err());
                    }
                }
                // probe_reaped_leader_stop with RestrictedVisibility + can_reap_restricted=true returning Ok(true) and Err directly!
                for direct_abs in [Ok(true), Err(io::Error::other("pa-dir"))] {
                    let (ch_da, inner_da) = ScriptedManagedChild::new();
                    {
                        let mut g = inner_da.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                        g.probe_stopped.push_back(Ok(GroupProbeStatus::RestrictedVisibility));
                        g.probe_absent.push_back(direct_abs);
                    }
                    let mut mp_da = make_managed(ch_da, Arc::clone(&clock), 1_000, StreamSlots::empty());
                    if let ManagedLifecycle::Active(a) = &mut mp_da.lifecycle {
                        a.reap_state = ChildReapState::LeaderReapedAfterGroupKill(exit);
                    }
                    drop(mp_da.poll_stop_status());
                }
            }

            // 4. poll_stop_status & poll_stop_status_after_kill_exhaustion across ALL 6 ChildReapState variants!
            {
                // Unified ManagedChildPort::session_escape_status across BOTH ContainmentTiers on ScriptedManagedChild!
                let (ch_tier, inner_tier) = ScriptedManagedChild::new();
                prop_assert_eq!(ch_tier.session_escape_status(), SessionEscapeStatus::UnverifiedProcessGroupOnly);
                inner_tier.lock().unwrap_or_else(std::sync::PoisonError::into_inner).tier = ContainmentTier::FullContainment;
                prop_assert_eq!(ch_tier.session_escape_status(), SessionEscapeStatus::Contained);

                // Unified start_streams closure across Active+Ok, Active+Err, and Confirmed+Ok!
                let (ch_ss, inner_ss) = ScriptedManagedChild::new();
                {
                    let mut g = inner_ss.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    g.finalize.push_back(Ok(()));
                    g.finalize.push_back(Err(io::Error::other("ss-err")));
                }
                let mut mp_ss = make_managed(ch_ss, Arc::clone(&clock), 1_000, StreamSlots::empty());
                prop_assert!(mp_ss.start_streams(unified_start_streams).is_ok());
                prop_assert!(mp_ss.start_streams(unified_start_streams).is_err());
                prop_assert!(mp_ss.abort().is_ok());
                prop_assert!(mp_ss.start_streams(unified_start_streams).is_ok());

                // LeaderReapedAwaitingGroup -> probe_reaped_group_absent Ok(false) (StillRunning)!
                let (ch_aw, inner_aw) = ScriptedManagedChild::new();
                inner_aw.lock().unwrap_or_else(std::sync::PoisonError::into_inner).probe_absent.push_back(Ok(false));
                let mut mp_aw = make_managed(ch_aw, Arc::clone(&clock), 1_000, StreamSlots::empty());
                if let ManagedLifecycle::Active(a) = &mut mp_aw.lifecycle {
                    a.reap_state = ChildReapState::LeaderReapedAwaitingGroup(exit);
                }
                prop_assert_eq!(mp_aw.poll_stop_status(), ProcessStopStatus::StillRunning);

                // FullyReaped -> finalize Ok and Err
                let (ch, inner) = ScriptedManagedChild::new();
                inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner).finalize.push_back(Err(io::Error::other("f")));
                let mut mp = make_managed(ch, Arc::clone(&clock), 1_000, StreamSlots::empty());
                if let ManagedLifecycle::Active(a) = &mut mp.lifecycle {
                    a.reap_state = ChildReapState::FullyReaped(exit);
                    a.exited_at = Some(clock.now());
                }
                prop_assert_eq!(mp.poll_stop_status(), ProcessStopStatus::Inconclusive);
                prop_assert!(mp.poll_stop_status().is_confirmed());

                // LeaderReapedUnkilled + kill_refused=true -> RestrictedVisibility (allow_reap=false -> Inconclusive; after_kill_exhaustion -> probe_absent false/err/fin-err/true)!
                let (ch2, inner2) = ScriptedManagedChild::new();
                {
                    let mut g = inner2.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    g.probe_stopped.push_back(Ok(GroupProbeStatus::LiveMembersRemain));
                    g.probe_stopped.push_back(Ok(GroupProbeStatus::RestrictedVisibility));
                    g.probe_stopped.push_back(Ok(GroupProbeStatus::RestrictedVisibility));
                    g.probe_absent.push_back(Ok(false));
                    g.probe_absent.push_back(Err(io::Error::other("pa")));
                    g.probe_absent.push_back(Ok(true));
                    g.finalize.push_back(Err(io::Error::other("fin")));
                    g.probe_absent.push_back(Ok(true));
                }
                let mut mp2 = make_managed(ch2, Arc::clone(&clock), 1_000, StreamSlots::empty());
                if let ManagedLifecycle::Active(a) = &mut mp2.lifecycle {
                    a.reap_state = ChildReapState::LeaderReapedUnkilled(exit);
                    a.kill_refused = true;
                }
                prop_assert_eq!(mp2.poll_stop_status(), ProcessStopStatus::StillRunning);
                prop_assert_eq!(mp2.poll_stop_status(), ProcessStopStatus::Inconclusive);
                prop_assert_eq!(mp2.poll_stop_status_after_kill_exhaustion(), ProcessStopStatus::StillRunning);
                prop_assert_eq!(mp2.poll_stop_status(), ProcessStopStatus::Inconclusive);
                prop_assert_eq!(mp2.poll_stop_status(), ProcessStopStatus::Inconclusive);
                prop_assert!(mp2.poll_stop_status().is_confirmed());

                // LeaderReapedAfterGroupKill -> NoLiveMembers
                let (ch3, _) = ScriptedManagedChild::new();
                let mut mp3 = make_managed(ch3, Arc::clone(&clock), 1_000, StreamSlots::empty());
                if let ManagedLifecycle::Active(a) = &mut mp3.lifecycle {
                    a.reap_state = ChildReapState::LeaderReapedAfterGroupKill(exit);
                }
                prop_assert!(mp3.poll_stop_status().is_confirmed());

                // Unreaped & GroupKillSentUnreaped: poll_leader Running, Err, Reaped, ExitedUnreaped (LiveMembersRemain, RestrictedVisibility not-allowed & allowed -> try_wait None/Err/Some -> absent false/err/true, NoLiveMembers -> try_wait None/Err/Some)!
                let (ch4, inner4) = ScriptedManagedChild::new();
                {
                    let mut g = inner4.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    g.poll_leader.push_back(Ok(LeaderPollStatus::Running));
                    g.poll_leader.push_back(Err(io::Error::other("pl")));
                    g.poll_leader.push_back(Ok(LeaderPollStatus::ExitedUnreaped));
                    g.probe_stopped.push_back(Ok(GroupProbeStatus::LiveMembersRemain));
                    g.poll_leader.push_back(Ok(LeaderPollStatus::ExitedUnreaped));
                    g.probe_stopped.push_back(Ok(GroupProbeStatus::RestrictedVisibility));
                    g.poll_leader.push_back(Ok(LeaderPollStatus::ExitedUnreaped));
                    g.probe_stopped.push_back(Ok(GroupProbeStatus::NoLiveMembers));
                    g.try_wait.push_back(Ok(None));
                    g.poll_leader.push_back(Ok(LeaderPollStatus::ExitedUnreaped));
                    g.probe_stopped.push_back(Ok(GroupProbeStatus::NoLiveMembers));
                    g.try_wait.push_back(Err(io::Error::other("tw")));
                    g.poll_leader.push_back(Ok(LeaderPollStatus::ExitedUnreaped));
                    g.probe_stopped.push_back(Ok(GroupProbeStatus::NoLiveMembers));
                    g.try_wait.push_back(Ok(Some(exit)));
                }
                let mut mp4 = make_managed(ch4, Arc::clone(&clock), 1_000, StreamSlots::empty());
                prop_assert_eq!(mp4.poll_stop_status(), ProcessStopStatus::StillRunning);
                prop_assert_eq!(mp4.poll_stop_status(), ProcessStopStatus::Inconclusive);
                prop_assert_eq!(mp4.poll_stop_status(), ProcessStopStatus::StillRunning);
                prop_assert_eq!(mp4.poll_stop_status(), ProcessStopStatus::Inconclusive);
                prop_assert_eq!(mp4.poll_stop_status(), ProcessStopStatus::StillRunning);
                prop_assert_eq!(mp4.poll_stop_status(), ProcessStopStatus::Inconclusive);
                prop_assert!(mp4.poll_stop_status().is_confirmed());

                // GroupKillSentUnreaped + ExitedUnreaped + RestrictedVisibility (try_wait None, Err, Some -> absent false/err/true)!
                let (ch5, inner5) = ScriptedManagedChild::new();
                {
                    let mut g = inner5.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    g.poll_leader.push_back(Ok(LeaderPollStatus::ExitedUnreaped));
                    g.probe_stopped.push_back(Ok(GroupProbeStatus::RestrictedVisibility));
                    g.try_wait.push_back(Ok(None));
                    g.poll_leader.push_back(Ok(LeaderPollStatus::ExitedUnreaped));
                    g.probe_stopped.push_back(Ok(GroupProbeStatus::RestrictedVisibility));
                    g.try_wait.push_back(Err(io::Error::other("tw")));
                    g.poll_leader.push_back(Ok(LeaderPollStatus::ExitedUnreaped));
                    g.probe_stopped.push_back(Ok(GroupProbeStatus::RestrictedVisibility));
                    g.try_wait.push_back(Ok(Some(exit)));
                    g.probe_absent.push_back(Ok(false));
                }
                let mut mp5 = make_managed(ch5, Arc::clone(&clock), 1_000, StreamSlots::empty());
                if let ManagedLifecycle::Active(a) = &mut mp5.lifecycle {
                    a.reap_state = ChildReapState::GroupKillSentUnreaped;
                }
                prop_assert_eq!(mp5.poll_stop_status(), ProcessStopStatus::StillRunning);
                prop_assert_eq!(mp5.poll_stop_status(), ProcessStopStatus::Inconclusive);
                prop_assert_eq!(mp5.poll_stop_status(), ProcessStopStatus::StillRunning);

                // GroupKillSentUnreaped + ExitedUnreaped + RestrictedVisibility -> absent Err & absent true directly!
                for abs_res in [Err(io::Error::other("pa")), Ok(true)] {
                    let (ch5b, inner5b) = ScriptedManagedChild::new();
                    {
                        let mut g = inner5b.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                        g.poll_leader.push_back(Ok(LeaderPollStatus::ExitedUnreaped));
                        g.probe_stopped.push_back(Ok(GroupProbeStatus::RestrictedVisibility));
                        g.try_wait.push_back(Ok(Some(exit)));
                        g.probe_absent.push_back(abs_res);
                    }
                    let mut mp5b = make_managed(ch5b, Arc::clone(&clock), 1_000, StreamSlots::empty());
                    if let ManagedLifecycle::Active(a) = &mut mp5b.lifecycle {
                        a.reap_state = ChildReapState::GroupKillSentUnreaped;
                    }
                    drop(mp5b.poll_stop_status());
                }

                // Unreaped -> poll_leader returns Reaped(exit)!
                let (ch6, inner6) = ScriptedManagedChild::new();
                inner6.lock().unwrap_or_else(std::sync::PoisonError::into_inner).poll_leader.push_back(Ok(LeaderPollStatus::Reaped(exit)));
                let mut mp6 = make_managed(ch6, Arc::clone(&clock), 1_000, StreamSlots::empty());
                prop_assert!(mp6.poll_stop_status().is_confirmed());
            }

            // 5. ManagedProcess::kill + Draining + drain() + try_wait() across all branches!
            {
                let dclock = Arc::new(ManualClock::new());
                // kill when leader exited by itself + pending stdout -> Draining -> kill returns Err, poll_stop_status returns Inconclusive while draining, then EOF -> ConfirmedWithOutput!
                let (ch, inner) = ScriptedManagedChild::new();
                inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner).poll_leader.push_back(Ok(LeaderPollStatus::ExitedUnreaped));
                let (otx, orx) = mpsc::channel();
                let mut slots = StreamSlots::empty();
                slots.stdout = Some(OutputStreamSlot::watched(orx, LeaderExit::default()));
                let mut mp = make_managed(ch, Arc::clone(&dclock), 1_000, slots);
                prop_assert!(mp.kill().is_err());
                prop_assert_eq!(mp.try_wait().ok(), Some(None));
                prop_assert_eq!(mp.poll_stop_status(), ProcessStopStatus::Inconclusive);
                drop(otx.send(StreamChunk::Data(b"hi".to_vec())));
                drop(otx.send(StreamChunk::Eof));
                prop_assert!(matches!(mp.poll_stop_status(), ProcessStopStatus::ConfirmedWithOutput { .. }), "drain yields ConfirmedWithOutput");
                // Subsequent try_wait after output taken -> already completed error!
                prop_assert!(mp.try_wait().is_err());

                // drain() hits deadline -> TimedOut stored for try_wait, poll_stop_status returns ConfirmedStopped!
                let (ch_d, inner_d) = ScriptedManagedChild::new();
                inner_d.lock().unwrap_or_else(std::sync::PoisonError::into_inner).poll_leader.push_back(Ok(LeaderPollStatus::ExitedUnreaped));
                let (_otx_d, orx_d) = mpsc::channel();
                let mut slots_d = StreamSlots::empty();
                slots_d.stdout = Some(OutputStreamSlot::pending(orx_d));
                let mut mp_d = make_managed(ch_d, Arc::clone(&dclock), 100, slots_d);
                prop_assert!(mp_d.kill().is_err());
                let _ = dclock.advance(core::time::Duration::from_millis(200));
                prop_assert!(matches!(mp_d.poll_stop_status(), ProcessStopStatus::ConfirmedStopped(_)), "drain timeout stores error for try_wait");
                prop_assert!(matches!(mp_d.try_wait(), Err(ProcessError::TimedOut { .. })), "try_wait surfaces drain timeout");

                // drain() after post_exit_grace_ms with whole answer (LeaderOutputRead) vs without whole answer vs stream error!
                for drain_mode in 0u8..3 {
                    let c_m = Arc::new(ManualClock::new());
                    let (ch_m, inner_m) = ScriptedManagedChild::new();
                    inner_m.lock().unwrap_or_else(std::sync::PoisonError::into_inner).poll_leader.push_back(Ok(LeaderPollStatus::ExitedUnreaped));
                    let (tx_m, rx_m) = mpsc::channel();
                    let mut sl_m = StreamSlots::empty();
                    sl_m.stdout = Some(OutputStreamSlot::pending(rx_m));
                    let mut mp_m = make_managed(ch_m, Arc::clone(&c_m), 1_000, sl_m);
                    prop_assert!(mp_m.kill().is_err());
                    match drain_mode {
                        0 => {
                            drop(tx_m.send(StreamChunk::LeaderOutputRead(crate::runner::output_reader::LeaderOutputRead::scripted())));
                            let _ = c_m.advance(core::time::Duration::from_millis(100));
                            prop_assert!(mp_m.try_wait().ok().flatten().is_some());
                        }
                        1 => {
                            let _ = c_m.advance(core::time::Duration::from_millis(100));
                            prop_assert!(mp_m.try_wait().is_err());
                        }
                        _ => {
                            drop(tx_m.send(StreamChunk::Err(io::Error::other("stream-boom"))));
                            let _ = c_m.advance(core::time::Duration::from_millis(100));
                            prop_assert!(mp_m.try_wait().is_err());
                        }
                    }
                }

                // kill when leader still running -> leave_active discards output -> ConfirmedStopped!
                let (ch_r, inner_r) = ScriptedManagedChild::new();
                inner_r.lock().unwrap_or_else(std::sync::PoisonError::into_inner).poll_leader.push_back(Ok(LeaderPollStatus::Running));
                let mut mp_r = make_managed(ch_r, Arc::clone(&dclock), 1_000, StreamSlots::empty());
                prop_assert!(mp_r.kill().is_ok());

                // kill when terminate fails after leader reaped (exercises inspect_err note_reaped_exit = true)
                // AND when terminate fails before leader reaped (note_reaped_exit = false) + kill when already Confirmed + kill when leader_end != Unknown!
                let (ch_tf, inner_tf) = ScriptedManagedChild::new();
                {
                    let mut g = inner_tf.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    g.poll_leader.push_back(Ok(LeaderPollStatus::Running));
                    g.probe_stopped.push_back(Ok(GroupProbeStatus::RestrictedVisibility));
                    g.try_wait.push_back(Ok(Some(exit)));
                    g.probe_absent.push_back(Err(io::Error::other("pa")));
                }
                let mut mp_tf = make_managed(ch_tf, Arc::clone(&dclock), 1_000, StreamSlots::empty());
                prop_assert!(mp_tf.kill().is_err());
                // Second kill sees leader_end == Signalled (skips Unknown poll) and fails before reaping!
                let (ch_tf2, inner_tf2) = ScriptedManagedChild::new();
                inner_tf2.lock().unwrap_or_else(std::sync::PoisonError::into_inner).kill_group.push_back(Err(io::Error::other("kg")));
                let mut mp_tf2 = make_managed(ch_tf2, Arc::clone(&dclock), 1_000, StreamSlots::empty());
                if let ManagedLifecycle::Active(a) = &mut mp_tf2.lifecycle {
                    a.leader_end = crate::runner::lifecycle::LeaderEnd::Signalled;
                }
                prop_assert!(mp_tf2.kill().is_err());

                // Post-exit group stop confirmation on ScriptedManagedChild:
                // ContinueWaiting -> Confirmed, Exhausted -> ConfirmedStopped (never ConfirmedWithOutput),
                // LeaderNotReaped -> IoFailed, and Failed kill -> IoFailed.
                let (ch_slow, inner_slow) = ScriptedManagedChild::new();
                {
                    let mut g = inner_slow.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    g.poll_leader.push_back(Ok(LeaderPollStatus::ExitedUnreaped));
                    for _ in 0..BOUNDED_REAP_ATTEMPTS {
                        g.probe_stopped.push_back(Ok(GroupProbeStatus::LiveMembersRemain));
                    }
                    g.probe_stopped.push_back(Ok(GroupProbeStatus::NoLiveMembers));
                    g.try_wait.push_back(Ok(Some(exit)));
                }
                let mut mp_slow = make_managed(ch_slow, Arc::clone(&dclock), 60_000, StreamSlots::empty());
                prop_assert_eq!(mp_slow.try_wait(), Ok(None));
                prop_assert!(mp_slow.is_awaiting_post_exit_confirmation());
                prop_assert!(matches!(mp_slow.try_wait(), Ok(Some(_))));

                let (ch_exh, inner_exh) = ScriptedManagedChild::new();
                {
                    let mut g = inner_exh.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    g.poll_leader.push_back(Ok(LeaderPollStatus::ExitedUnreaped));
                    for _ in 0..BOUNDED_REAP_ATTEMPTS * 17 {
                        g.probe_stopped.push_back(Ok(GroupProbeStatus::LiveMembersRemain));
                    }
                    g.poll_leader.push_back(Ok(LeaderPollStatus::ExitedUnreaped));
                    g.probe_stopped.push_back(Ok(GroupProbeStatus::NoLiveMembers));
                    g.try_wait.push_back(Ok(Some(exit)));
                }
                let mut mp_exh = make_managed(ch_exh, Arc::clone(&dclock), 600_000, StreamSlots::empty());
                for _ in 0..16 {
                    prop_assert_eq!(mp_exh.try_wait(), Ok(None));
                }
                prop_assert!(matches!(mp_exh.try_wait(), Err(ProcessError::UnconfirmedTermination(_))));
                prop_assert!(!mp_exh.is_awaiting_post_exit_confirmation());
                prop_assert!(matches!(mp_exh.poll_stop_status(), ProcessStopStatus::ConfirmedStopped(_)));

                let (ch_unreaped, inner_unreaped) = ScriptedManagedChild::new();
                {
                    let mut g = inner_unreaped.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    g.poll_leader.push_back(Ok(LeaderPollStatus::ExitedUnreaped));
                    g.probe_stopped.push_back(Ok(GroupProbeStatus::NoLiveMembers));
                    for _ in 0..BOUNDED_REAP_ATTEMPTS {
                        g.try_wait.push_back(Ok(None));
                    }
                }
                let mut mp_unreaped = make_managed(ch_unreaped, Arc::clone(&dclock), 60_000, StreamSlots::empty());
                prop_assert!(matches!(mp_unreaped.try_wait(), Err(ProcessError::IoFailed(_))));

                let (ch_fail, inner_fail) = ScriptedManagedChild::new();
                {
                    let mut g = inner_fail.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    g.poll_leader.push_back(Ok(LeaderPollStatus::ExitedUnreaped));
                    g.kill_group.push_back(Err(io::Error::new(io::ErrorKind::PermissionDenied, "refused")));
                }
                let mut mp_fail = make_managed(ch_fail, Arc::clone(&dclock), 60_000, StreamSlots::empty());
                prop_assert!(matches!(mp_fail.try_wait(), Err(ProcessError::IoFailed(_))));
                prop_assert!(mp_r.kill().is_ok()); // already Confirmed

                // drain() after `until` with watched stdout where answer_may_still_be_whole() == true!
                let c_w = Arc::new(ManualClock::new());
                let (ch_w, inner_w) = ScriptedManagedChild::new();
                inner_w.lock().unwrap_or_else(std::sync::PoisonError::into_inner).poll_leader.push_back(Ok(LeaderPollStatus::ExitedUnreaped));
                let (_wtx_d, wrx_d) = mpsc::channel();
                let mut wsl_d = StreamSlots::empty();
                wsl_d.stdout = Some(OutputStreamSlot::watched(wrx_d, LeaderExit::default()));
                let mut mp_wd = make_managed(ch_w, Arc::clone(&c_w), 1_000, wsl_d);
                prop_assert!(mp_wd.kill().is_err());
                let _ = c_w.advance(core::time::Duration::from_millis(100)); // past post_exit_grace_ms=50, before deadline=1000
                prop_assert_eq!(mp_wd.try_wait().ok(), Some(None)); // answer_may_still_be_whole() keeps Draining!
            }

            // 6. ManagedProcess::try_wait edge branches: deadline hit before/after probe/after terminate,
            //    stream error with abort Ok & abort Err, leader probe interval skip, poll_leader_exit Err,
            //    post-exit stream error, post-exit grace wait, unresolved stdin after drain, incomplete stdout!
            {
                // Stream error + abort Ok and abort Err!
                for abort_fails in [false, true] {
                    let (ch, inner) = ScriptedManagedChild::new();
                    if abort_fails {
                        inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner).kill_group.push_back(Err(io::Error::other("kg")));
                    }
                    let mut sl = StreamSlots::empty();
                    sl.stdout = Some(OutputStreamSlot::ready_err("boom".to_owned()));
                    let mut mp = make_managed(ch, Arc::clone(&clock), 1_000, sl);
                    prop_assert!(mp.try_wait().is_err());
                }

                // Leader probe interval skip + deadline hit after poll_leader_exit returns None + deadline hit when already past deadline!
                let c_tw = Arc::new(ManualClock::new());
                let (ch, inner) = ScriptedManagedChild::new();
                {
                    let c_cb = Arc::clone(&c_tw);
                    let mut g = inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    g.poll_leader.push_back(Ok(LeaderPollStatus::Running));
                    g.poll_leader.push_back(Err(io::Error::other("pl-err")));
                    g.poll_leader.push_back(Ok(LeaderPollStatus::Running));
                    let mut n = 0usize;
                    g.on_poll_leader = Some(Box::new(move || {
                        n += 1;
                        if n == 3 {
                            let _ = c_cb.advance(core::time::Duration::from_millis(200));
                        }
                    }));
                }
                let (_tx, rx) = mpsc::channel();
                let mut sl = StreamSlots::empty();
                sl.stdout = Some(OutputStreamSlot::pending(rx));
                let mut mp = make_managed(ch, Arc::clone(&c_tw), 100, sl);
                prop_assert_eq!(mp.try_wait().ok(), Some(None)); // probes (n=1), sets last_leader_probe
                prop_assert_eq!(mp.try_wait().ok(), Some(None)); // skips probe (< leader_probe_interval_ms)
                let _ = c_tw.advance(core::time::Duration::from_millis(20));
                prop_assert!(mp.try_wait().is_err()); // probes (n=2) -> Err
                let _ = c_tw.advance(core::time::Duration::from_millis(20));
                prop_assert!(matches!(mp.try_wait(), Err(ProcessError::TimedOut { .. })), "deadline reached during poll");

                // Pre-poll deadline hit (top of try_wait) with abort Ok AND abort Err (abort_on_timeout Err arm)!
                for abort_err in [false, true] {
                    let c_top = Arc::new(ManualClock::new());
                    let _ = c_top.advance(core::time::Duration::from_millis(200));
                    let (ch_top, inner_top) = ScriptedManagedChild::new();
                    if abort_err {
                        inner_top.lock().unwrap_or_else(std::sync::PoisonError::into_inner).kill_group.push_back(Err(io::Error::other("kg-to")));
                    }
                    let mut mp_top = make_managed(ch_top, Arc::clone(&c_top), 100, StreamSlots::empty());
                    prop_assert!(mp_top.try_wait().is_err());
                }

                // try_wait: !stream_status.all_ready() -> leader exits -> second poll_all Ok -> watched stdout answer_may_still_be_whole() past wait_ends_at + terminate Err!
                {
                    let c_s2 = Arc::new(ManualClock::new());
                    let (ch_s2, inner_s2) = ScriptedManagedChild::new();
                    inner_s2.lock().unwrap_or_else(std::sync::PoisonError::into_inner).poll_leader.push_back(Ok(LeaderPollStatus::ExitedUnreaped));
                    let (_stx2, srx2) = mpsc::channel();
                    let mut sl_s2 = StreamSlots::empty();
                    sl_s2.stdout = Some(OutputStreamSlot::watched(srx2, LeaderExit::default()));
                    let mut mp_s2 = make_managed(ch_s2, Arc::clone(&c_s2), 1_000, sl_s2);
                    prop_assert_eq!(mp_s2.try_wait().ok(), Some(None)); // second poll_all Ok + within grace
                    let _ = c_s2.advance(core::time::Duration::from_millis(100)); // past grace, answer_may_still_be_whole() == true!
                    prop_assert_eq!(mp_s2.try_wait().ok(), Some(None));

                    let (ch_te, inner_te) = ScriptedManagedChild::new();
                    {
                        let mut g = inner_te.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                        g.poll_leader.push_back(Ok(LeaderPollStatus::ExitedUnreaped));
                        g.kill_group.push_back(Err(io::Error::other("term-err")));
                    }
                    let mut mp_te = make_managed(ch_te, Arc::clone(&c_s2), 2_000, StreamSlots::empty());
                    prop_assert!(mp_te.try_wait().is_err());
                }

                // Post-exit stream error + deadline reached after exited_at + deadline reached after terminate + unresolved stdin + incomplete stdout!
                for post_case in 0u8..5 {
                    let c_p = Arc::new(ManualClock::new());
                    let (ch_p, inner_p) = ScriptedManagedChild::new();
                    let mut sl_p = StreamSlots::empty();
                    match post_case {
                        0 => {
                            // Stream becomes Err on second poll_all right after leader exits!
                            let (tx_p, rx_p) = mpsc::channel();
                            sl_p.stdout = Some(OutputStreamSlot::pending(rx_p));
                            let mut g = inner_p.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                            g.poll_leader.push_back(Ok(LeaderPollStatus::ExitedUnreaped));
                            g.on_poll_leader = Some(Box::new(move || {
                                drop(tx_p.send(StreamChunk::Err(io::Error::other("post-exit-stream-err"))));
                            }));
                        }
                        1 => {
                            // Deadline reached right when leader exits!
                            let c_cb = Arc::clone(&c_p);
                            let mut g = inner_p.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                            g.poll_leader.push_back(Ok(LeaderPollStatus::ExitedUnreaped));
                            g.on_poll_leader = Some(Box::new(move || { let _ = c_cb.advance(core::time::Duration::from_millis(200)); }));
                        }
                        2 => {
                            // Deadline reached during terminate!
                            let c_cb = Arc::clone(&c_p);
                            let mut g = inner_p.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                            g.poll_leader.push_back(Ok(LeaderPollStatus::ExitedUnreaped));
                            g.on_try_wait = Some(Box::new(move || { let _ = c_cb.advance(core::time::Duration::from_millis(200)); }));
                        }
                        3 => {
                            // Unresolved stdin after post-exit grace!
                            let (_stx, srx) = mpsc::channel::<io::Result<()>>();
                            sl_p.stdin = Some(ChildStdinStream::pending(srx).into_slot());
                            let mut mp_p = make_managed(ch_p, Arc::clone(&c_p), 500, sl_p);
                            if let ManagedLifecycle::Active(a) = &mut mp_p.lifecycle {
                                a.exited_at = Some(MonotonicInstant::ZERO);
                            }
                            prop_assert_eq!(mp_p.try_wait().ok(), Some(None)); // within grace
                            let _ = c_p.advance(core::time::Duration::from_millis(100));
                            prop_assert!(mp_p.try_wait().is_err()); // unresolved stdin error!
                            continue;
                        }
                        _ => {
                            // Incomplete stdout (no LeaderOutputRead) after post-exit grace!
                            let (_otx, orx) = mpsc::channel();
                            sl_p.stdout = Some(OutputStreamSlot::pending(orx));
                            let mut mp_p = make_managed(ch_p, Arc::clone(&c_p), 500, sl_p);
                            if let ManagedLifecycle::Active(a) = &mut mp_p.lifecycle {
                                a.exited_at = Some(MonotonicInstant::ZERO);
                            }
                            let _ = c_p.advance(core::time::Duration::from_millis(100));
                            prop_assert!(matches!(mp_p.try_wait(), Err(ProcessError::IncompleteOutput(_))), "incomplete stdout rejected");
                            continue;
                        }
                    }
                    let mut mp_p = make_managed(ch_p, Arc::clone(&c_p), 100, sl_p);
                    prop_assert!(mp_p.try_wait().is_err());
                }
            }

            // 7. confirm_managed_abort, drive_managed_to_completion*, cleanup_managed_on_init_error!
            {
                let c_d = Arc::new(ManualClock::new());
                // confirm_managed_abort: already inactive, resolves on poll_stop_status, resolves on poll_stop_status_after_kill_exhaustion, and exhausts all retries!
                let (ch0, _) = ScriptedManagedChild::new();
                let mut mp0 = make_managed(ch0, Arc::clone(&c_d), 1_000, StreamSlots::empty());
                prop_assert!(mp0.abort().is_ok());
                prop_assert!(confirm_managed_abort(&mut mp0, None).is_ok());

                // Resolves via poll_stop_status when abort fails once!
                let (ch1, inner1) = ScriptedManagedChild::new();
                {
                    let mut g = inner1.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    g.kill_group.push_back(Err(io::Error::other("kg")));
                    g.poll_leader.push_back(Ok(LeaderPollStatus::ExitedUnreaped));
                    g.probe_stopped.push_back(Ok(GroupProbeStatus::NoLiveMembers));
                    g.try_wait.push_back(Ok(Some(exit)));
                }
                let mut mp1 = make_managed(ch1, Arc::clone(&c_d), 1_000, StreamSlots::empty());
                prop_assert!(confirm_managed_abort(&mut mp1, None).is_ok());

                // Exhausts retries -> Err & cleanup_managed_on_init_error returns UnconfirmedTermination!
                let (ch2, inner2) = ScriptedManagedChild::new();
                {
                    let mut g = inner2.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    for _ in 0..=(MAX_SYNC_CLEANUP_RETRIES + 2) {
                        g.kill_group.push_back(Err(io::Error::new(io::ErrorKind::PermissionDenied, "eperm")));
                        g.poll_leader.push_back(Ok(LeaderPollStatus::Running));
                    }
                }
                let mut mp2 = make_managed(ch2, Arc::clone(&c_d), 1_000, StreamSlots::empty());
                let init_err = cleanup_managed_on_init_error(&mut mp2, &io::Error::other("init"));
                prop_assert!(matches!(init_err, ProcessError::UnconfirmedTermination(_)), "exhausted init cleanup is UnconfirmedTermination");

                // drive_managed_to_completion_uncancellable (>8 yields -> sleep -> succeeds) + drive_managed_to_completion (cancelled + active error with & without deadline hit + inactive error)!
                let (ch3, inner3) = ScriptedManagedChild::new();
                {
                    let mut g = inner3.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    for _ in 0..10 {
                        g.poll_leader.push_back(Ok(LeaderPollStatus::Running));
                    }
                    g.poll_leader.push_back(Ok(LeaderPollStatus::ExitedUnreaped));
                }
                let mut mp3 = make_managed(ch3, Arc::clone(&c_d), 5_000, StreamSlots::empty());
                mp3.leader_probe_interval_ms = 0;
                prop_assert!(drive_managed_to_completion_uncancellable(&mut mp3).is_ok());

                let (ch4, _) = ScriptedManagedChild::new();
                let mut mp4 = make_managed(ch4, Arc::clone(&c_d), 5_000, StreamSlots::empty());
                let c_true = AtomicBool::new(true);
                prop_assert_eq!(drive_managed_to_completion(&mut mp4, Some(&c_true)), Ok(None));
                let (ch4_ok, inner4_ok) = ScriptedManagedChild::new();
                {
                    let mut g = inner4_ok.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    g.poll_leader.push_back(Ok(LeaderPollStatus::Running));
                    g.poll_leader.push_back(Ok(LeaderPollStatus::ExitedUnreaped));
                }
                let mut mp4_ok = make_managed(ch4_ok, Arc::clone(&c_d), 5_000, StreamSlots::empty());
                mp4_ok.leader_probe_interval_ms = 0;
                prop_assert!(drive_managed_to_completion(&mut mp4_ok, None).ok().flatten().is_some());

                // drive_managed_to_completion cancelled when confirm_managed_abort fails + drive_managed_to_completion_uncancellable Err + drive_managed_step when !managed.is_active()!
                let (ch_ce, inner_ce) = ScriptedManagedChild::new();
                {
                    let mut g = inner_ce.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    for _ in 0..=(MAX_SYNC_CLEANUP_RETRIES + 2) {
                        g.kill_group.push_back(Err(io::Error::other("kg")));
                        g.poll_leader.push_back(Ok(LeaderPollStatus::Running));
                    }
                }
                let mut mp_ce = make_managed(ch_ce, Arc::clone(&c_d), 5_000, StreamSlots::empty());
                prop_assert!(drive_managed_to_completion(&mut mp_ce, Some(&c_true)).is_err());

                // Stream error aborts & transitions to Confirmed (!is_active), hitting drive_managed_step !managed.is_active() AND uncancellable Err?
                let (ch_inact, _) = ScriptedManagedChild::new();
                let mut sl_inact = StreamSlots::empty();
                sl_inact.stdout = Some(OutputStreamSlot::ready_err("boom".to_owned()));
                let mut mp_inact = make_managed(ch_inact, Arc::clone(&c_d), 5_000, sl_inact);
                prop_assert!(drive_managed_to_completion_uncancellable(&mut mp_inact).is_err());

                // Error while active: hit_deadline = false vs true!
                for advance_past in [false, true] {
                    let c_e = Arc::new(ManualClock::new());
                    let (ch_e, inner_e) = ScriptedManagedChild::new();
                    {
                        let c_cb = Arc::clone(&c_e);
                        let mut g = inner_e.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                        g.poll_leader.push_back(Err(io::Error::other("pl")));
                        if advance_past {
                            g.on_poll_leader = Some(Box::new(move || { let _ = c_cb.advance(core::time::Duration::from_millis(500)); }));
                        }
                    }
                    let mut mp_e = make_managed(ch_e, Arc::clone(&c_e), 100, StreamSlots::empty());
                    let res = drive_managed_to_completion(&mut mp_e, None);
                    if advance_past {
                        prop_assert!(matches!(res, Err(ProcessError::TimedOut { .. })), "hit_deadline converts error to TimedOut");
                    } else {
                        prop_assert!(matches!(res, Err(ProcessError::IoFailed(_))), "active error preserved");
                    }
                }
            }
        }

        #[test]
        fn std_and_threaded_process_runners_enforce_containment_and_cancellation_contracts(
            msg in "[a-z0-9]{1,8}",
        ) {
            let Ok(sh_prog) = ProgramName::try_new("/bin/sh".to_owned()) else {
                return Err(TestCaseError::fail("/bin/sh program name must validate"));
            };
            let Ok(sh_args) = CommandArgs::try_new(vec!["-c".to_owned(), "cat".to_owned()]) else {
                return Err(TestCaseError::fail("cat args must validate"));
            };
            let Ok(sh_stdin) = CommandStdin::try_new(msg.clone()) else {
                return Err(TestCaseError::fail("stdin must validate"));
            };
            let cat_spec = CommandSpec {
                program: sh_prog,
                args: sh_args,
                stdin: sh_stdin,
                working_dir: None,
            };

            // 1. Real StdProcessRunner + OsProcessControl + OsManagedChild contracts!
            let mut os_runner = StdProcessRunner::new()
                .with_timeout(CliTimeoutSecs::const_new::<5>())
                .with_env_policy(ChildEnvPolicy::minimal());
            prop_assert_eq!(os_runner.timeout(), CliTimeoutSecs::const_new::<5>());
            prop_assert_eq!(os_runner.env_policy(), &ChildEnvPolicy::minimal());
            prop_assert_eq!(ProcessRunner::max_timeout(&os_runner), Some(CliTimeoutSecs::const_new::<5>()));
            prop_assert_eq!(os_runner.containment_tier(), ContainmentTier::ProcessGroupOnly);
            let _ = os_runner.clock();
            let _ = os_runner.control();
            let _ = os_runner.control_mut();
            drop(StdProcessRunner::with_clock_and_timeout(SystemClock::new(), CliTimeoutSecs::const_new::<5>()));
            let detected = StdProcessRunner::with_detected_containment(SystemClock::new());
            let _ = detected.containment_tier();

            // with_containment_root / with_containment_root_and_probe (Some + probe true/false, None) + probe_full_containment!
            let r_none = StdProcessRunner::with_containment_root(SystemClock::new(), None);
            prop_assert_eq!(r_none.control().cgroup_v2_root(), None);
            if let Ok(fake_root) = CgroupV2Root::try_new("/sys/fs/cgroup/symbiote-test".to_owned()) {
                let ctrl_cg = OsProcessControl::with_cgroup_v2_root(fake_root.clone());
                prop_assert_eq!(ctrl_cg.cgroup_v2_root(), Some(&fake_root));
                let r_t = StdProcessRunner::with_containment_root_and_probe(SystemClock::new(), Some(fake_root.clone()), |_| true);
                prop_assert_eq!(r_t.control().cgroup_v2_root(), Some(&fake_root));
                let r_f = StdProcessRunner::with_containment_root_and_probe(SystemClock::new(), Some(fake_root.clone()), |_| false);
                prop_assert_eq!(r_f.control().cgroup_v2_root(), None);
                drop(StdProcessRunner::with_containment_root(SystemClock::new(), Some(fake_root)));
            }
            let mut fake_probe_runner = FakeProcessRunner::new();
            fake_probe_runner.push_output(
                ProcessOutput::new(ProcessExit::SUCCESS, "", "").with_containment_tier(ContainmentTier::FullContainment),
            );
            fake_probe_runner.push_output(
                ProcessOutput::new(ProcessExit::Signaled, "", "").with_containment_tier(ContainmentTier::FullContainment),
            );
            prop_assert!(probe_full_containment(&mut fake_probe_runner));
            prop_assert!(!probe_full_containment(&mut fake_probe_runner));
            prop_assert!(parse_child_posix_pid(0).is_err());

            // Real OS run + run_cancellable + spawn + Debug + observed_output_bytes + adopt_orphan_on_drop + OsManagedChild::probe_group_has_only_zombies!
            let run_out = os_runner.run(&cat_spec);
            prop_assert!(run_out.is_ok());
            if let Ok(out) = run_out {
                prop_assert_eq!(out.stdout, msg);
            }
            let c_false = AtomicBool::new(false);
            let c_true = AtomicBool::new(true);
            let t3 = CliTimeoutSecs::const_new::<3>();
            let t10 = CliTimeoutSecs::const_new::<10>();
            prop_assert!(os_runner.run_with_timeout(&cat_spec, t3).is_ok());
            prop_assert!(os_runner.run_with_timeout(&cat_spec, t10).is_ok());
            prop_assert!(os_runner.run_cancellable(&cat_spec, &c_false).ok().flatten().is_some());
            prop_assert_eq!(os_runner.run_cancellable(&cat_spec, &c_true), Ok(None));
            prop_assert!(os_runner.run_cancellable_with_timeout(&cat_spec, t3, &c_false).ok().flatten().is_some());
            prop_assert!(os_runner.run_cancellable_with_timeout(&cat_spec, t10, &c_false).ok().flatten().is_some());
            prop_assert!(os_runner.run_with_budget(&cat_spec, t3, 0).is_err());

            if let Ok(mut spawned) = os_runner.spawn(&cat_spec) {
                let sdbg = format!("{spawned:?}");
                prop_assert!(sdbg.contains("StdSpawnedProcess"));
                let _ = spawned.observed_output_bytes();
                let _ = spawned.adopt_orphan_on_drop();
                prop_assert!(spawned.kill().is_ok());
                // Calling adopt_orphan_on_drop() after kill covers ManagedLifecycle::as_active() -> None!
                prop_assert!(!spawned.adopt_orphan_on_drop());
            }
            // Drop an active StdSpawnedProcess cleanly (covers abort_or_adopt_on_drop Ok path)!
            if let Ok(active_drop) = os_runner.spawn(&cat_spec) {
                drop(active_drop);
            }
            // OsProcessControl::spawn_child error (missing binary) + run_with_env_policy zero budget!
            if let Ok(missing_prog) = ProgramName::try_new("/nonexistent/symbiote-missing-os".to_owned()) {
                let mspec = CommandSpec { program: missing_prog, ..cat_spec.clone() };
                prop_assert!(os_runner.run(&mspec).is_err());
            }
            prop_assert!(os_runner.run_with_env_policy(&cat_spec, &ChildEnvPolicy::minimal(), Some(t3), Some(0), None).is_err());
            if let Ok(mut spawned_t) = os_runner.spawn_with_timeout(&cat_spec, t3) {
                prop_assert!(spawned_t.kill().is_ok());
            }
            if let Ok(mut spawned_b) = os_runner.spawn_with_budget(&cat_spec, t3, 3_000) {
                prop_assert!(spawned_b.kill().is_ok());
            }
            prop_assert!(os_runner.spawn_with_budget(&cat_spec, t3, 0).is_err());
            prop_assert_eq!(ProcessSpawner::max_timeout(&os_runner), Some(CliTimeoutSecs::const_new::<5>()));

            // OsProcessControl start_stdin/stdout/stderr when pipes are None or stdin is empty + Debug on OsManagedChild + probe_group_has_only_zombies!
            let mut os_ctrl = OsProcessControl::new();
            let empty_spec = CommandSpec { stdin: CommandStdin::empty(), ..cat_spec.clone() };
            if let Ok(mut mc) = os_ctrl.spawn_child(&empty_spec, &ChildEnvPolicy::minimal()) {
                let mdbg = format!("{mc:?}");
                prop_assert!(mdbg.contains("OsManagedChild"));
                prop_assert!(os_ctrl.start_stdin(&mut mc, &CommandStdin::empty()).ok().flatten().is_none());
                prop_assert!(os_ctrl.start_stdin(&mut mc, &cat_spec.stdin).ok().flatten().is_none());
                let stdout_stream = os_ctrl.start_stdout(&mut mc).ok().flatten();
                prop_assert!(stdout_stream.is_some());
                prop_assert!(os_ctrl.start_stdout(&mut mc).ok().flatten().is_none());
                let stderr_stream = os_ctrl.start_stderr(&mut mc).ok().flatten();
                prop_assert!(stderr_stream.is_some());
                prop_assert!(os_ctrl.start_stderr(&mut mc).ok().flatten().is_none());
                drop(mc.probe_group_has_only_zombies());
                drop(mc.kill_process_group());
                drop(mc.try_wait_exit());
                drop(mc.probe_reaped_group_absent());
                drop(mc.finalize_containment());
                prop_assert!(super::reap_real_child(&mut mc));
                if let Some(stream) = stdout_stream {
                    prop_assert!(super::drain_output_stream(stream, "stdout").is_ok());
                }
                if let Some(stream) = stderr_stream {
                    prop_assert!(super::drain_output_stream(stream, "stderr").is_ok());
                }
            }

            // 2. StdProcessRunner with ScriptedControl: spawn_child Err, start_stdin/stdout/stderr Err (confirmed & unconfirmed init abort),
            //    finish_drive_error (active vs inactive), adopt_failure_stop_handle, Orphan impls on BoxedSpawnedProcess & ManagedProcess, abort_or_adopt_on_drop!
            let sclock = Arc::new(ManualClock::new());
            let mut sctrl = ScriptedControl::new();
            sctrl.spawn_queue.push_back(Err(io::Error::other("spawn-fail")));
            // Second spawn: start_stdin fails, abort succeeds
            sctrl.spawn_queue.push_back(Ok(ScriptedManagedChild::new().0));
            sctrl.stdin_res.push_back(Err(io::Error::other("stdin-fail")));
            // Third spawn: start_stdout fails, abort fails -> unconfirmed stop handle
            let (ch_u, inner_u) = ScriptedManagedChild::new();
            {
                let mut g = inner_u.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                for _ in 0..=(MAX_SYNC_CLEANUP_RETRIES + 2) {
                    g.kill_group.push_back(Err(io::Error::other("kg")));
                    g.poll_leader.push_back(Ok(LeaderPollStatus::Running));
                }
            }
            sctrl.spawn_queue.push_back(Ok(ch_u));
            sctrl.stdin_res.push_back(Ok(None));
            sctrl.stdout_res.push_back(Err(io::Error::other("stdout-fail")));
            // Fourth spawn: start_stderr fails
            sctrl.spawn_queue.push_back(Ok(ScriptedManagedChild::new().0));
            sctrl.stdin_res.push_back(Ok(None));
            sctrl.stdout_res.push_back(Ok(None));
            sctrl.stderr_res.push_back(Err(io::Error::other("stderr-fail")));
            // Fifth spawn: active drive error -> finish_drive_error(active = true)
            let (ch_d, inner_d) = ScriptedManagedChild::new();
            {
                let mut g = inner_d.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                g.poll_leader.push_back(Err(io::Error::other("pl")));
                for _ in 0..=(MAX_SYNC_CLEANUP_RETRIES + 2) {
                    g.kill_group.push_back(Err(io::Error::other("kg")));
                    g.poll_leader.push_back(Ok(LeaderPollStatus::Running));
                }
            }
            sctrl.spawn_queue.push_back(Ok(ch_d));
            sctrl.stdin_res.push_back(Ok(None));
            sctrl.stdout_res.push_back(Ok(None));
            sctrl.stderr_res.push_back(Ok(None));
            // Sixth spawn: run_with_budget drive error where handle becomes inactive (covers finish_drive_error active=false + run_with_budget map_err)!
            let (ch_f, _) = ScriptedManagedChild::new();
            sctrl.spawn_queue.push_back(Ok(ch_f));
            sctrl.stdin_res.push_back(Ok(Some(ChildStdinStream::ready(Err(io::Error::other("stdin-drive-err"))))));
            sctrl.stdout_res.push_back(Ok(None));
            sctrl.stderr_res.push_back(Ok(None));
            // Seventh spawn: drop active handle where abort fails and adopt_orphan_on_drop=true (covers abort_or_adopt_on_drop adopt_orphan path, and next abort succeeds so orphan cleans up immediately)!
            let (ch_ad, inner_ad) = ScriptedManagedChild::new();
            {
                let mut g = inner_ad.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                g.adopt_on_drop = true;
                g.kill_group.push_back(Err(io::Error::other("kg-drop")));
                g.kill_group.push_back(Ok(GroupKillOutcome::Signaled));
            }
            sctrl.spawn_queue.push_back(Ok(ch_ad));
            sctrl.stdin_res.push_back(Ok(None));
            sctrl.stdout_res.push_back(Ok(None));
            sctrl.stderr_res.push_back(Ok(None));
            // Eighth spawn: drop active handle where abort SUCCEEDS (same ScriptedManagedChild instantiation hits both arms of L878)!
            sctrl.spawn_queue.push_back(Ok(ScriptedManagedChild::new().0));
            sctrl.stdin_res.push_back(Ok(None));
            sctrl.stdout_res.push_back(Ok(None));
            sctrl.stderr_res.push_back(Ok(None));
            // Ninth spawn: run_with_env_policy succeeding with Some(out) on ScriptedControl!
            let (ch_ok_env, inner_ok_env) = ScriptedManagedChild::new();
            inner_ok_env.lock().unwrap_or_else(std::sync::PoisonError::into_inner).poll_leader.push_back(Ok(LeaderPollStatus::ExitedUnreaped));
            sctrl.spawn_queue.push_back(Ok(ch_ok_env));
            sctrl.stdin_res.push_back(Ok(None));
            sctrl.stdout_res.push_back(Ok(None));
            sctrl.stderr_res.push_back(Ok(None));

            let mut srunner = StdProcessRunner::with_clock_control_and_timeout(
                Arc::clone(&sclock),
                sctrl,
                CliTimeoutSecs::const_new::<5>(),
            );
            prop_assert!(matches!(srunner.spawn(&cat_spec), Err(ProcessError::SpawnFailed { .. })), "spawn_child Err maps to SpawnFailed");
            prop_assert!(srunner.spawn(&cat_spec).is_err());
            let unconf_init = srunner.spawn_with_stop_handle(&cat_spec, None, None);
            prop_assert!(matches!(unconf_init, Err(ProcessFailure::Unconfirmed { .. })), "unconfirmed init returns stop handle");
            if let Err(fail) = unconf_init {
                drop(adopt_failure_stop_handle(fail));
            }
            prop_assert!(srunner.spawn(&cat_spec).is_err());
            let unconf_drive = srunner.run_with_stop_handle(&cat_spec, None, None, None);
            prop_assert!(matches!(unconf_drive, Err(ProcessFailure::Unconfirmed { .. })), "active drive failure returns stop handle");
            prop_assert!(srunner.run_with_budget(&cat_spec, t3, 3_000).is_err());
            if let Ok(drop_adopt_h) = srunner.spawn(&cat_spec) {
                drop(drop_adopt_h);
            }
            if let Ok(drop_ok_h) = srunner.spawn(&cat_spec) {
                drop(drop_ok_h);
            }
            // Same ScriptedControl instantiation covers all run_with_env_policy & spawn_and_clamp_budget branches!
            prop_assert!(matches!(
                srunner.run_with_env_policy(&cat_spec, &ChildEnvPolicy::minimal(), None, None, Some(&c_true)),
                Ok(None)
            ), "pre-cancelled returns Ok(None)");
            prop_assert!(srunner.run_with_env_policy(&cat_spec, &ChildEnvPolicy::minimal(), Some(t3), Some(0), None).is_err());
            prop_assert!(srunner.run_with_env_policy(&cat_spec, &ChildEnvPolicy::minimal(), Some(t3), Some(3_000), None).ok().flatten().is_some());

            // Orphan impls on BoxedSpawnedProcess and ManagedProcess<ScriptedManagedChild, SystemClock>!
            let mut boxed_o = BoxedSpawnedProcess::new(Box::new(ScriptedStopHandle {
                kill_res: VecDeque::from([Ok(()), Ok(())]),
                poll_res: VecDeque::from([ProcessStopStatus::Inconclusive]),
                exhaust_res: VecDeque::from([ProcessStopStatus::ConfirmedStopped(
                    ConfirmedTermination::from_reaped_group(ContainmentTier::ProcessGroupOnly, SessionEscapeStatus::UnverifiedProcessGroupOnly),
                )]),
                adopt: false,
            }));
            prop_assert!(!boxed_o.needs_cleanup());
            prop_assert!(!boxed_o.try_confirm_stopped(FailedTries::Few));
            prop_assert!(boxed_o.try_confirm_stopped(FailedTries::Many));

            let (ch_o, inner_o) = ScriptedManagedChild::new();
            {
                let mut g = inner_o.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                g.kill_group.push_back(Err(io::Error::other("kg")));
                g.poll_leader.push_back(Ok(LeaderPollStatus::Running));
                g.kill_group.push_back(Ok(GroupKillOutcome::Signaled));
            }
            let mut mp_o = ManagedProcess {
                lifecycle: ManagedLifecycle::Active(ActiveChild::running(ch_o)),
                streams: StreamSlots::empty(),
                clock: SystemClock::new(),
                deadline: MonotonicInstant::ZERO,
                timeout: CliTimeoutSecs::const_new::<5>(),
                post_exit_grace_ms: 50,
                leader_probe_interval_ms: 10,
                last_leader_probe: None,
            };
            prop_assert!(!mp_o.try_confirm_stopped(FailedTries::Few));
            prop_assert!(mp_o.try_confirm_stopped(FailedTries::Many));

            // 3. ThreadedProcessSpawner & ThreadedProcessHandle contracts!
            prop_assert_eq!(shortest_cli_limit(None, None, None), None);
            prop_assert_eq!(shortest_cli_limit(Some(t3), None, None), Some((t3, t3.as_millis())));
            prop_assert_eq!(shortest_cli_limit(None, Some(t3), None), Some((t3, t3.as_millis())));
            prop_assert_eq!(shortest_cli_limit(Some(t10), Some(t3), Some(500)), Some((t3, 500)));
            prop_assert_eq!(shortest_cli_limit(None, None, Some(250)), Some((CliTimeoutSecs::DEFAULT, 250)));

            // Direct run_threaded_worker: pre-cancelled, remaining_budget_ms == 0, env_policy Some vs None, cancelled during run!
            let wclock = Arc::new(ManualClock::new());
            let actions = Arc::new(Mutex::new(VecDeque::new()));
            let mut tr = ScriptedThreadedRunner { max_to: Some(t3), actions: Arc::clone(&actions) };
            drop(run_threaded_worker(&mut tr, &cat_spec, None, None, MonotonicInstant::ZERO, wclock.as_ref(), &c_true));
            let _ = wclock.advance(core::time::Duration::from_millis(500));
            drop(run_threaded_worker(&mut tr, &cat_spec, None, Some((t3, 100)), MonotonicInstant::ZERO, wclock.as_ref(), &c_false));
            actions.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push_back(ThreadedAction::SetCancelAndOk(ProcessOutput::new(ProcessExit::SUCCESS, "x", "")));
            let c_dyn = AtomicBool::new(false);
            drop(run_threaded_worker(&mut tr, &cat_spec, Some(&ChildEnvPolicy::minimal()), Some((t3, 5_000)), MonotonicInstant::ZERO, wclock.as_ref(), &c_dyn));
            prop_assert!(c_dyn.load(AtomicOrdering::Acquire));

            // ThreadedProcessSpawner::new, with_clock, runner, runner_mut, clock, max_timeout, spawn_inner_with_thread_spawner errors!
            let mut sp_sys = ThreadedProcessSpawner::new(tr.clone());
            prop_assert_eq!(sp_sys.max_timeout(), Some(t3));
            let _ = sp_sys.runner();
            let _ = sp_sys.runner_mut();
            let _ = sp_sys.clock();

            let mut sp = ThreadedProcessSpawner::with_clock(tr, Arc::clone(&wclock));
            prop_assert!(sp.spawn_inner_with_thread_spawner(&cat_spec, None, None, None, None, &mut |_| Err(io::Error::other("t1"))).is_err());
            let (jtx_err, jrx_err) = mpsc::sync_channel(1);
            let mut spawn_n = 0usize;
            let second_spawn_err = sp.spawn_inner_with_thread_spawner(
                &cat_spec,
                None,
                None,
                None,
                Some(jtx_err),
                &mut |task| {
                    spawn_n += 1;
                    if spawn_n == 1 {
                        std::thread::Builder::new().spawn(task)
                    } else {
                        Err(io::Error::other("t2"))
                    }
                },
            );
            prop_assert!(second_spawn_err.is_err());
            prop_assert_eq!(jrx_err.recv_timeout(std::time::Duration::from_secs(5)), Ok(()));

            // spawn, spawn_with_timeout, spawn_with_budget, spawn_with_stop_handle, spawn_with_env_policy, spawn_with_join_signal!
            let (jtx, jrx) = mpsc::sync_channel(1);
            actions.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push_back(ThreadedAction::Ok(Some(ProcessOutput::new(ProcessExit::SUCCESS, "ok", ""))));
            if let Ok(mut h) = sp.spawn_with_join_signal(&cat_spec, None, None, None, jtx) {
                let hdbg = format!("{h:?}");
                prop_assert!(hdbg.contains("ThreadedProcessHandle"));
                let _ = jrx.recv();
                prop_assert!(h.try_wait().ok().flatten().is_some());
                prop_assert!(h.try_wait().is_err()); // already completed
                prop_assert!(h.kill().is_ok()); // already stopped
                prop_assert!(!h.adopt_orphan_on_drop());
                prop_assert!(h.retain_resource(Box::new(1u8)).is_some()); // stopped rejects resource
            }
            for call_kind in 0u8..5 {
                let h_res = match call_kind {
                    0 => sp.spawn(&cat_spec),
                    1 => sp.spawn_with_timeout(&cat_spec, t3),
                    2 => sp.spawn_with_budget(&cat_spec, t3, 2_000),
                    3 => sp.spawn_with_stop_handle(&cat_spec, None, None).map_err(adopt_failure_stop_handle),
                    _ => sp.spawn_with_env_policy(&cat_spec, &ChildEnvPolicy::minimal(), None, None).map_err(adopt_failure_stop_handle),
                };
                prop_assert!(h_res.is_ok());
                if let Ok(mut h) = h_res {
                    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
                    loop {
                        match h.try_wait() {
                            Ok(Some(out)) => {
                                prop_assert_eq!(out.stdout, "ok");
                                break;
                            }
                            Ok(None) => {
                                prop_assert!(
                                    std::time::Instant::now() < deadline,
                                    "timed out waiting for threaded worker"
                                );
                                std::thread::sleep(std::time::Duration::from_millis(1));
                            }
                            Err(err) => {
                                prop_assert!(false, "unexpected threaded worker error: {err:?}");
                                break;
                            }
                        }
                    }
                }
            }

            // Worker returning Ok(None) (exited without output), Worker panicking (Unconfirmed without stop handle),
            // Worker blocking (Running -> try_wait None, kill Err, poll StillRunning, adopt_orphan_on_drop true, retain_resource empty & full),
            // Worker returning Unconfirmed with stop handle (kill Err, kill poll Inconclusive, kill poll ConfirmedWithOutput, poll_stop_status & after_kill_exhaustion)!
            let (jtx_n, jrx_n) = mpsc::sync_channel(1);
            actions.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push_back(ThreadedAction::Ok(None));
            if let Ok(mut hn) = sp.spawn_with_join_signal(&cat_spec, None, None, None, jtx_n) {
                let _ = jrx_n.recv();
                prop_assert!(hn.try_wait().is_err()); // worker exited without output
            }

            let (jtx_p, jrx_p) = mpsc::sync_channel(1);
            actions.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push_back(ThreadedAction::Panic);
            if let Ok(mut hp) = sp.spawn_with_join_signal(&cat_spec, None, None, None, jtx_p) {
                let _ = jrx_p.recv();
                prop_assert!(matches!(hp.kill(), Err(ProcessError::UnconfirmedTermination(_))), "panicked worker has no stop handle");
                prop_assert_eq!(hp.poll_stop_status(), ProcessStopStatus::Inconclusive);
                prop_assert!(hp.try_wait().is_err());
                prop_assert!(hp.try_wait().is_err()); // second call falls back to UnconfirmedTermination
            }

            let (etx, erx) = mpsc::sync_channel(1);
            let (rtx, rrx) = mpsc::sync_channel(1);
            let (jtx_b, jrx_b) = mpsc::sync_channel(1);
            actions.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push_back(ThreadedAction::BlockThenOk {
                entered: etx,
                release: rrx,
                out: Some(ProcessOutput::new(ProcessExit::SUCCESS, "done", "")),
            });
            if let Ok(mut hb) = sp.spawn_with_join_signal(&cat_spec, None, None, None, jtx_b) {
                let _ = erx.recv();
                prop_assert_eq!(hb.try_wait().ok(), Some(None));
                prop_assert_eq!(hb.poll_stop_status(), ProcessStopStatus::StillRunning);
                prop_assert!(hb.adopt_orphan_on_drop());
                prop_assert!(hb.retain_resource(Box::new(1u8)).is_none());
                prop_assert!(hb.retain_resource(Box::new(2u8)).is_some()); // already occupied
                prop_assert!(hb.kill().is_err()); // running cooperative cancel error
                let _ = rtx.send(());
                let _ = jrx_b.recv();
                prop_assert!(hb.poll_stop_status().is_confirmed());
            }

            // Worker returning Unconfirmed with stop handle: exercise kill (Err, inconclusive poll, confirmed poll), poll_stop_status, poll_stop_status_after_kill_exhaustion, adopt_orphan_on_drop, retain_resource!
            let confirmed_w = ConfirmedTermination::from_reaped_group(
                ContainmentTier::ProcessGroupOnly,
                SessionEscapeStatus::UnverifiedProcessGroupOnly,
            );
            let stop_h = BoxedSpawnedProcess::new(Box::new(ScriptedStopHandle {
                kill_res: VecDeque::from([Err(ProcessError::IoFailed("kfail".to_owned())), Ok(()), Ok(())]),
                poll_res: VecDeque::from([
                    ProcessStopStatus::Inconclusive,
                    ProcessStopStatus::StillRunning,
                    ProcessStopStatus::ConfirmedWithOutput {
                        output: ProcessOutput::new(ProcessExit::SUCCESS, "saved", ""),
                        termination: confirmed_w,
                    },
                ]),
                exhaust_res: VecDeque::from([ProcessStopStatus::Inconclusive]),
                adopt: false,
            }));
            let (jtx_u, jrx_u) = mpsc::sync_channel(1);
            actions.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push_back(ThreadedAction::Err(
                ProcessFailure::with_unconfirmed_stop(ProcessError::IoFailed("unconf".to_owned()), stop_h),
            ));
            if let Ok(mut hu) = sp.spawn_with_join_signal(&cat_spec, None, None, None, jtx_u) {
                let _ = jrx_u.recv();
                prop_assert!(hu.kill().is_err()); // stop.kill() fails
                prop_assert!(hu.kill().is_err()); // stop.poll_stop_status() Inconclusive
                prop_assert_eq!(hu.poll_stop_status(), ProcessStopStatus::StillRunning);
                prop_assert_eq!(hu.poll_stop_status_after_kill_exhaustion(), ProcessStopStatus::Inconclusive);
                prop_assert!(!hu.adopt_orphan_on_drop());
                prop_assert!(hu.retain_resource(Box::new(7u8)).is_none());
                prop_assert!(hu.kill().is_ok()); // stop.poll_stop_status() ConfirmedWithOutput!
                prop_assert!(matches!(hu.poll_stop_status(), ProcessStopStatus::ConfirmedWithOutput { .. }), "confirmed output returned via poll_stop_status");
            }
        }
    }

    #[cfg(target_os = "linux")]
    fn make_prop_linux_leaf(
        root: &CgroupV2Root,
    ) -> io::Result<crate::cgroup::CgroupV2Leaf<crate::cgroup::OsCgroupV2Fs>> {
        use std::sync::atomic::{AtomicU64, Ordering};

        static PROP_LEAF_SEQ: AtomicU64 = AtomicU64::new(0);
        let idx = PROP_LEAF_SEQ.fetch_add(1, Ordering::Relaxed);
        let leaf_dir = root.as_path().join(format!("prop-leaf-{idx}"));
        fs::create_dir_all(&leaf_dir)?;
        fs::write(leaf_dir.join("cgroup.procs"), "")?;
        fs::write(leaf_dir.join("cgroup.kill"), "")?;
        Ok(crate::cgroup::CgroupV2Leaf::prepared_os_leaf_in_existing_dir(leaf_dir))
    }

    #[cfg(target_os = "linux")]
    proptest! {
        #![proptest_config(ProptestConfig::with_cases(2))]

        #[test]
        fn linux_cgroup_os_process_control_and_managed_child_enforce_containment_contracts(
            tag in "[a-z0-9]{1,6}",
        ) {
            let base = std::env::temp_dir().join(format!("symbiote-prop-linux-cg-{}-{tag}", std::process::id()));
            drop(fs::remove_dir_all(&base));
            let ready_dir = base.join("ready");
            let unready_dir = base.join("unready");
            prop_assert!(fs::create_dir_all(&ready_dir).is_ok());
            prop_assert!(fs::create_dir_all(&unready_dir).is_ok());
            prop_assert!(fs::write(ready_dir.join("cgroup.procs"), "").is_ok());
            prop_assert!(fs::write(ready_dir.join("cgroup.kill"), "").is_ok());

            let (Ok(ready_root), Ok(unready_root)) = (
                CgroupV2Root::try_new(ready_dir.to_string_lossy().as_ref()),
                CgroupV2Root::try_new(unready_dir.to_string_lossy().as_ref()),
            ) else {
                return Err(TestCaseError::fail("temp cgroup roots must validate"));
            };

            let ready_ctrl = OsProcessControl::with_cgroup_v2_root(ready_root.clone());
            prop_assert_eq!(ready_ctrl.containment_tier(), ContainmentTier::FullContainment);
            let mut unready_ctrl = OsProcessControl::with_cgroup_v2_root(unready_root);
            prop_assert_eq!(unready_ctrl.containment_tier(), ContainmentTier::ProcessGroupOnly);

            let (Ok(sleep_prog), Ok(sleep_args)) = (
                ProgramName::try_new("/bin/sleep".to_owned()),
                CommandArgs::try_new(vec!["5".to_owned()]),
            ) else {
                return Err(TestCaseError::fail("/bin/sleep spec must validate"));
            };
            let sleep_spec = CommandSpec {
                program: sleep_prog,
                args: sleep_args,
                stdin: CommandStdin::empty(),
                working_dir: None,
            };
            let policy = ChildEnvPolicy::minimal();
            prop_assert!(unready_ctrl.spawn_child(&sleep_spec, &policy).is_err());

            if let Ok(missing_prog) = ProgramName::try_new("/nonexistent/symbiote-prop-missing-bin".to_owned()) {
                let bad_spec = CommandSpec {
                    program: missing_prog,
                    args: CommandArgs::empty(),
                    stdin: CommandStdin::empty(),
                    working_dir: None,
                };
                prop_assert!(
                    OsProcessControl::spawn_child_in_cgroup_with(
                        &ready_root,
                        &bad_spec,
                        &policy,
                        make_prop_linux_leaf,
                    )
                    .is_err()
                );
            }

            if let Ok(mut managed) = OsProcessControl::spawn_child_in_cgroup_with(
                &ready_root,
                &sleep_spec,
                &policy,
                make_prop_linux_leaf,
            ) {
                let ldir = managed.cgroup.as_ref().map(|leaf| leaf.leaf_dir().to_path_buf());
                prop_assert_eq!(managed.containment_tier(), ContainmentTier::FullContainment);
                prop_assert_eq!(managed.probe_group_has_only_zombies().ok(), Some(false));
                if let Some(ref leaf_dir) = ldir {
                    let deadline = std::time::Instant::now() + core::time::Duration::from_secs(5);
                    let pid_str = managed.child.id().to_string();
                    let cmdline = format!("/proc/{pid_str}/cmdline");
                    while std::time::Instant::now() < deadline {
                        let wrote = fs::read_to_string(leaf_dir.join("cgroup.procs"))
                            .is_ok_and(|s| s.trim() == pid_str);
                        let execed = fs::read(&cmdline)
                            .is_ok_and(|b| b.starts_with(b"/bin/sleep\0"));
                        if wrote && execed {
                            break;
                        }
                        std::thread::sleep(core::time::Duration::from_millis(5));
                    }
                    prop_assert!(fs::write(leaf_dir.join("cgroup.procs"), "12345\n").is_ok());
                    prop_assert_eq!(
                        managed.probe_group_stopped().ok(),
                        Some(GroupProbeStatus::LiveMembersRemain)
                    );
                    prop_assert!(fs::write(leaf_dir.join("cgroup.procs"), "bad\n").is_ok());
                    prop_assert!(managed.probe_group_stopped().is_err());
                    prop_assert!(fs::write(leaf_dir.join("cgroup.procs"), "").is_ok());
                    prop_assert_eq!(
                        managed.probe_group_stopped().ok(),
                        Some(GroupProbeStatus::LiveMembersRemain)
                    );
                }
                prop_assert!(managed.kill_process_group().is_ok());
                drop(managed.child.wait());
                prop_assert_eq!(managed.probe_group_stopped().ok(), Some(GroupProbeStatus::NoLiveMembers));
                prop_assert!(managed.finalize_containment().is_err());
                if let Some(ref leaf_dir) = ldir {
                    drop(fs::remove_file(leaf_dir.join("cgroup.procs")));
                    drop(fs::remove_file(leaf_dir.join("cgroup.kill")));
                }
                prop_assert_eq!(managed.finalize_containment().ok(), Some(()));
            }

            if let Ok(mut err_managed) = OsProcessControl::spawn_child_in_cgroup_with(
                &ready_root,
                &sleep_spec,
                &policy,
                make_prop_linux_leaf,
            ) {
                if let Some(leaf_dir) = err_managed.cgroup.as_ref().map(|leaf| leaf.leaf_dir().to_path_buf()) {
                    let deadline = std::time::Instant::now() + core::time::Duration::from_secs(5);
                    let pid_str = err_managed.child.id().to_string();
                    let cmdline = format!("/proc/{pid_str}/cmdline");
                    while std::time::Instant::now() < deadline {
                        let wrote = fs::read_to_string(leaf_dir.join("cgroup.procs"))
                            .is_ok_and(|s| s.trim() == pid_str);
                        let execed = fs::read(&cmdline)
                            .is_ok_and(|b| b.starts_with(b"/bin/sleep\0"));
                        if wrote && execed {
                            break;
                        }
                        std::thread::sleep(core::time::Duration::from_millis(5));
                    }
                    drop(fs::remove_file(leaf_dir.join("cgroup.kill")));
                    prop_assert!(fs::create_dir_all(leaf_dir.join("cgroup.kill")).is_ok());
                    prop_assert!(err_managed.kill_process_group().is_err());
                    drop(fs::remove_dir_all(leaf_dir.join("cgroup.kill")));
                    drop(fs::remove_file(leaf_dir.join("cgroup.procs")));
                }
                drop(err_managed.child.kill());
                drop(err_managed.child.wait());
                prop_assert_eq!(err_managed.finalize_containment().ok(), Some(()));
            }
            drop(fs::remove_dir_all(&base));
        }
    }
}
