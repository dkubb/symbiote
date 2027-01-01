use core::num::NonZeroU32;
use core::str::FromStr;

use symbiote_sim::{
    HOST_PS_DIALECT, MAX_PROBE_PGID, OracleError, ProbePgid, ProcessGroupProbeStatus, PsDialect,
    PsMemberState, PsRowObservation, PsRowScanState, PsScanFailure, classify_linux_nlwp_member,
    classify_ps_process_group_probe, classify_ps_stat_bytes, classify_ps_stat_first_byte,
    is_valid_ps_stat_modifier_byte,
};
use verin::{ClosedSet as _, DomainType as _};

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

        #[test]
        fn true_only_for_alive() {
            assert!(ProcessGroupProbeStatus::Alive.is_alive());
            assert!(!ProcessGroupProbeStatus::Dead.is_alive());
        }

        #[test]
        fn closed_set_round_trips_wire_names_and_rejects_unknown() {
            assert_eq!(ProcessGroupProbeStatus::COUNT, 2);
            for (idx, &status) in ProcessGroupProbeStatus::members().iter().enumerate() {
                assert_eq!(status.index(), idx);
                assert_eq!(status.is_alive(), !status.is_dead());
                assert_eq!(ProcessGroupProbeStatus::parse(status.as_str()), Ok(status));
                assert_eq!(ProcessGroupProbeStatus::from_str(status.as_str()), Ok(status));
                assert_eq!(status.to_string(), status.as_str());
            }
            assert!(ProcessGroupProbeStatus::parse("unknown").is_err());
            assert!(ProcessGroupProbeStatus::from_str("unknown").is_err());
        }
    }

    mod is_dead {
        use super::*;

        #[test]
        fn true_only_for_dead() {
            assert!(!ProcessGroupProbeStatus::Alive.is_dead());
            assert!(ProcessGroupProbeStatus::Dead.is_dead());
        }
    }
}

mod probe_pgid {
    use super::*;

    mod as_u32 {
        use super::*;

        #[test]
        fn returns_inner_u32_across_bounds() {
            assert_eq!(ProbePgid::const_new::<1>().as_u32(), 1);
            assert_eq!(ProbePgid::const_new::<42>().as_u32(), 42);
            assert_eq!(ProbePgid::MAX.as_u32(), MAX_PROBE_PGID);
        }
    }

    mod try_from_u32 {
        use super::*;

        #[test]
        fn accepts_positive_signed_range_and_rejects_zero_and_overflow() {
            assert_eq!(ProbePgid::try_from_u32(0), None);
            assert_eq!(ProbePgid::try_from_u32(1).map(ProbePgid::as_u32), Some(1));
            assert_eq!(ProbePgid::try_from_u32(MAX_PROBE_PGID), Some(ProbePgid::MAX));
            assert_eq!(ProbePgid::try_from_u32(MAX_PROBE_PGID + 1), None);
            assert_eq!(ProbePgid::try_from_u32(u32::MAX), None);
        }

        #[test]
        fn domain_constructors_parsing_display_and_schema() {
            if let Some(nz) = NonZeroU32::new(1) {
                let parsed = ProbePgid::try_new(nz);
                assert_eq!(parsed.as_ref().map(|p| p.as_inner().get()), Ok(1));
                assert_eq!(parsed.as_ref().map(ToString::to_string).as_deref(), Ok("1"));
                assert_eq!(parsed.map(|p| p.into_inner().get()), Ok(1));
            }
            if let Some(over) = NonZeroU32::new(MAX_PROBE_PGID + 1) {
                let err = ProbePgid::try_new(over);
                assert!(err.is_err());
                if let Err(e) = err {
                    assert_ne!(e.to_string(), "");
                }
            }
            assert_eq!(ProbePgid::from_str("42").map(ProbePgid::as_u32), Ok(42));
            assert!(ProbePgid::from_str("0").is_err());
            assert!(ProbePgid::from_str("2147483648").is_err());
            assert!(ProbePgid::from_str("not-a-pgid").is_err());
            let _schema = ProbePgid::schema();
        }
    }
}

mod ps_dialect {
    use super::*;

    #[test]
    fn closed_set_round_trips_wire_names_host_dialect_and_rejects_unknown() {
        assert_eq!(PsDialect::COUNT, 2);
        for (idx, &dialect) in PsDialect::members().iter().enumerate() {
            assert_eq!(dialect.index(), idx);
            assert_eq!(PsDialect::parse(dialect.as_str()), Ok(dialect));
            assert_eq!(PsDialect::from_str(dialect.as_str()), Ok(dialect));
            assert_eq!(dialect.to_string(), dialect.as_str());
        }
        assert!(PsDialect::parse("unknown").is_err());
        assert!(PsDialect::from_str("unknown").is_err());
        #[cfg(target_os = "linux")]
        assert_eq!(HOST_PS_DIALECT, PsDialect::LinuxNlwp);
        #[cfg(not(target_os = "linux"))]
        assert_eq!(HOST_PS_DIALECT, PsDialect::BsdTwoColumn);
    }

    #[cfg(feature = "adapters")]
    mod command_args {
        use super::*;

        #[test]
        fn uses_separate_output_flags_for_each_dialect() {
            assert_eq!(
                PsDialect::BsdTwoColumn.command_args().as_slice(),
                ["-e", "-o", "pgid=", "-o", "stat="]
            );
            assert_eq!(
                PsDialect::LinuxNlwp.command_args().as_slice(),
                ["-e", "-o", "pgid=", "-o", "nlwp=", "-o", "stat="]
            );
        }
    }
}

mod ps_row_scan_state {
    use super::*;

    mod step {
        use super::*;

        #[test]
        fn preserves_commutativity_live_dominance_and_malformed_absorption() {
            let live = PsRowObservation::TargetMember(PsMemberState::Live);
            let ended = PsRowObservation::TargetMember(PsMemberState::Ended);
            let other = PsRowObservation::OtherRow;
            let bad = PsRowObservation::Malformed;
            for (init, obs, want) in [
                (PsRowScanState::Empty, other, PsRowScanState::NoLiveMembers),
                (PsRowScanState::Empty, ended, PsRowScanState::NoLiveMembers),
                (PsRowScanState::Empty, live, PsRowScanState::LiveMemberSeen),
                (PsRowScanState::Empty, bad, PsRowScanState::Malformed),
                (PsRowScanState::NoLiveMembers, other, PsRowScanState::NoLiveMembers),
                (PsRowScanState::NoLiveMembers, ended, PsRowScanState::NoLiveMembers),
                (PsRowScanState::NoLiveMembers, live, PsRowScanState::LiveMemberSeen),
                (PsRowScanState::NoLiveMembers, bad, PsRowScanState::Malformed),
                (PsRowScanState::LiveMemberSeen, other, PsRowScanState::LiveMemberSeen),
                (PsRowScanState::LiveMemberSeen, ended, PsRowScanState::LiveMemberSeen),
                (PsRowScanState::LiveMemberSeen, live, PsRowScanState::LiveMemberSeen),
                (PsRowScanState::LiveMemberSeen, bad, PsRowScanState::Malformed),
                (PsRowScanState::Malformed, other, PsRowScanState::Malformed),
                (PsRowScanState::Malformed, ended, PsRowScanState::Malformed),
                (PsRowScanState::Malformed, live, PsRowScanState::Malformed),
                (PsRowScanState::Malformed, bad, PsRowScanState::Malformed),
            ] {
                assert_eq!(init.step(obs), want);
            }
        }
    }

    mod finish {
        use super::*;

        #[test]
        fn maps_each_scan_state_to_exact_status_or_failure() {
            assert_eq!(PsRowScanState::LiveMemberSeen.finish(), Ok(ProcessGroupProbeStatus::Alive));
            assert_eq!(PsRowScanState::NoLiveMembers.finish(), Ok(ProcessGroupProbeStatus::Dead));
            assert_eq!(PsRowScanState::Empty.finish(), Err(PsScanFailure::EmptyOutput));
            assert_eq!(PsRowScanState::Malformed.finish(), Err(PsScanFailure::MalformedOutput));
        }

        #[test]
        fn closed_set_round_trips_scan_state_and_failure_names() {
            assert_eq!(PsRowScanState::COUNT, 4);
            for (idx, &state) in PsRowScanState::members().iter().enumerate() {
                assert_eq!(state.index(), idx);
                assert_eq!(PsRowScanState::parse(state.as_str()), Ok(state));
                assert_eq!(PsRowScanState::from_str(state.as_str()), Ok(state));
                assert_eq!(state.to_string(), state.as_str());
            }
            assert!(PsRowScanState::parse("unknown").is_err());
            assert!(PsRowScanState::from_str("unknown").is_err());

            assert_eq!(PsScanFailure::COUNT, 2);
            for (idx, &failure) in PsScanFailure::members().iter().enumerate() {
                assert_eq!(failure.index(), idx);
                assert_eq!(PsScanFailure::parse(failure.as_str()), Ok(failure));
                assert_eq!(PsScanFailure::from_str(failure.as_str()), Ok(failure));
                assert_eq!(failure.to_string(), failure.as_str());
            }
            assert!(PsScanFailure::parse("unknown").is_err());
            assert!(PsScanFailure::from_str("unknown").is_err());
        }
    }
}

mod classify_ps_stat_first_byte {
    use super::*;

    #[test]
    fn closed_set_round_trips_member_state_names() {
        assert_eq!(PsMemberState::COUNT, 2);
        for (idx, &state) in PsMemberState::members().iter().enumerate() {
            assert_eq!(state.index(), idx);
            assert_eq!(PsMemberState::parse(state.as_str()), Ok(state));
            assert_eq!(PsMemberState::from_str(state.as_str()), Ok(state));
            assert_eq!(state.to_string(), state.as_str());
        }
        assert!(PsMemberState::parse("unknown").is_err());
        assert!(PsMemberState::from_str("unknown").is_err());
    }

    #[test]
    fn classifies_every_byte_across_ended_live_and_invalid_boundaries() {
        for byte in 0u8..=u8::MAX {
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
            assert_eq!(classify_ps_stat_first_byte(byte), expected, "byte={byte:#04x}");
        }
    }
}

mod is_valid_ps_stat_modifier_byte {
    use super::*;

    #[test]
    fn enforces_dialect_specific_bsd_and_linux_modifier_sets() {
        for byte in 0u8..=u8::MAX {
            let expected_bsd = matches!(
                byte,
                b'+' | b'<' | b'>' | b'A' | b'E' | b'L' | b'N' | b'S' | b'V' | b'W' | b'X' | b's'
            );
            let expected_linux = matches!(byte, b'+' | b'<' | b'L' | b'N' | b'l' | b's');
            assert_eq!(
                is_valid_ps_stat_modifier_byte(PsDialect::BsdTwoColumn, byte),
                expected_bsd,
                "bsd byte={byte:#04x}"
            );
            assert_eq!(
                is_valid_ps_stat_modifier_byte(PsDialect::LinuxNlwp, byte),
                expected_linux,
                "linux byte={byte:#04x}"
            );
        }
    }
}

mod classify_linux_nlwp_member {
    use super::*;

    #[test]
    fn treats_multithreaded_zombie_as_live_and_rejects_zero_threads() {
        assert_eq!(classify_linux_nlwp_member(PsMemberState::Ended, 0), None);
        assert_eq!(classify_linux_nlwp_member(PsMemberState::Live, 0), None);
        assert_eq!(classify_linux_nlwp_member(PsMemberState::Ended, 1), Some(PsMemberState::Ended));
        assert_eq!(classify_linux_nlwp_member(PsMemberState::Ended, 2), Some(PsMemberState::Live));
        assert_eq!(
            classify_linux_nlwp_member(PsMemberState::Ended, u32::MAX),
            Some(PsMemberState::Live)
        );
        assert_eq!(classify_linux_nlwp_member(PsMemberState::Live, 1), Some(PsMemberState::Live));
        assert_eq!(classify_linux_nlwp_member(PsMemberState::Live, 4), Some(PsMemberState::Live));
    }
}

mod classify_ps_stat_bytes {
    use super::*;

    #[test]
    fn validates_leading_code_and_dialect_specific_modifiers_rejecting_junk() {
        for (raw, expected_bsd, expected_linux) in [
            (b"".as_slice(), None, None),
            (b"Z", Some(PsMemberState::Ended), Some(PsMemberState::Ended)),
            (b"Z+", Some(PsMemberState::Ended), Some(PsMemberState::Ended)),
            (b"Zsl", None, Some(PsMemberState::Ended)),
            (b"ZA", Some(PsMemberState::Ended), None),
            (b"X", Some(PsMemberState::Ended), Some(PsMemberState::Ended)),
            (b"X+", Some(PsMemberState::Ended), Some(PsMemberState::Ended)),
            (b"Xl", None, Some(PsMemberState::Ended)),
            (b"S", Some(PsMemberState::Live), Some(PsMemberState::Live)),
            (b"R+", Some(PsMemberState::Live), Some(PsMemberState::Live)),
            (b"S<s", Some(PsMemberState::Live), Some(PsMemberState::Live)),
            (b"SNs+", Some(PsMemberState::Live), Some(PsMemberState::Live)),
            (b"Ssl+", None, Some(PsMemberState::Live)),
            (b"RWNA", Some(PsMemberState::Live), None),
            (b"T", Some(PsMemberState::Live), Some(PsMemberState::Live)),
            (b"t", Some(PsMemberState::Live), Some(PsMemberState::Live)),
            (b"U+", Some(PsMemberState::Live), Some(PsMemberState::Live)),
            (b"D", Some(PsMemberState::Live), Some(PsMemberState::Live)),
            (b"I<", Some(PsMemberState::Live), Some(PsMemberState::Live)),
            (b"P", Some(PsMemberState::Live), Some(PsMemberState::Live)),
            (b"SX", Some(PsMemberState::Live), None),
            (b"S>", Some(PsMemberState::Live), None),
            (b"SS", Some(PsMemberState::Live), None),
            (b"SV", Some(PsMemberState::Live), None),
            (b"SW", Some(PsMemberState::Live), None),
            (b"?E", Some(PsMemberState::Live), None),
            (b"?+", Some(PsMemberState::Live), Some(PsMemberState::Live)),
            (b"Zgarbage", None, None),
            (b"STAT", None, None),
            (b"S!~", None, None),
            (b"1S", None, None),
            (b"+S", None, None),
            (b"S\x20", None, None),
            (b"S\x00", None, None),
            (b"S\x7f", None, None),
            ("S\u{00e9}".as_bytes(), None, None),
        ] {
            assert_eq!(
                classify_ps_stat_bytes(PsDialect::BsdTwoColumn, raw),
                expected_bsd,
                "bsd raw={raw:?}"
            );
            assert_eq!(
                classify_ps_stat_bytes(PsDialect::LinuxNlwp, raw),
                expected_linux,
                "linux raw={raw:?}"
            );
        }
    }
}

#[cfg(all(feature = "adapters", unix))]
mod classify_probe_helper_error {
    use symbiote_adapter_cli::ProbeHelperError;
    use symbiote_sim::{OracleError, classify_probe_helper_error};

    #[test]
    fn maps_every_typed_helper_error_variant_exhaustively() {
        for &err in ProbeHelperError::members() {
            let expected_field = match err {
                ProbeHelperError::TimedOut => "process_group_probe_timeout",
                ProbeHelperError::SpawnFailed => "process_group_probe_spawn",
                ProbeHelperError::OutputLimitExceeded => "process_group_probe_output_limit",
                ProbeHelperError::HelperLimitExceeded => "process_group_probe_helper_limit",
                ProbeHelperError::IoFailed => "process_group_probe_io",
            };
            assert_eq!(
                classify_probe_helper_error(err),
                OracleError::StateMismatch { field: expected_field }
            );
        }
    }
}

/// Bound to `spec/features/sim.feature` (`@SIM-57`) for BSD/macOS and Linux
/// process-table classification, multi-threaded `Zsl`, absent/other/vanished
/// rows, and fail-closed malformed/empty/error precedence.
mod classify_ps_process_group_probe {
    use super::*;

    #[test]
    fn handles_bsd_two_column_dialect_and_strict_rejections() {
        let target = ProbePgid::const_new::<42>();

        // Non-zero or signaled exit always fails closed for both dialects.
        for dialect in PsDialect::members() {
            assert_eq!(
                classify_ps_process_group_probe(*dialect, Some(1), "42 S\n", target),
                Err(OracleError::StateMismatch { field: "process_group_probe_error" })
            );
            assert_eq!(
                classify_ps_process_group_probe(*dialect, None, "42 S\n", target),
                Err(OracleError::StateMismatch { field: "process_group_probe_error" })
            );
            for empty in ["", "\n", "   \n\t\n"] {
                assert_eq!(
                    classify_ps_process_group_probe(*dialect, Some(0), empty, target),
                    Err(OracleError::StateMismatch { field: "process_group_probe_empty_output" })
                );
            }
        }

        // BSD / macOS two-column dialect.
        for dead in ["  1 Ss\n 42 Z\n", "42 Z+\n42 X\n42 X+\n", "0 S\n-1 Z\n99 R+\n"] {
            assert_eq!(
                classify_ps_process_group_probe(PsDialect::BsdTwoColumn, Some(0), dead, target),
                Ok(ProcessGroupProbeStatus::Dead)
            );
        }
        for alive in ["42 Z\n42 S\n", "42 R+\n42 Z+\n", "\n  42   T  \n", "2147483647 S\n42 ?+\n"] {
            assert_eq!(
                classify_ps_process_group_probe(PsDialect::BsdTwoColumn, Some(0), alive, target),
                Ok(ProcessGroupProbeStatus::Alive)
            );
        }
        for bad in [
            "42 S",                 // missing trailing newline
            "42 S\n43 Z",           // truncated final line
            "42\n",                 // missing stat column
            "42 S extra\n",         // extra column
            "42 1 S\n",             // Linux 3-column output under BSD dialect
            "PGID STAT\n42 S\n",    // header line
            "+42 S\n",              // plus-prefixed PGID
            "-2 S\n42 S\n",         // negative PGID != -1
            "2147483648 S\n42 S\n", // PGID > MAX_PROBE_PGID
            "4294967295 S\n",       // u32::MAX > MAX_PROBE_PGID
            "99999999999 S\n",      // u32 overflow
            "42 999\n42 S\n",       // numeric stat
            "-1 999\n",             // invalid stat even with -1 PGID
            "42 Zgarbage\n",        // junk modifier tail
            "42 Zsl\n",             // Linux-only `l` modifier under BSD dialect
            "42 Xl\n",              // Linux-only `l` modifier on X under BSD dialect
            "42 Ssl+\n",            // Linux-only `l` modifier on live stat under BSD dialect
            "42 STAT\n",            // header-like stat token
            "42\u{00a0}S\n",        // non-ASCII NBSP separator
            "42 S\u{00a0}\n",       // trailing NBSP
            "42 S\r\n",             // CR in stat
            "42 S\nbad_row\n",      // malformed row beside live member
        ] {
            assert_eq!(
                classify_ps_process_group_probe(PsDialect::BsdTwoColumn, Some(0), bad, target),
                Err(OracleError::StateMismatch { field: "process_group_probe_malformed_output" }),
                "bsd bad={bad:?}"
            );
        }
    }

    #[test]
    fn handles_linux_nlwp_dialect_multithreaded_zsl_and_strict_rejections() {
        let target = ProbePgid::const_new::<42>();

        // Multi-threaded `Zsl` (main thread exited while worker thread runs) MUST be Alive.
        assert_eq!(
            classify_ps_process_group_probe(PsDialect::LinuxNlwp, Some(0), "42 2 Zsl\n", target),
            Ok(ProcessGroupProbeStatus::Alive)
        );
        assert_eq!(
            classify_ps_process_group_probe(
                PsDialect::LinuxNlwp,
                Some(0),
                "42 1 Z\n4294967295 1 X+\n42 3 Xl\n",
                target,
            ),
            Ok(ProcessGroupProbeStatus::Alive)
        );
        for dead in [
            "1 1 Ss\n42 1 Z\n",
            "42 1 Z+\n42 1 X\n",
            "0 1 I<\n4294967295 1 Z\n99 4 Ssl+\n",
            "4294967295 1 X+\n",
            "4294967295 0 X\n",
            "2147483647 2 Zsl\n",
        ] {
            assert_eq!(
                classify_ps_process_group_probe(PsDialect::LinuxNlwp, Some(0), dead, target),
                Ok(ProcessGroupProbeStatus::Dead),
                "linux dead={dead:?}"
            );
        }
        for bad in [
            "42 1 S",                 // missing trailing newline
            "42\n",                   // only 1 column
            "42 1\n",                 // only 2 columns
            "42 S\n",                 // BSD 2-column output under Linux dialect
            "42 1 S extra\n",         // 4 columns
            "42 0 Z\n",               // zero threads
            "42 +1 S\n",              // plus-prefixed nlwp
            "42 99999999999 S\n",     // u32 overflow nlwp
            "42 1 Zgarbage\n",        // junk stat modifier
            "42 1 ZA\n",              // BSD-only `A` modifier under Linux dialect
            "42 1 S>\n",              // BSD-only `>` modifier under Linux dialect
            "42 1 ?E\n",              // BSD-only `E` modifier under Linux dialect
            "42 1 SS\n",              // BSD-only `S` modifier under Linux dialect
            "42 1 SV\n",              // BSD-only `V` modifier under Linux dialect
            "42 1 SW\n",              // BSD-only `W` modifier under Linux dialect
            "42 1 SX\n",              // BSD-only `X` modifier under Linux dialect
            "+42 1 S\n",              // plus-prefixed PGID
            "2147483648 1 S\n",       // PGID > MAX_PROBE_PGID
            "42\u{00a0}1\u{00a0}S\n", // non-ASCII NBSP
            "-1 1 X\n",               // signed PGID on Linux
            "4294967294 1 X\n",       // just below the vanished PGID
            "4294967296 1 X\n",       // just above the vanished PGID
            "4294967295 +0 X\n",      // invalid nlwp on a vanished row
            "4294967295 0 XA\n",      // invalid stat on a vanished row
            "4294967295 0 X extra\n", // extra column on a vanished row
        ] {
            assert_eq!(
                classify_ps_process_group_probe(PsDialect::LinuxNlwp, Some(0), bad, target),
                Err(OracleError::StateMismatch { field: "process_group_probe_malformed_output" }),
                "linux bad={bad:?}"
            );
        }
    }
}

/// Bound to `spec/features/sim.feature` (`@SIM-57`) for live process-group
/// probing and fail-closed helper error handling.
#[cfg(all(feature = "adapters", unix))]
mod probe_process_group_alive {
    use symbiote_adapter_cli::ProgramName;
    use symbiote_sim::{
        OracleError, ProbePgid, ProcessGroupProbeStatus, probe_process_group_alive,
    };

    use super::{false_bin, own_pgid, prog, true_bin};

    #[test]
    fn reports_live_self_group_dead_unused_group_and_fails_closed_on_errors() {
        let own = own_pgid();
        assert!(own.is_some());
        if let Some(pgid) = own {
            assert_eq!(
                probe_process_group_alive(&ProgramName::PS, pgid),
                Ok(ProcessGroupProbeStatus::Alive)
            );
            assert_eq!(
                probe_process_group_alive(&ProgramName::PS, ProbePgid::MAX),
                Ok(ProcessGroupProbeStatus::Dead)
            );
            assert_eq!(
                probe_process_group_alive(&prog("/nonexistent-symbiote-probe-ps"), pgid),
                Err(OracleError::StateMismatch { field: "process_group_probe_spawn" })
            );
            assert_eq!(
                probe_process_group_alive(&prog("/bin/sh/not-a-dir"), pgid),
                Err(OracleError::StateMismatch { field: "process_group_probe_spawn" })
            );
            assert_eq!(
                probe_process_group_alive(&prog("/nonexistent/wrote too much/ps"), pgid),
                Err(OracleError::StateMismatch { field: "process_group_probe_spawn" })
            );
            assert_eq!(
                probe_process_group_alive(&false_bin(), pgid),
                Err(OracleError::StateMismatch { field: "process_group_probe_error" })
            );
            assert_eq!(
                probe_process_group_alive(&true_bin(), pgid),
                Err(OracleError::StateMismatch { field: "process_group_probe_empty_output" })
            );
        }
    }
}

/// Bound to `spec/features/sim.feature` (`@SIM-57`) for bounded deadline
/// enforcement and fail-closed error reporting.
#[cfg(all(feature = "adapters", unix))]
mod probe_process_group_alive_with_timeout {
    use core::time::Duration;

    use symbiote_adapter_cli::ProgramName;
    use symbiote_sim::{
        OracleError, ProbePgid, ProcessGroupProbeStatus, probe_process_group_alive_with_timeout,
    };

    use super::{false_bin, own_pgid, prog, true_bin};

    #[test]
    fn enforces_deadline_and_classifies_live_dead_and_errors() {
        let own = own_pgid();
        assert!(own.is_some());
        if let Some(pgid) = own {
            let generous = Duration::from_secs(5);
            assert_eq!(
                probe_process_group_alive_with_timeout(&ProgramName::PS, pgid, generous),
                Ok(ProcessGroupProbeStatus::Alive)
            );
            assert_eq!(
                probe_process_group_alive_with_timeout(&ProgramName::PS, ProbePgid::MAX, generous),
                Ok(ProcessGroupProbeStatus::Dead)
            );
            assert_eq!(
                probe_process_group_alive_with_timeout(&ProgramName::PS, pgid, Duration::ZERO),
                Err(OracleError::StateMismatch { field: "process_group_probe_timeout" })
            );
            assert_eq!(
                probe_process_group_alive_with_timeout(
                    &prog("/nonexistent-symbiote-probe-ps"),
                    pgid,
                    generous,
                ),
                Err(OracleError::StateMismatch { field: "process_group_probe_spawn" })
            );
            assert_eq!(
                probe_process_group_alive_with_timeout(&prog("/bin/sh/not-a-dir"), pgid, generous),
                Err(OracleError::StateMismatch { field: "process_group_probe_spawn" })
            );
            assert_eq!(
                probe_process_group_alive_with_timeout(
                    &prog("/nonexistent/wrote too much/ps"),
                    pgid,
                    generous,
                ),
                Err(OracleError::StateMismatch { field: "process_group_probe_spawn" })
            );
            assert_eq!(
                probe_process_group_alive_with_timeout(&false_bin(), pgid, generous),
                Err(OracleError::StateMismatch { field: "process_group_probe_error" })
            );
            assert_eq!(
                probe_process_group_alive_with_timeout(&true_bin(), pgid, generous),
                Err(OracleError::StateMismatch { field: "process_group_probe_empty_output" })
            );
        }
    }
}
