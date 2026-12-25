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
                let stream = ChildOutputStream::from_reader(std::io::Cursor::new(bytes));
                prop_assert!(stream.is_ok());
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
                        prop_assert!(control.start_stdout(&mut child).ok().flatten().is_some());
                        prop_assert!(control.start_stdout(&mut child).ok().flatten().is_none());
                        prop_assert!(super::super::super::reap_real_child(&mut child));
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
                        prop_assert!(control.start_stderr(&mut child).ok().flatten().is_some());
                        prop_assert!(control.start_stderr(&mut child).ok().flatten().is_none());
                        prop_assert!(super::super::super::reap_real_child(&mut child));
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
        let mut control = OsProcessControl::new();
        let spec = CommandSpec {
            program: ProgramName::try_new("/bin/sh".to_owned()).ok()?,
            args: CommandArgs::try_new(vec!["-c".to_owned(), "exec sleep 30".to_owned()]).ok()?,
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

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(4))]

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

mod std_spawned_process {
    use proptest::prelude::*;

    use super::super::{
        CommandArgs, CommandSpec, CommandStdin, ProcessSpawner as _, ProgramName,
        SpawnedProcess as _, StdProcessRunner,
    };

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
            use super::*;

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
