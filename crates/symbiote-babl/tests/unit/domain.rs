use alloc::format;
use alloc::string::String;
use core::borrow::Borrow;
use core::fmt::Display;
use core::str::FromStr;

use verin::Predicate as _;

use symbiote_babl::{
    ClaimStatus, CrateName, FormatVersion, GitOid, GitOidError, GitSha1, GitSha256, HumanVerdict,
    LeadingLowercaseAscii, LeadingLowercaseError, MAX_SIGNAL_SUMMARY_BYTES, MutantSpec,
    PreventionLayer, RationaleText, RequirementTag, RequirementTagDigits, RequirementTagError,
    RequirementTagPrefix, RuleId, SignalSource, SignalSummary, UnsupportedFormatVersion,
    WorkStratum,
};

#[test]
fn format_version_decode_wire_accepts_v1_and_fails_closed_otherwise() {
    assert_eq!(FormatVersion::decode_wire(1), Ok(FormatVersion::V1));
    assert_eq!(FormatVersion::CURRENT, FormatVersion::V1);
    assert_eq!(FormatVersion::V1.as_inner().get(), 1);
    assert_eq!(FormatVersion::decode_wire(0), Err(UnsupportedFormatVersion { found: 0 }));
    assert_eq!(FormatVersion::decode_wire(2), Err(UnsupportedFormatVersion { found: 2 }));
    assert_eq!(
        FormatVersion::decode_wire(u8::MAX),
        Err(UnsupportedFormatVersion { found: u8::MAX })
    );
    assert_eq!(FormatVersion::from_str("1"), Ok(FormatVersion::V1));
    assert!(FormatVersion::from_str("0").is_err());
    assert!(FormatVersion::from_str("2").is_err());
    assert!(FormatVersion::from_str("abc").is_err());
    assert!(format!("{}", UnsupportedFormatVersion { found: 9 }).contains('9'));
}

#[test]
fn closed_sets_wire_round_trip_and_classifications_hold() {
    let strata = [WorkStratum::L4, WorkStratum::L3, WorkStratum::L2, WorkStratum::L1];
    let expected_ranks = [4u8, 3, 2, 1];
    for (idx, (&s, &r)) in strata.iter().zip(expected_ranks.iter()).enumerate() {
        assert_eq!(s.rank(), r);
        assert_eq!(WorkStratum::parse(s.as_str()), Ok(s));
        for (jdx, &other) in strata.iter().enumerate() {
            assert_eq!(s.is_higher_than(other), idx < jdx);
        }
    }

    let statuses = [
        ClaimStatus::Observed,
        ClaimStatus::Inferred,
        ClaimStatus::Proposed,
        ClaimStatus::Accepted,
        ClaimStatus::Contested,
        ClaimStatus::Superseded,
        ClaimStatus::Rejected,
    ];
    for &st in &statuses {
        assert_eq!(ClaimStatus::parse(st.as_str()), Ok(st));
        assert_eq!(st.is_terminal(), matches!(st, ClaimStatus::Superseded | ClaimStatus::Rejected));
        assert_eq!(st.is_raw_observation(), st == ClaimStatus::Observed);
        assert_eq!(
            st.requires_human_ruling(),
            matches!(st, ClaimStatus::Accepted | ClaimStatus::Superseded | ClaimStatus::Rejected)
        );
    }
    assert!(ClaimStatus::Observed.can_transition_to(ClaimStatus::Inferred));
    assert!(!ClaimStatus::Observed.can_transition_to(ClaimStatus::Accepted));
    assert!(!ClaimStatus::Superseded.can_transition_to(ClaimStatus::Proposed));

    let layers = [
        PreventionLayer::TypeShape,
        PreventionLayer::BoundaryProof,
        PreventionLayer::DeterministicTool,
        PreventionLayer::Evaluation,
        PreventionLayer::Guidance,
    ];
    let layer_ranks = [5u8, 4, 3, 2, 1];
    for (idx, (&l, &r)) in layers.iter().zip(layer_ranks.iter()).enumerate() {
        assert_eq!(l.strength_rank(), r);
        assert_eq!(PreventionLayer::parse(l.as_str()), Ok(l));
        for (jdx, &other) in layers.iter().enumerate() {
            assert_eq!(l.is_stronger_than(other), idx < jdx);
            assert_eq!(l.can_supersede(other), idx <= jdx);
        }
    }

    let sources = [
        SignalSource::DstSweep,
        SignalSource::DstCov,
        SignalSource::DstMutants,
        SignalSource::SoftLimit,
        SignalSource::RunPlanTelemetry,
        SignalSource::StaticVerify,
        SignalSource::CrossReview,
        SignalSource::CleanRoomRebuildDrill,
        SignalSource::HumanRuling,
    ];
    for &src in &sources {
        assert_eq!(SignalSource::parse(src.as_str()), Ok(src));
        assert_eq!(src.is_human(), src == SignalSource::HumanRuling);
        assert_eq!(src.is_automated(), src != SignalSource::HumanRuling);
        assert_eq!(src.allows_status(ClaimStatus::Accepted), src.is_human());
        assert_eq!(src.allows_status(ClaimStatus::Observed), src.is_automated());
    }

    let verdicts = [
        (HumanVerdict::Accepted, ClaimStatus::Accepted, true),
        (HumanVerdict::Modified, ClaimStatus::Accepted, true),
        (HumanVerdict::Superseded, ClaimStatus::Superseded, true),
        (HumanVerdict::Rejected, ClaimStatus::Rejected, true),
        (HumanVerdict::Contested, ClaimStatus::Contested, false),
        (HumanVerdict::Deferred, ClaimStatus::Proposed, false),
    ];
    for (v, expected_st, decisive) in verdicts {
        assert_eq!(HumanVerdict::parse(v.as_str()), Ok(v));
        assert_eq!(v.resulting_claim_status(), expected_st);
        assert_eq!(v.is_decisive(), decisive);
    }
}

mod human_verdict {
    use super::*;

    mod resulting_claim_status {
        use super::*;

        #[test]
        fn maps_all_six_verdicts_to_expected_claim_statuses() {
            assert_eq!(HumanVerdict::Accepted.resulting_claim_status(), ClaimStatus::Accepted);
            assert_eq!(HumanVerdict::Modified.resulting_claim_status(), ClaimStatus::Accepted);
            assert_eq!(HumanVerdict::Superseded.resulting_claim_status(), ClaimStatus::Superseded);
            assert_eq!(HumanVerdict::Rejected.resulting_claim_status(), ClaimStatus::Rejected);
            assert_eq!(HumanVerdict::Contested.resulting_claim_status(), ClaimStatus::Contested);
            assert_eq!(HumanVerdict::Deferred.resulting_claim_status(), ClaimStatus::Proposed);
        }
    }

    mod is_decisive {
        use super::*;

        #[test]
        fn classifies_decisive_and_non_decisive_verdicts() {
            assert!(HumanVerdict::Accepted.is_decisive());
            assert!(HumanVerdict::Modified.is_decisive());
            assert!(HumanVerdict::Superseded.is_decisive());
            assert!(HumanVerdict::Rejected.is_decisive());
            assert!(!HumanVerdict::Contested.is_decisive());
            assert!(!HumanVerdict::Deferred.is_decisive());
        }
    }
}

#[test]
fn git_oid_normalizes_sha1_and_sha256_and_rejects_invalid_inputs() {
    let sha1_raw = format!("  {}  ", "A1b2c3d4e5".repeat(4));
    let sha1 = GitOid::try_new(&sha1_raw);
    assert!(sha1.is_ok());
    if let Ok(oid) = sha1 {
        assert_eq!(oid.as_str(), "a1b2c3d4e5".repeat(4));
        assert!(oid.is_sha1());
        assert!(!oid.is_sha256());
        assert_eq!(format!("{oid}"), oid.as_str());
        assert_eq!(GitOid::from_str(oid.as_str()), Ok(oid.clone()));
        assert_eq!(GitOid::try_from(String::from(oid.as_str())), Ok(oid.clone()));
        #[cfg(feature = "serde")]
        {
            let json = serde_json::to_string(&oid);
            assert!(json.is_ok());
            if let Ok(encoded) = json {
                assert_eq!(serde_json::from_str::<GitOid>(&encoded).ok(), Some(oid));
            }
        }
    }

    let sha256_raw = "0123456789ABCDEF".repeat(4);
    let sha256 = GitOid::try_new(&sha256_raw);
    assert!(sha256.is_ok());
    if let Ok(oid) = sha256 {
        assert_eq!(oid.as_str(), "0123456789abcdef".repeat(4));
        assert!(!oid.is_sha1());
        assert!(oid.is_sha256());
        assert_eq!(GitOid::from_str(oid.as_str()), Ok(oid.clone()));
        assert_eq!(oid.clone(), oid);
    }

    assert_eq!(GitOid::try_new("abc"), Err(GitOidError::InvalidLength { len: 3 }));
    assert_eq!(GitOid::try_new("a".repeat(39)), Err(GitOidError::InvalidLength { len: 39 }));
    assert_eq!(GitOid::try_new("a".repeat(41)), Err(GitOidError::InvalidLength { len: 41 }));
    assert_eq!(GitOid::try_new("a".repeat(63)), Err(GitOidError::InvalidLength { len: 63 }));
    assert_eq!(GitOid::try_new("a".repeat(65)), Err(GitOidError::InvalidLength { len: 65 }));
    assert_eq!(GitOid::from_str(&"a".repeat(41)), Err(GitOidError::InvalidLength { len: 41 }));
    assert_eq!(GitOid::try_new("g".repeat(40)), Err(GitOidError::InvalidHex));
    assert_eq!(GitOid::try_new("z".repeat(64)), Err(GitOidError::InvalidHex));
    assert!(GitSha1::try_new("a".repeat(40)).is_ok());
    assert!(GitSha256::try_new("f".repeat(64)).is_ok());
    #[cfg(feature = "serde")]
    {
        assert!(serde_json::from_str::<GitOid>("\"not-a-sha\"").is_err());
        assert!(serde_json::from_str::<GitOid>("123").is_err());
    }
}

mod git_oid {
    use super::*;

    mod try_new {
        use super::*;

        #[test]
        fn normalizes_valid_sha1_and_sha256_and_rejects_invalid_lengths_and_hex() {
            let s1 = "a1b2c3d4e5".repeat(4);
            let s2 = "0123456789abcdef".repeat(4);
            assert_eq!(
                GitOid::try_new(format!("  {}  ", s1.to_ascii_uppercase()))
                    .map(|o| String::from(o.as_str())),
                Ok(s1)
            );
            assert_eq!(
                GitOid::try_new(format!(" {} ", s2.to_ascii_uppercase()))
                    .map(|o| String::from(o.as_str())),
                Ok(s2)
            );
            for len in [0usize, 39, 41, 63, 65] {
                assert_eq!(
                    GitOid::try_new("a".repeat(len)),
                    Err(GitOidError::InvalidLength { len })
                );
            }
            assert_eq!(GitOid::try_new("g".repeat(40)), Err(GitOidError::InvalidHex));
            assert_eq!(GitOid::try_new("z".repeat(64)), Err(GitOidError::InvalidHex));
        }
    }

    mod as_str {
        use super::*;

        #[test]
        fn returns_canonical_lowercase_hex_for_sha1_and_sha256() {
            let s1 = "a".repeat(40);
            let s2 = "b".repeat(64);
            assert_eq!(GitOid::try_new(&s1).map(|o| String::from(o.as_str())), Ok(s1));
            assert_eq!(GitOid::try_new(&s2).map(|o| String::from(o.as_str())), Ok(s2));
        }
    }

    mod is_sha1 {
        use super::*;

        #[test]
        fn classifies_sha1_vs_sha256() {
            assert_eq!(GitOid::try_new("a".repeat(40)).map(|o| o.is_sha1()), Ok(true));
            assert_eq!(GitOid::try_new("a".repeat(64)).map(|o| o.is_sha1()), Ok(false));
        }
    }

    mod is_sha256 {
        use super::*;

        #[test]
        fn classifies_sha256_vs_sha1() {
            assert_eq!(GitOid::try_new("a".repeat(40)).map(|o| o.is_sha256()), Ok(false));
            assert_eq!(GitOid::try_new("a".repeat(64)).map(|o| o.is_sha256()), Ok(true));
        }
    }

    mod from_str {
        use super::*;

        #[test]
        fn parses_valid_and_rejects_invalid_lengths() {
            assert_eq!(
                GitOid::from_str(&"a".repeat(40)).map(|o| String::from(o.as_str())),
                Ok("a".repeat(40))
            );
            assert_eq!(
                GitOid::from_str(&"b".repeat(64)).map(|o| String::from(o.as_str())),
                Ok("b".repeat(64))
            );
            assert_eq!(
                GitOid::from_str(&"a".repeat(39)),
                Err(GitOidError::InvalidLength { len: 39 })
            );
            assert_eq!(
                GitOid::from_str(&"a".repeat(41)),
                Err(GitOidError::InvalidLength { len: 41 })
            );
            assert_eq!(
                GitOid::from_str(&"a".repeat(63)),
                Err(GitOidError::InvalidLength { len: 63 })
            );
            assert_eq!(
                GitOid::from_str(&"a".repeat(65)),
                Err(GitOidError::InvalidLength { len: 65 })
            );
        }
    }

    mod clone {
        use super::*;

        #[test]
        fn clones_both_sha1_and_sha256_variants() {
            if let Ok(s1) = GitOid::try_new("a".repeat(40)) {
                assert_eq!(s1.clone(), s1);
            }
            if let Ok(s2) = GitOid::try_new("b".repeat(64)) {
                assert_eq!(s2.clone(), s2);
            }
        }
    }
}

#[test]
fn requirement_tag_crate_name_and_text_domains_enforce_bounds() {
    let tag = RequirementTag::parse("  @BABL-01  ");
    assert!(tag.is_ok());
    if let Ok(parsed) = tag {
        assert_eq!(parsed.prefix().as_str(), "BABL");
        assert_eq!(parsed.digits().as_str(), "01");
        assert_eq!(format!("{parsed}"), "@BABL-01");
        let p = RequirementTagPrefix::try_new(String::from("BABL"));
        let d = RequirementTagDigits::try_new(String::from("01"));
        if let (Ok(p), Ok(d)) = (p, d) {
            assert_eq!(RequirementTag::from_parts(p, d), parsed);
        }
        #[cfg(feature = "serde")]
        {
            let json = serde_json::to_string(&parsed);
            assert_eq!(json.as_deref().ok(), Some("\"@BABL-01\""));
            assert_eq!(serde_json::from_str::<RequirementTag>("\"@BABL-01\"").ok(), Some(parsed));
        }
    }
    assert_eq!(RequirementTag::parse("BABL-01"), Err(RequirementTagError::MissingAtPrefix));
    assert_eq!(RequirementTag::parse("@BABL01"), Err(RequirementTagError::MissingSeparator));
    assert_eq!(RequirementTag::parse("@babl-01"), Err(RequirementTagError::InvalidPrefix));
    assert_eq!(RequirementTag::parse("@BABL-xx"), Err(RequirementTagError::InvalidDigits));
    #[cfg(feature = "serde")]
    {
        assert!(serde_json::from_str::<RequirementTag>("\"bad-tag\"").is_err());
        assert!(serde_json::from_str::<RequirementTag>("123").is_err());
    }

    assert_eq!(LeadingLowercaseAscii::check("symbiote-babl"), Ok(()));
    assert_eq!(LeadingLowercaseAscii::check("-bad"), Err(LeadingLowercaseError));
    assert_eq!(LeadingLowercaseAscii::check(""), Err(LeadingLowercaseError));
    assert!(CrateName::try_new(String::from(" symbiote-babl ")).is_ok());
    assert!(CrateName::try_new(String::from("-leading-dash")).is_err());
    assert!(CrateName::try_new(String::from("9leading-digit")).is_err());

    assert!(RuleId::try_new(String::from("clippy::unwrap_used")).is_ok());
    assert!(RuleId::try_new(String::from("   ")).is_err());
    assert!(SignalSummary::try_new(String::from("Bounded summary line")).is_ok());
    assert!(SignalSummary::try_new(String::from("line1\nline2")).is_err());
    assert!(RationaleText::try_new(String::from("Multi-line\nrationale")).is_ok());
    assert!(RationaleText::try_new(String::new()).is_err());
    assert!(MutantSpec::try_new(String::from("src/lib.rs:10:5 replace == with !=")).is_ok());
    assert!(MutantSpec::try_new(String::from("bad\nmutant")).is_err());
}

fn oracle_sanitize_lossy(raw: &str) -> Option<String> {
    let mut out = String::new();
    for ch in raw.chars() {
        if ch.is_control() || ch == ' ' {
            if out.is_empty() {
                continue;
            }
            if out.len() < MAX_SIGNAL_SUMMARY_BYTES {
                out.push(' ');
            } else {
                break;
            }
        } else if ch.is_ascii() {
            if out.len() < MAX_SIGNAL_SUMMARY_BYTES {
                out.push(ch);
            } else {
                break;
            }
        } else {
            let esc: String = ch.escape_unicode().collect();
            if out.len() + esc.len() <= MAX_SIGNAL_SUMMARY_BYTES {
                out.push_str(&esc);
            } else {
                break;
            }
        }
    }
    let trimmed = out.trim_end_matches(' ');
    if trimmed.is_empty() { None } else { Some(String::from(trimmed)) }
}

#[test]
fn signal_summary_preserves_verin_domain_traits_bounds_and_serde_cap() {
    fn assert_domain_traits<T>()
    where
        T: Borrow<str>
            + for<'a> TryFrom<&'a str>
            + TryFrom<String>
            + verin::Value
            + verin::DomainType<Raw = String>
            + AsRef<str>
            + Display
            + FromStr,
    {
    }
    assert_domain_traits::<SignalSummary>();
    assert_eq!(core::mem::size_of::<SignalSummary>(), core::mem::size_of::<String>());
    assert_eq!(core::mem::align_of::<SignalSummary>(), core::mem::align_of::<String>());

    let trimmed = SignalSummary::try_new(String::from(" \t\n\r\x0c hello ~ \x0c\r\n\t "));
    assert_eq!(trimmed.as_ref().map(SignalSummary::as_str), Ok("hello ~"));
    if let Ok(ref summary) = trimmed {
        let borrowed: &str = summary.borrow();
        assert_eq!(borrowed, "hello ~");
        assert_eq!(summary.as_ref(), "hello ~");
        assert_eq!(format!("{summary}"), "hello ~");
        assert_eq!(summary.as_inner().as_str(), "hello ~");
        assert_eq!(summary.clone().into_inner(), "hello ~");
    }

    assert_eq!(
        SignalSummary::try_from(" from ref ").as_ref().map(SignalSummary::as_str),
        Ok("from ref")
    );
    assert_eq!(
        SignalSummary::try_from(String::from(" from owned ")).as_ref().map(SignalSummary::as_str),
        Ok("from owned")
    );
    assert_eq!(
        SignalSummary::from_str(" from str ").as_ref().map(SignalSummary::as_str),
        Ok("from str")
    );

    // Exact 512-byte acceptance boundary and 513-byte rejection boundary.
    let max_str = "a".repeat(MAX_SIGNAL_SUMMARY_BYTES);
    let max_ok = SignalSummary::try_new(max_str.clone());
    assert_eq!(max_ok.as_ref().map(SignalSummary::as_str), Ok(max_str.as_str()));
    assert!(SignalSummary::try_new("a".repeat(MAX_SIGNAL_SUMMARY_BYTES + 1)).is_err());
    assert!(SignalSummary::try_new(String::from(" \t\n\r\x0c ")).is_err());
    assert!(SignalSummary::try_new(String::from("ab\x1fcd")).is_err());
    assert!(SignalSummary::try_new(String::from("ab\x7fcd")).is_err());
    let non_ascii_err = SignalSummary::try_new(String::from("café"));
    assert!(non_ascii_err.is_err());
    if let Err(err) = non_ascii_err {
        let rendered = format!("{err}");
        assert!(rendered.contains("byte offset 3"), "unexpected error: {rendered}");
    }

    #[cfg(feature = "serde")]
    {
        #[verin::model]
        #[derive(Debug, Clone, PartialEq, Eq)]
        struct LabeledSummaryWrapper {
            summary: SignalSummary,
        }

        fn assert_serde_verin_traits<T>()
        where
            T: verin::WireInjective
                + verin::NonNullWire
                + for<'de> verin::__private::DeserializeLabeled<'de>,
        {
        }
        assert_serde_verin_traits::<SignalSummary>();
        if let Ok(summary) = trimmed {
            assert_eq!(serde_json::to_string(&summary).ok().as_deref(), Some("\"hello ~\""));
            assert_eq!(
                serde_json::from_str::<SignalSummary>("\"hello ~\"").ok(),
                Some(summary.clone())
            );
            assert_eq!(
                serde_json::from_str::<LabeledSummaryWrapper>(r#"{"summary":"hello ~"}"#)
                    .ok()
                    .map(|w| w.summary().clone()),
                Some(summary)
            );
        }
        let labeled_err = serde_json::from_str::<LabeledSummaryWrapper>(r#"{"summary":"café"}"#);
        assert!(labeled_err.is_err());
        if let Err(err) = labeled_err {
            assert!(
                format!("{err}").contains("summary"),
                "expected labeled field name in error: {err}"
            );
        }
        assert!(serde_json::from_str::<SignalSummary>("\"café\"").is_err());
        assert!(serde_json::from_str::<SignalSummary>("123").is_err());
        // Preserve verin::serde_caps 576-byte wire deserialization cap (576 accepted, 577 rejected).
        let over_cap = format!("\"{}ok\"", " ".repeat(575));
        assert!(serde_json::from_str::<SignalSummary>(&over_cap).is_err());
        let within_cap = format!("\"{}ok\"", " ".repeat(574));
        assert_eq!(
            serde_json::from_str::<SignalSummary>(&within_cap)
                .ok()
                .as_ref()
                .map(SignalSummary::as_str),
            Some("ok")
        );
    }
}

mod signal_summary {
    use super::*;

    mod try_from_lossy {
        use super::*;

        #[test]
        fn escapes_all_unicode_widths_controls_and_never_splits_escapes_at_512_bytes() {
            // Blank and control-only inputs return None (C0, DEL, C1 including U+0085 and U+009F).
            assert_eq!(SignalSummary::try_from_lossy(""), None);
            assert_eq!(SignalSummary::try_from_lossy(" \x00\x1f\x7f\u{80}\u{85}\u{9f} "), None);

            // Exact 512-byte printable-ASCII acceptance boundary.
            let exact_512 = "a".repeat(MAX_SIGNAL_SUMMARY_BYTES);
            assert_eq!(
                SignalSummary::try_from_lossy(&exact_512).as_ref().map(SignalSummary::as_str),
                Some(exact_512.as_str())
            );

            // Leading spaces/controls skipped even when exceeding 512 bytes.
            let leading_blanks = format!("{}ok", " ".repeat(600));
            assert_eq!(
                SignalSummary::try_from_lossy(&leading_blanks).as_ref().map(SignalSummary::as_str),
                Some("ok")
            );

            // Every Unicode escape width boundary (2..=6 hex digits) and hex nibbles 0..=f.
            let samples = [
                "\u{a0}",
                "\u{e9}",
                "\u{ff}",
                "\u{100}",
                "\u{fff}",
                "\u{1000}",
                "\u{2500}",
                "\u{3478}",
                "\u{ffff}",
                "\u{10000}",
                "\u{1f600}",
                "\u{fffff}",
                "\u{100000}",
                "\u{10abcd}",
                "\u{10ffff}",
                "╭── café │ 😀 \t\u{85} ──╯",
            ];
            for sample in samples {
                let got = SignalSummary::try_from_lossy(sample);
                let expected = oracle_sanitize_lossy(sample);
                assert_eq!(got.as_ref().map(|s| String::from(s.as_str())), expected);
            }

            // Boundary lengths right around 512 bytes never split any escape sequence.
            for ch in ['é', '\u{100}', '─', '😀', '\u{10ffff}'] {
                let esc_len = ch.escape_unicode().count();
                for prefix_len in
                    (MAX_SIGNAL_SUMMARY_BYTES - esc_len - 1)..=MAX_SIGNAL_SUMMARY_BYTES
                {
                    let raw = format!("{}{ch}Z", "a".repeat(prefix_len));
                    let got = SignalSummary::try_from_lossy(&raw);
                    let expected = oracle_sanitize_lossy(&raw);
                    assert_eq!(got.as_ref().map(|s| String::from(s.as_str())), expected);
                    if let Some(ref s) = got {
                        assert!(s.as_str().len() <= MAX_SIGNAL_SUMMARY_BYTES);
                        if prefix_len + esc_len <= MAX_SIGNAL_SUMMARY_BYTES {
                            assert!(s.as_str().contains(&ch.escape_unicode().collect::<String>()));
                        } else {
                            assert_eq!(s.as_str(), "a".repeat(prefix_len));
                        }
                    }
                }
            }

            // Trailing spaces before a non-fitting escape or at exact 512 bytes trim cleanly.
            let trailing_before_esc = format!("{}   é", "a".repeat(508));
            assert_eq!(
                SignalSummary::try_from_lossy(&trailing_before_esc)
                    .as_ref()
                    .map(SignalSummary::as_str),
                Some("a".repeat(508).as_str())
            );
            let space_at_512 = format!("{} b", "a".repeat(512));
            assert_eq!(
                SignalSummary::try_from_lossy(&space_at_512).as_ref().map(SignalSummary::as_str),
                Some("a".repeat(512).as_str())
            );
        }
    }

    mod from_lossy_with_fallback {
        use super::*;

        #[test]
        fn always_returns_valid_summary_across_primary_fallback_and_default() {
            let primary = SignalSummary::from_lossy_with_fallback("café ─ 😀", "fallback");
            assert_eq!(primary.as_str(), "caf\\u{e9} \\u{2500} \\u{1f600}");

            let used_fb = SignalSummary::from_lossy_with_fallback(" \t\n\u{85} ", "fb ─");
            assert_eq!(used_fb.as_str(), "fb \\u{2500}");

            let used_default = SignalSummary::from_lossy_with_fallback(" \x07 ", "\t\r\n");
            assert_eq!(used_default.as_str(), "empty summary");
        }
    }
}
