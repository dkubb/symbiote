//! Integration scenarios binding `spec/features/babl.feature` `@BABL-*` tags.

use symbiote_babl::{
    ClaimStatus, CrateName, FormatVersion, GitOid, GitOidError, HumanVerdict, MutantSpec,
    PreventionLayer, RationaleText, RequirementTag, RequirementTagError, RuleId, SignalSource,
    SignalSummary, UnsupportedFormatVersion, WorkStratum, check_claim_transition,
    check_human_verdict_status, check_layer_supersedes, check_source_allows_status,
};

/// @BABL-01
#[test]
fn babl_01_closed_sets_and_domain_wrappers_enforce_bounds_and_wire_values() {
    assert_eq!(FormatVersion::decode_wire(1), Ok(FormatVersion::CURRENT));
    assert_eq!(FormatVersion::decode_wire(0), Err(UnsupportedFormatVersion { found: 0 }));
    assert_eq!(FormatVersion::decode_wire(2), Err(UnsupportedFormatVersion { found: 2 }));

    for &s in WorkStratum::members() {
        assert_eq!(WorkStratum::parse(s.as_str()), Ok(s));
    }
    for &c in ClaimStatus::members() {
        assert_eq!(ClaimStatus::parse(c.as_str()), Ok(c));
    }
    for &p in PreventionLayer::members() {
        assert_eq!(PreventionLayer::parse(p.as_str()), Ok(p));
    }
    for &src in SignalSource::members() {
        assert_eq!(SignalSource::parse(src.as_str()), Ok(src));
    }
    for &v in HumanVerdict::members() {
        assert_eq!(HumanVerdict::parse(v.as_str()), Ok(v));
    }

    assert!(GitOid::try_new("a".repeat(40)).is_ok());
    assert!(GitOid::try_new("b".repeat(64)).is_ok());
    assert_eq!(GitOid::try_new("c".repeat(50)), Err(GitOidError::InvalidLength { len: 50 }));
    assert_eq!(GitOid::try_new("z".repeat(40)), Err(GitOidError::InvalidHex));

    assert!(RequirementTag::parse("@BABL-01").is_ok());
    assert_eq!(RequirementTag::parse("BABL-01"), Err(RequirementTagError::MissingAtPrefix));
    assert!(CrateName::try_new(String::from("symbiote-babl")).is_ok());
    assert!(CrateName::try_new(String::from("-symbiote")).is_err());
    assert!(RuleId::try_new(String::from("babl:rule-1")).is_ok());
    assert!(SignalSummary::try_new(String::from("Valid summary")).is_ok());
    assert!(RationaleText::try_new(String::from("Valid rationale")).is_ok());
    assert!(MutantSpec::try_new(String::from("src/lib.rs:1:1 mutant")).is_ok());
}

/// @BABL-02
#[test]
fn babl_02_claim_lifecycle_blocks_terminal_exits_and_raw_auto_acceptance() {
    for &next in ClaimStatus::members() {
        assert!(!check_claim_transition(ClaimStatus::Superseded, next));
        assert!(!check_claim_transition(ClaimStatus::Rejected, next));
        assert!(!check_claim_transition(next, next));
    }
    assert!(!check_claim_transition(ClaimStatus::Observed, ClaimStatus::Accepted));

    for &src in SignalSource::members() {
        if src.is_automated() {
            assert!(!check_source_allows_status(src, ClaimStatus::Accepted));
            assert!(!check_source_allows_status(src, ClaimStatus::Superseded));
            assert!(!check_source_allows_status(src, ClaimStatus::Rejected));
        } else {
            assert!(!check_source_allows_status(src, ClaimStatus::Observed));
            assert!(!check_source_allows_status(src, ClaimStatus::Inferred));
            for &v in HumanVerdict::members() {
                assert!(check_source_allows_status(src, check_human_verdict_status(v)));
            }
        }
    }
}

/// @BABL-03
#[test]
fn babl_03_work_stratum_and_prevention_layer_ordering_and_supersession() {
    let strata = [WorkStratum::L4, WorkStratum::L3, WorkStratum::L2, WorkStratum::L1];
    for (i, &a) in strata.iter().enumerate() {
        for (j, &b) in strata.iter().enumerate() {
            assert_eq!(a.is_higher_than(b), i < j);
        }
    }

    let layers = [
        PreventionLayer::TypeShape,
        PreventionLayer::BoundaryProof,
        PreventionLayer::DeterministicTool,
        PreventionLayer::Evaluation,
        PreventionLayer::Guidance,
    ];
    for (i, &a) in layers.iter().enumerate() {
        for (j, &b) in layers.iter().enumerate() {
            assert_eq!(a.is_stronger_than(b), i < j);
            assert_eq!(check_layer_supersedes(a, b), i <= j);
        }
    }
}
