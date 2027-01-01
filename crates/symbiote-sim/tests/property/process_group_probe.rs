use core::num::NonZeroU32;
use core::str::FromStr;

use proptest::prelude::*;
use symbiote_sim::{
    HOST_PS_DIALECT, MAX_PROBE_PGID, OracleError, ProbePgid, ProcessGroupProbeStatus, PsDialect,
    PsMemberState, PsRowObservation, PsRowScanState, PsScanFailure, classify_linux_nlwp_member,
    classify_ps_process_group_probe, classify_ps_stat_bytes, classify_ps_stat_first_byte,
    is_valid_ps_stat_modifier_byte,
};
use verin::{ClosedSet as _, DomainType as _};

fn arb_dialect() -> impl Strategy<Value = PsDialect> {
    prop_oneof![Just(PsDialect::BsdTwoColumn), Just(PsDialect::LinuxNlwp)]
}

fn arb_row_observation() -> impl Strategy<Value = PsRowObservation> {
    prop_oneof![
        Just(PsRowObservation::TargetMember(PsMemberState::Live)),
        Just(PsRowObservation::TargetMember(PsMemberState::Ended)),
        Just(PsRowObservation::OtherRow),
        Just(PsRowObservation::Malformed),
    ]
}

fn arb_scan_state() -> impl Strategy<Value = PsRowScanState> {
    prop_oneof![
        Just(PsRowScanState::Empty),
        Just(PsRowScanState::NoLiveMembers),
        Just(PsRowScanState::LiveMemberSeen),
        Just(PsRowScanState::Malformed),
    ]
}

#[cfg(all(feature = "adapters", unix))]
fn own_pgid() -> Option<ProbePgid> {
    use core::time::Duration;

    use symbiote_adapter_cli::{CommandArg, CommandArgs, ProgramName, static_command_arg};

    let args = CommandArgs::from_validated_array([
        static_command_arg!("-o"),
        static_command_arg!("pgid="),
        static_command_arg!("-p"),
        CommandArg::from(std::process::id()),
    ]);
    let (code, stdout) =
        symbiote_adapter_cli::probe_helper_stdout(&ProgramName::PS, &args, Duration::from_secs(5))
            .ok()?;
    if code != Some(0) {
        return None;
    }
    stdout.trim().parse::<ProbePgid>().ok()
}

#[cfg(all(feature = "adapters", unix))]
fn prog(raw: &str) -> symbiote_adapter_cli::ProgramName {
    symbiote_adapter_cli::ProgramName::from_str(raw).expect("valid test program")
}

#[cfg(all(feature = "adapters", unix))]
fn false_bin() -> symbiote_adapter_cli::ProgramName {
    prog(if std::path::Path::new("/usr/bin/false").exists() {
        "/usr/bin/false"
    } else {
        "/bin/false"
    })
}

#[cfg(all(feature = "adapters", unix))]
fn true_bin() -> symbiote_adapter_cli::ProgramName {
    prog(if std::path::Path::new("/usr/bin/true").exists() { "/usr/bin/true" } else { "/bin/true" })
}

mod process_group_probe_status {
    use super::*;

    mod is_alive {
        use super::*;

        proptest! {
            #[test]
            fn true_iff_alive(idx in 0usize..ProcessGroupProbeStatus::COUNT) {
                let status = ProcessGroupProbeStatus::members()[idx];
                prop_assert_eq!(status.is_alive(), status == ProcessGroupProbeStatus::Alive);
                prop_assert_eq!(status.index(), idx);
                prop_assert_eq!(ProcessGroupProbeStatus::parse(status.as_str()), Ok(status));
                prop_assert_eq!(ProcessGroupProbeStatus::from_str(status.as_str()), Ok(status));
                prop_assert_eq!(status.to_string(), status.as_str());
                prop_assert!(ProcessGroupProbeStatus::parse("bad").is_err());
                prop_assert!(ProcessGroupProbeStatus::from_str("bad").is_err());
            }
        }
    }

    mod is_dead {
        use super::*;

        proptest! {
            #[test]
            fn true_iff_dead(idx in 0usize..ProcessGroupProbeStatus::COUNT) {
                let status = ProcessGroupProbeStatus::members()[idx];
                prop_assert_eq!(status.is_dead(), status == ProcessGroupProbeStatus::Dead);
                prop_assert_eq!(status.is_dead(), !status.is_alive());
            }
        }
    }
}

mod probe_pgid {
    use super::*;

    mod as_u32 {
        use super::*;

        proptest! {
            #[test]
            fn round_trips_valid_pgids(raw in 1u32..=MAX_PROBE_PGID) {
                if let Some(pgid) = ProbePgid::try_from_u32(raw) {
                    prop_assert_eq!(pgid.as_u32(), raw);
                    prop_assert_eq!(pgid.as_inner().get(), raw);
                    prop_assert_eq!(pgid.into_inner().get(), raw);
                    prop_assert_eq!(pgid.to_string(), raw.to_string());
                }
            }
        }
    }

    mod try_from_u32 {
        use super::*;

        proptest! {
            #[test]
            fn matches_signed_positive_bound_and_domain_api(
                raw in prop_oneof![
                    Just(0u32), Just(1u32), 1u32..=MAX_PROBE_PGID,
                    Just(MAX_PROBE_PGID), Just(MAX_PROBE_PGID + 1), (MAX_PROBE_PGID + 1)..=u32::MAX,
                ]
            ) {
                let in_range = (1..=MAX_PROBE_PGID).contains(&raw);
                let parsed = ProbePgid::try_from_u32(raw);
                prop_assert_eq!(parsed.is_some(), in_range);
                if let Some(pgid) = parsed {
                    prop_assert_eq!(pgid.as_u32(), raw);
                }
                if let Some(nz) = NonZeroU32::new(raw) {
                    let res = ProbePgid::try_new(nz);
                    prop_assert_eq!(res.is_ok(), in_range);
                    if let Err(err) = res {
                        prop_assert!(!err.to_string().is_empty());
                    }
                }
                prop_assert_eq!(ProbePgid::from_str(&raw.to_string()).is_ok(), in_range);
                prop_assert!(ProbePgid::from_str("bad").is_err());
                let _schema = ProbePgid::schema();
            }
        }
    }
}

mod ps_dialect {
    use super::*;

    proptest! {
        #[test]
        fn closed_set_round_trips_wire_names_and_host_dialect(idx in 0usize..PsDialect::COUNT) {
            let dialect = PsDialect::members()[idx];
            prop_assert_eq!(dialect.index(), idx);
            prop_assert_eq!(PsDialect::parse(dialect.as_str()), Ok(dialect));
            prop_assert_eq!(PsDialect::from_str(dialect.as_str()), Ok(dialect));
            prop_assert_eq!(dialect.to_string(), dialect.as_str());
            prop_assert!(PsDialect::parse("bad").is_err());
            prop_assert!(PsDialect::from_str("bad").is_err());
            #[cfg(target_os = "linux")]
            prop_assert_eq!(HOST_PS_DIALECT, PsDialect::LinuxNlwp);
            #[cfg(not(target_os = "linux"))]
            prop_assert_eq!(HOST_PS_DIALECT, PsDialect::BsdTwoColumn);
        }
    }

    #[cfg(feature = "adapters")]
    mod command_args {
        use super::*;

        proptest! {
            #[test]
            fn returns_separate_output_flags_per_dialect(idx in 0usize..PsDialect::COUNT) {
                let dialect = PsDialect::members()[idx];
                let expected: &[&str] = match dialect {
                    PsDialect::BsdTwoColumn => &["-e", "-o", "pgid=", "-o", "stat="],
                    PsDialect::LinuxNlwp => &["-e", "-o", "pgid=", "-o", "nlwp=", "-o", "stat="],
                };
                let args = dialect.command_args();
                prop_assert_eq!(args.as_slice(), expected);
            }
        }
    }
}

mod ps_row_scan_state {
    use super::*;
    use super::{arb_row_observation, arb_scan_state};

    mod step {
        use super::*;

        proptest! {
            #[test]
            fn commutes_and_absorbs_malformed(
                state in arb_scan_state(),
                a in arb_row_observation(),
                b in arb_row_observation(),
            ) {
                prop_assert_eq!(state.step(a).step(b), state.step(b).step(a));
                prop_assert_eq!(PsRowScanState::Malformed.step(a), PsRowScanState::Malformed);
                prop_assert_eq!(state.step(PsRowObservation::Malformed), PsRowScanState::Malformed);
                let idx = state.index();
                prop_assert_eq!(PsRowScanState::members()[idx], state);
                prop_assert_eq!(PsRowScanState::parse(state.as_str()), Ok(state));
                prop_assert_eq!(PsRowScanState::from_str(state.as_str()), Ok(state));
                prop_assert_eq!(state.to_string(), state.as_str());
                prop_assert!(PsRowScanState::parse("bad").is_err());
                prop_assert!(PsRowScanState::from_str("bad").is_err());
            }
        }
    }

    mod finish {
        use super::*;

        proptest! {
            #[test]
            fn matches_expected_terminal_classification(state in arb_scan_state()) {
                let expected = match state {
                    PsRowScanState::LiveMemberSeen => Ok(ProcessGroupProbeStatus::Alive),
                    PsRowScanState::NoLiveMembers => Ok(ProcessGroupProbeStatus::Dead),
                    PsRowScanState::Empty => Err(PsScanFailure::EmptyOutput),
                    PsRowScanState::Malformed => Err(PsScanFailure::MalformedOutput),
                };
                prop_assert_eq!(state.finish(), expected);
            }

            #[test]
            fn closed_set_wire_round_trip_for_scan_failure(idx in 0usize..PsScanFailure::COUNT) {
                let failure = PsScanFailure::members()[idx];
                prop_assert_eq!(failure.index(), idx);
                prop_assert_eq!(PsScanFailure::parse(failure.as_str()), Ok(failure));
                prop_assert_eq!(PsScanFailure::from_str(failure.as_str()), Ok(failure));
                prop_assert_eq!(failure.to_string(), failure.as_str());
                prop_assert!(PsScanFailure::parse("bad").is_err());
                prop_assert!(PsScanFailure::from_str("bad").is_err());
            }
        }
    }
}

mod classify_ps_stat_first_byte {
    use super::*;

    proptest! {
        #[test]
        fn closed_set_wire_round_trip_for_member_state(idx in 0usize..PsMemberState::COUNT) {
            let state = PsMemberState::members()[idx];
            prop_assert_eq!(state.index(), idx);
            prop_assert_eq!(PsMemberState::parse(state.as_str()), Ok(state));
            prop_assert_eq!(PsMemberState::from_str(state.as_str()), Ok(state));
            prop_assert_eq!(state.to_string(), state.as_str());
            prop_assert!(PsMemberState::parse("bad").is_err());
            prop_assert!(PsMemberState::from_str("bad").is_err());
        }
        #[test]
        fn partitions_every_byte(
            byte in prop_oneof![
                any::<u8>(),
                Just(b'Z'), Just(b'X'), Just(b'D'), Just(b'I'), Just(b'P'),
                Just(b'R'), Just(b'S'), Just(b'T'), Just(b't'), Just(b'U'),
                Just(b'W'), Just(b'?'), Just(b'A'), Just(b'g'), Just(b'0'),
            ]
        ) {
            let expected = if matches!(byte, b'Z' | b'X') {
                Some(PsMemberState::Ended)
            } else if matches!(
                byte,
                b'D' | b'I' | b'P' | b'R' | b'S' | b'T' | b't' | b'U' | b'W' | b'?'
            ) {
                Some(PsMemberState::Live)
            } else {
                None
            };
            prop_assert_eq!(classify_ps_stat_first_byte(byte), expected);
        }
    }
}

mod is_valid_ps_stat_modifier_byte {
    use super::arb_dialect;
    use super::*;

    proptest! {
        #[test]
        fn matches_exact_dialect_specific_modifier_set(
            dialect in arb_dialect(),
            byte in prop_oneof![
                any::<u8>(),
                Just(b'+'), Just(b'<'), Just(b'>'), Just(b'A'), Just(b'E'),
                Just(b'L'), Just(b'N'), Just(b'S'), Just(b'V'), Just(b'W'),
                Just(b'X'), Just(b'l'), Just(b's'), Just(b'g'), Just(b'T'),
            ]
        ) {
            let expected = match dialect {
                PsDialect::BsdTwoColumn => matches!(
                    byte,
                    b'+' | b'<'
                        | b'>'
                        | b'A'
                        | b'E'
                        | b'L'
                        | b'N'
                        | b'S'
                        | b'V'
                        | b'W'
                        | b'X'
                        | b's'
                ),
                PsDialect::LinuxNlwp => matches!(byte, b'+' | b'<' | b'L' | b'N' | b'l' | b's'),
            };
            prop_assert_eq!(is_valid_ps_stat_modifier_byte(dialect, byte), expected);
        }
    }
}

mod classify_linux_nlwp_member {
    use super::*;

    proptest! {
        #[test]
        fn ended_only_when_single_threaded(
            ended in any::<bool>(),
            nlwp in prop_oneof![Just(0u32), Just(1u32), Just(2u32), 2u32..=u32::MAX],
        ) {
            let stat_state = if ended { PsMemberState::Ended } else { PsMemberState::Live };
            let expected = if nlwp == 0 {
                None
            } else if ended && nlwp == 1 {
                Some(PsMemberState::Ended)
            } else {
                Some(PsMemberState::Live)
            };
            prop_assert_eq!(classify_linux_nlwp_member(stat_state, nlwp), expected);
        }
    }
}

mod classify_ps_stat_bytes {
    use super::arb_dialect;
    use super::*;

    proptest! {
        #[test]
        fn validates_first_byte_and_dialect_specific_modifier_tail(
            dialect in arb_dialect(),
            bytes in prop_oneof![
                Just(Vec::new()),
                proptest::collection::vec(any::<u8>(), 1..=6),
                Just(b"Z+".to_vec()), Just(b"Zsl".to_vec()), Just(b"ZA".to_vec()),
                Just(b"X+".to_vec()), Just(b"Xl".to_vec()), Just(b"S+".to_vec()),
                Just(b"S<s".to_vec()), Just(b"RWNA".to_vec()), Just(b"?E".to_vec()),
                Just(b"Zgarbage".to_vec()), Just(b"STAT".to_vec()),
                Just(b"S\x20".to_vec()), Just(b"S\x7f".to_vec()),
            ]
        ) {
            let expected = if bytes.is_empty()
                || !bytes[1..].iter().all(|&b| is_valid_ps_stat_modifier_byte(dialect, b))
            {
                None
            } else {
                classify_ps_stat_first_byte(bytes[0])
            };
            prop_assert_eq!(classify_ps_stat_bytes(dialect, &bytes), expected);
        }
    }
}

#[cfg(all(feature = "adapters", unix))]
mod classify_probe_helper_error {
    use proptest::prelude::*;
    use symbiote_adapter_cli::ProbeHelperError;
    use symbiote_sim::{OracleError, classify_probe_helper_error};
    use verin::ClosedSet as _;

    proptest! {
        #[test]
        fn classifies_all_typed_helper_error_variants(idx in 0usize..ProbeHelperError::COUNT) {
            let err = ProbeHelperError::members()[idx];
            let expected_field = match err {
                ProbeHelperError::TimedOut => "process_group_probe_timeout",
                ProbeHelperError::SpawnFailed => "process_group_probe_spawn",
                ProbeHelperError::OutputLimitExceeded => "process_group_probe_output_limit",
                ProbeHelperError::HelperLimitExceeded => "process_group_probe_helper_limit",
                ProbeHelperError::IoFailed => "process_group_probe_io",
            };
            prop_assert_eq!(
                classify_probe_helper_error(err),
                OracleError::StateMismatch { field: expected_field }
            );
        }
    }
}

/// Bound to `spec/features/sim.feature` (`@SIM-57`) for row-order invariance
/// and fail-closed classification across BSD and Linux `ps` dialects.
mod classify_ps_process_group_probe {
    use super::arb_dialect;
    use super::*;

    proptest! {
        #[test]
        fn permutation_invariant_and_fails_closed_on_errors(
            dialect in arb_dialect(),
            exit_code in prop_oneof![Just(Some(0)), Just(Some(1)), Just(None), any::<i32>().prop_map(Some)],
            target_raw in 1u32..=4u32,
            trailing_newline in prop_oneof![Just(true), Just(true), Just(true), Just(false)],
            rows in proptest::collection::vec({
                let ordinary = prop_oneof![
                    Just(String::new()),
                    Just("   \t ".to_owned()),
                    Just("0 S".to_owned()),
                    Just("0 1 S".to_owned()),
                    (1u32..=4u32, prop_oneof![
                        Just("Z"), Just("Z+"), Just("X"), Just("X+"),
                        Just("S"), Just("R+"), Just("T"), Just("?E"),
                    ]).prop_map(|(pg, st)| format!("  {pg}  {st}  ")),
                    (1u32..=4u32, prop_oneof![Just(0u32), Just(1u32), Just(2u32)], prop_oneof![
                        Just("Z"), Just("Zsl"), Just("X"), Just("Xl"), Just("S"), Just("R+"),
                    ]).prop_map(|(pg, nlwp, st)| format!("  {pg} {nlwp} {st}  ")),
                    prop_oneof![
                        Just("42".to_owned()),
                        Just("42 S extra".to_owned()),
                        Just("42 1 S extra".to_owned()),
                        Just("PGID STAT".to_owned()),
                        Just("+42 S".to_owned()),
                        Just("+42 1 S".to_owned()),
                        Just("42 +1 S".to_owned()),
                        Just("2147483648 S".to_owned()),
                        Just("2147483648 1 S".to_owned()),
                        Just("99999999999 S".to_owned()),
                        Just("42 99999999999 S".to_owned()),
                        Just("42 Zgarbage".to_owned()),
                        Just("42 1 Zgarbage".to_owned()),
                        Just("42 Zsl".to_owned()),
                        Just("42 1 ZA".to_owned()),
                        Just("42\u{00a0}S".to_owned()),
                        Just("-1 999".to_owned()),
                    ],
                ];
                prop_oneof![
                    7 => ordinary.prop_map(|line| (line, None)),
                    1 => Just(("-1 Z".to_owned(), Some(PsDialect::BsdTwoColumn))),
                    1 => (0u32..=2).prop_map(|nlwp| {
                        (format!("4294967295 {nlwp} X"), Some(PsDialect::LinuxNlwp))
                    }),
                ]
            }, 0..=8),
        ) {
            let Some(target) = ProbePgid::try_from_u32(target_raw) else {
                return Err(TestCaseError::fail("target_raw must be valid ProbePgid"));
            };
            let build = |list: &[(String, Option<PsDialect>)]| -> String {
                let mut output =
                    list.iter().map(|(line, _)| line.as_str()).collect::<Vec<_>>().join("\n");
                if trailing_newline && !list.is_empty() {
                    output.push('\n');
                }
                output
            };
            let forward = build(&rows);
            let mut reversed_rows = rows.clone();
            reversed_rows.reverse();
            let backward = build(&reversed_rows);
            let got_fwd = classify_ps_process_group_probe(dialect, exit_code, &forward, target);
            let got_bwd = classify_ps_process_group_probe(dialect, exit_code, &backward, target);
            if trailing_newline || forward.is_empty() {
                prop_assert_eq!(&got_fwd, &got_bwd);
            }
            if exit_code != Some(0) {
                prop_assert_eq!(
                    got_fwd,
                    Err(OracleError::StateMismatch { field: "process_group_probe_error" })
                );
            } else if forward.is_empty() {
                prop_assert_eq!(
                    got_fwd,
                    Err(OracleError::StateMismatch { field: "process_group_probe_empty_output" })
                );
            } else if !forward.ends_with('\n') {
                prop_assert_eq!(
                    got_fwd,
                    Err(OracleError::StateMismatch { field: "process_group_probe_malformed_output" })
                );
            } else {
                let (mut saw_valid, mut saw_malformed, mut saw_live) = (false, false, false);
                for (line, vanished_in) in &rows {
                    if let Some(vanished_in) = vanished_in {
                        saw_valid |= *vanished_in == dialect;
                        saw_malformed |= *vanished_in != dialect;
                        continue;
                    }
                    let parts: Vec<&str> =
                        line.split([' ', '\t']).filter(|s| !s.is_empty()).collect();
                    if parts.is_empty() {
                        continue;
                    }
                    let member_state = match dialect {
                        PsDialect::BsdTwoColumn => {
                            if parts.len() != 2 {
                                saw_malformed = true;
                                continue;
                            }
                            let Some(st) = classify_ps_stat_bytes(dialect, parts[1].as_bytes()) else {
                                saw_malformed = true;
                                continue;
                            };
                            st
                        }
                        PsDialect::LinuxNlwp => {
                            if parts.len() != 3 {
                                saw_malformed = true;
                                continue;
                            }
                            let Some(nlwp) = parts[1]
                                .bytes()
                                .all(|b| b.is_ascii_digit())
                                .then(|| parts[1].parse::<u32>().ok())
                                .flatten()
                            else {
                                saw_malformed = true;
                                continue;
                            };
                            let Some(stat_state) =
                                classify_ps_stat_bytes(dialect, parts[2].as_bytes())
                            else {
                                saw_malformed = true;
                                continue;
                            };
                            let Some(st) = classify_linux_nlwp_member(stat_state, nlwp) else {
                                saw_malformed = true;
                                continue;
                            };
                            st
                        }
                    };
                    let pg_opt = parts[0]
                        .bytes()
                        .all(|b| b.is_ascii_digit())
                        .then(|| parts[0].parse::<u32>().ok())
                        .flatten()
                        .filter(|&pg| pg <= MAX_PROBE_PGID);
                    match pg_opt {
                        Some(pg) => {
                            saw_valid = true;
                            if pg == target.as_u32() && member_state == PsMemberState::Live {
                                saw_live = true;
                            }
                        }
                        None => saw_malformed = true,
                    }
                }
                let expected = if saw_malformed {
                    Err(OracleError::StateMismatch { field: "process_group_probe_malformed_output" })
                } else if !saw_valid {
                    Err(OracleError::StateMismatch { field: "process_group_probe_empty_output" })
                } else if saw_live {
                    Ok(ProcessGroupProbeStatus::Alive)
                } else {
                    Ok(ProcessGroupProbeStatus::Dead)
                };
                prop_assert_eq!(got_fwd, expected);
            }
        }

        #[test]
        fn rejects_every_malformed_row_shape_in_both_dialects(target_raw in 1u32..=MAX_PROBE_PGID) {
            let Some(target) = ProbePgid::try_from_u32(target_raw) else {
                return Err(TestCaseError::fail("target_raw must be valid ProbePgid"));
            };
            let bsd_bad = [
                format!("{target_raw} S"),
                format!("{target_raw}\n"),
                format!("{target_raw} S extra\n"),
                format!("{target_raw} Zgarbage\n"),
                format!("{target_raw} Zsl\n"),
                format!("{target_raw} Xl\n"),
                format!("+{target_raw} S\n"),
                "2147483648 S\n".to_owned(),
                "4294967295 X\n".to_owned(),
                format!("{target_raw}\u{00a0}S\n"),
            ];
            for raw in &bsd_bad {
                prop_assert_eq!(
                    classify_ps_process_group_probe(PsDialect::BsdTwoColumn, Some(0), raw, target),
                    Err(OracleError::StateMismatch { field: "process_group_probe_malformed_output" })
                );
            }
            let linux_bad = [
                format!("{target_raw} 1 S"),
                format!("{target_raw}\n"),
                format!("{target_raw} 1\n"),
                format!("{target_raw} 1 S extra\n"),
                format!("{target_raw} +1 S\n"),
                format!("{target_raw} 0 Z\n"),
                format!("{target_raw} 1 Zgarbage\n"),
                format!("{target_raw} 1 ZA\n"),
                format!("{target_raw} 1 S>\n"),
                format!("{target_raw} 1 ?E\n"),
                format!("{target_raw} 1 SX\n"),
                format!("+{target_raw} 1 S\n"),
                "2147483648 1 S\n".to_owned(),
                "-1 1 X\n".to_owned(),
                "4294967294 1 X\n".to_owned(),
                "4294967296 1 X\n".to_owned(),
            ];
            for raw in &linux_bad {
                prop_assert_eq!(
                    classify_ps_process_group_probe(PsDialect::LinuxNlwp, Some(0), raw, target),
                    Err(OracleError::StateMismatch { field: "process_group_probe_malformed_output" })
                );
            }
            // The row of a vanished process hides neither an ended nor a living group.
            for (row, expected) in [
                ("0 1 S".to_owned(), ProcessGroupProbeStatus::Dead),
                (format!("{target_raw} 1 S"), ProcessGroupProbeStatus::Alive),
            ] {
                let table = format!("{row}\n4294967295 1 X+\n");
                prop_assert_eq!(
                    classify_ps_process_group_probe(PsDialect::LinuxNlwp, Some(0), &table, target),
                    Ok(expected)
                );
            }
            // Negative control: Linux multi-threaded Zsl and Xl with nlwp > 1 MUST be Alive.
            let zsl = format!("{target_raw} 2 Zsl\n");
            prop_assert_eq!(
                classify_ps_process_group_probe(PsDialect::LinuxNlwp, Some(0), &zsl, target),
                Ok(ProcessGroupProbeStatus::Alive)
            );
            let xl = format!("{target_raw} 2 Xl\n");
            prop_assert_eq!(
                classify_ps_process_group_probe(PsDialect::LinuxNlwp, Some(0), &xl, target),
                Ok(ProcessGroupProbeStatus::Alive)
            );
            let single_z = format!("{target_raw} 1 Z\n");
            prop_assert_eq!(
                classify_ps_process_group_probe(PsDialect::LinuxNlwp, Some(0), &single_z, target),
                Ok(ProcessGroupProbeStatus::Dead)
            );
            // Exact MAX_PROBE_PGID boundary row MUST be accepted (kills `>` -> `>=`).
            let max_row = format!("{MAX_PROBE_PGID} S\n");
            prop_assert_eq!(
                classify_ps_process_group_probe(
                    PsDialect::BsdTwoColumn,
                    Some(0),
                    &max_row,
                    ProbePgid::MAX
                ),
                Ok(ProcessGroupProbeStatus::Alive)
            );
        }
    }
}

/// Bound to `spec/features/sim.feature` (`@SIM-57`) for live process-group
/// probing across live, absent, and fail-closed error paths.
#[cfg(all(feature = "adapters", unix))]
mod probe_process_group_alive {
    use proptest::prelude::*;
    use symbiote_adapter_cli::ProgramName;
    use symbiote_sim::{
        OracleError, ProbePgid, ProcessGroupProbeStatus, probe_process_group_alive,
    };

    use super::{false_bin, own_pgid, prog, true_bin};

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(2))]

        #[test]
        fn probes_live_dead_and_error_paths(use_max in any::<bool>()) {
            let Some(own) = own_pgid() else {
                return Err(TestCaseError::fail("must determine own pgid"));
            };
            let target = if use_max { ProbePgid::MAX } else { own };
            let expected = if use_max {
                ProcessGroupProbeStatus::Dead
            } else {
                ProcessGroupProbeStatus::Alive
            };
            prop_assert_eq!(probe_process_group_alive(&ProgramName::PS, target), Ok(expected));
            prop_assert_eq!(
                probe_process_group_alive(&prog("/nonexistent-symbiote-probe-ps"), own),
                Err(OracleError::StateMismatch { field: "process_group_probe_spawn" })
            );
            prop_assert_eq!(
                probe_process_group_alive(&prog("/bin/sh/not-a-dir"), own),
                Err(OracleError::StateMismatch { field: "process_group_probe_spawn" })
            );
            prop_assert_eq!(
                probe_process_group_alive(&prog("/nonexistent/wrote too much/ps"), own),
                Err(OracleError::StateMismatch { field: "process_group_probe_spawn" })
            );
            prop_assert_eq!(
                probe_process_group_alive(&false_bin(), own),
                Err(OracleError::StateMismatch { field: "process_group_probe_error" })
            );
            prop_assert_eq!(
                probe_process_group_alive(&true_bin(), own),
                Err(OracleError::StateMismatch { field: "process_group_probe_empty_output" })
            );
        }
    }
}

/// Bound to `spec/features/sim.feature` (`@SIM-57`) for bounded deadline
/// enforcement across live, absent, timeout, and error paths.
#[cfg(all(feature = "adapters", unix))]
mod probe_process_group_alive_with_timeout {
    use core::time::Duration;

    use proptest::prelude::*;
    use symbiote_adapter_cli::ProgramName;
    use symbiote_sim::{
        OracleError, ProbePgid, ProcessGroupProbeStatus, probe_process_group_alive_with_timeout,
    };

    use super::{false_bin, own_pgid, prog, true_bin};

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(2))]

        #[test]
        fn probes_deadline_live_dead_and_error_paths(use_max in any::<bool>()) {
            let Some(own) = own_pgid() else {
                return Err(TestCaseError::fail("must determine own pgid"));
            };
            let generous = Duration::from_secs(5);
            let target = if use_max { ProbePgid::MAX } else { own };
            let expected = if use_max {
                ProcessGroupProbeStatus::Dead
            } else {
                ProcessGroupProbeStatus::Alive
            };
            prop_assert_eq!(
                probe_process_group_alive_with_timeout(&ProgramName::PS, target, generous),
                Ok(expected)
            );
            prop_assert_eq!(
                probe_process_group_alive_with_timeout(&ProgramName::PS, own, Duration::ZERO),
                Err(OracleError::StateMismatch { field: "process_group_probe_timeout" })
            );
            prop_assert_eq!(
                probe_process_group_alive_with_timeout(&prog("/nonexistent-symbiote-probe-ps"), own, generous),
                Err(OracleError::StateMismatch { field: "process_group_probe_spawn" })
            );
            prop_assert_eq!(
                probe_process_group_alive_with_timeout(&prog("/bin/sh/not-a-dir"), own, generous),
                Err(OracleError::StateMismatch { field: "process_group_probe_spawn" })
            );
            prop_assert_eq!(
                probe_process_group_alive_with_timeout(
                    &prog("/nonexistent/wrote too much/ps"),
                    own,
                    generous,
                ),
                Err(OracleError::StateMismatch { field: "process_group_probe_spawn" })
            );
            prop_assert_eq!(
                probe_process_group_alive_with_timeout(&false_bin(), own, generous),
                Err(OracleError::StateMismatch { field: "process_group_probe_error" })
            );
            prop_assert_eq!(
                probe_process_group_alive_with_timeout(&true_bin(), own, generous),
                Err(OracleError::StateMismatch { field: "process_group_probe_empty_output" })
            );
        }
    }
}
