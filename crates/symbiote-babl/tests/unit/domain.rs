use alloc::format;
use alloc::string::String;
use core::str::FromStr as _;

use verin::Predicate as _;

use symbiote_babl::{
    ClaimStatus, CrateName, FormatVersion, GitOid, GitOidError, GitSha1, GitSha256, HumanVerdict,
    LeadingLowercaseAscii, LeadingLowercaseError, MutantSpec, PreventionLayer, RationaleText,
    RequirementTag, RequirementTagDigits, RequirementTagError, RequirementTagPrefix, RuleId,
    SignalSource, SignalSummary, UnsupportedFormatVersion, WorkStratum,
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
