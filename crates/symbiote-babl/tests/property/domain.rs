use alloc::format;
use alloc::string::String;
use core::borrow::Borrow as _;
use core::str::FromStr as _;

use proptest::prelude::*;
use verin::Predicate as _;

use symbiote_babl::{
    ClaimStatus, CrateName, FormatVersion, GitOid, GitOidError, HumanVerdict,
    LeadingLowercaseAscii, LeadingLowercaseError, MAX_SIGNAL_SUMMARY_BYTES, MutantSpec,
    PreventionLayer, RationaleText, RequirementTag, RequirementTagError, RuleId, SignalSource,
    SignalSummary, UnsupportedFormatVersion, WorkStratum,
};

fn arb_work_stratum() -> impl Strategy<Value = WorkStratum> {
    prop::sample::select(WorkStratum::members())
}

fn arb_claim_status() -> impl Strategy<Value = ClaimStatus> {
    prop::sample::select(ClaimStatus::members())
}

fn arb_prevention_layer() -> impl Strategy<Value = PreventionLayer> {
    prop::sample::select(PreventionLayer::members())
}

fn arb_signal_source() -> impl Strategy<Value = SignalSource> {
    prop::sample::select(SignalSource::members())
}

fn arb_human_verdict() -> impl Strategy<Value = HumanVerdict> {
    prop::sample::select(HumanVerdict::members())
}

fn arb_git_oid_str() -> impl Strategy<Value = String> {
    prop_oneof!["[0-9a-f]{40}", "[0-9a-f]{64}"]
}

proptest! {
    #[test]
    fn format_version_decode_wire_accepts_up_to_current(
        raw in prop_oneof![
            Just(0u8),
            Just(FormatVersion::CURRENT.as_inner().get()),
            Just(FormatVersion::CURRENT.as_inner().get() + 1),
            any::<u8>(),
        ]
    ) {
        let current = FormatVersion::CURRENT.as_inner().get();
        for candidate in [raw, current, current + 1] {
            let decoded = FormatVersion::decode_wire(candidate);
            let candidate_str = format!("{candidate}");
            if (1..=current).contains(&candidate) {
                let Ok(ver) = decoded else {
                    return Err(TestCaseError::fail(format!(
                        "expected Ok for format_version {candidate}, got {decoded:?}"
                    )));
                };
                prop_assert_eq!(ver.as_inner().get(), candidate);
                if candidate == current {
                    prop_assert_eq!(ver, FormatVersion::CURRENT);
                }
                prop_assert_eq!(FormatVersion::from_str(&candidate_str), Ok(ver));
            } else {
                prop_assert_eq!(decoded, Err(UnsupportedFormatVersion { found: candidate }));
                prop_assert!(FormatVersion::from_str(&candidate_str).is_err());
            }
        }
        prop_assert!(FormatVersion::from_str("abc").is_err());
    }

    #[test]
    fn work_stratum_and_prevention_layer_satisfy_strict_total_order_axioms(
        s_a in arb_work_stratum(),
        s_b in arb_work_stratum(),
        s_c in arb_work_stratum(),
        p_a in arb_prevention_layer(),
        p_b in arb_prevention_layer(),
        p_c in arb_prevention_layer(),
    ) {
        prop_assert_eq!(WorkStratum::parse(s_a.as_str()), Ok(s_a));
        prop_assert!(!s_a.is_higher_than(s_a));
        prop_assert!(s_a == s_b || s_a.is_higher_than(s_b) ^ s_b.is_higher_than(s_a));
        if s_a.is_higher_than(s_b) && s_b.is_higher_than(s_c) {
            prop_assert!(s_a.is_higher_than(s_c));
        }

        prop_assert_eq!(PreventionLayer::parse(p_a.as_str()), Ok(p_a));
        prop_assert!(!p_a.is_stronger_than(p_a));
        prop_assert!(p_a == p_b || p_a.is_stronger_than(p_b) ^ p_b.is_stronger_than(p_a));
        if p_a.is_stronger_than(p_b) && p_b.is_stronger_than(p_c) {
            prop_assert!(p_a.is_stronger_than(p_c));
        }
        prop_assert!(p_a.can_supersede(p_a));
        prop_assert_eq!(p_a.can_supersede(p_b), p_a.strength_rank() >= p_b.strength_rank());
    }

    #[test]
    fn claim_status_signal_source_and_human_verdict_satisfy_authorization_invariants(
        cur in arb_claim_status(),
        next in arb_claim_status(),
        src in arb_signal_source(),
        verdict in arb_human_verdict(),
    ) {
        prop_assert_eq!(ClaimStatus::parse(cur.as_str()), Ok(cur));
        prop_assert_eq!(SignalSource::parse(src.as_str()), Ok(src));
        prop_assert_eq!(HumanVerdict::parse(verdict.as_str()), Ok(verdict));

        prop_assert_eq!(src.is_human(), !src.is_automated());
        if cur.is_terminal() || cur == next {
            prop_assert!(!cur.can_transition_to(next));
        }
        if cur.is_raw_observation() && next == ClaimStatus::Accepted {
            prop_assert!(!cur.can_transition_to(next));
        }
        if src.is_automated() && next.requires_human_ruling() {
            prop_assert!(!src.allows_status(next));
        }
        let resulting = verdict.resulting_claim_status();
        prop_assert!(SignalSource::HumanRuling.allows_status(resulting));
        prop_assert_eq!(
            verdict.is_decisive(),
            matches!(
                verdict,
                HumanVerdict::Accepted
                    | HumanVerdict::Modified
                    | HumanVerdict::Superseded
                    | HumanVerdict::Rejected
            )
        );
    }

    #[test]
    fn git_oid_round_trips_valid_sha1_and_sha256_and_rejects_bad_lengths_and_hex(
        oid_raw in arb_git_oid_str(),
        bad_len in prop_oneof![0usize..40, 41usize..64, 65usize..80],
        bad_is_sha256 in any::<bool>(),
    ) {
        let parsed = GitOid::try_new(&oid_raw);
        prop_assert!(parsed.is_ok());
        if let Ok(oid) = parsed {
            let canonical = oid.as_str();
            prop_assert_eq!(oid.is_sha1(), canonical.len() == 40);
            prop_assert_eq!(oid.is_sha256(), canonical.len() == 64);
            prop_assert_eq!(format!("{oid}"), canonical);
            prop_assert_eq!(GitOid::from_str(canonical), Ok(oid.clone()));
            prop_assert_eq!(&oid.clone(), &oid);

            let padded_upper = format!("  {}  ", canonical.to_ascii_uppercase());
            prop_assert_eq!(GitOid::try_new(&padded_upper), Ok(oid.clone()));
            prop_assert_eq!(GitOid::try_from(String::from(canonical)), Ok(oid.clone()));

            #[cfg(feature = "serde")]
            {
                let encoded = serde_json::to_string(&oid);
                prop_assert!(encoded.is_ok());
                if let Ok(json) = encoded {
                    prop_assert_eq!(serde_json::from_str::<GitOid>(&json).ok(), Some(oid));
                }
                prop_assert!(serde_json::from_str::<GitOid>("\"not-hex\"").is_err());
                prop_assert!(serde_json::from_str::<GitOid>("123").is_err());
            }
        }

        let wrong_len = "a".repeat(bad_len);
        prop_assert_eq!(GitOid::try_new(&wrong_len), Err(GitOidError::InvalidLength { len: bad_len }));
        prop_assert_eq!(GitOid::from_str(&wrong_len), Err(GitOidError::InvalidLength { len: bad_len }));
        let bad_hex = if bad_is_sha256 { "g".repeat(64) } else { "g".repeat(40) };
        prop_assert_eq!(GitOid::try_new(&bad_hex), Err(GitOidError::InvalidHex));
    }
}

mod git_oid {
    use super::*;

    mod try_new {
        use super::*;

        proptest! {
            #[test]
            fn normalizes_sha1_or_sha256_and_rejects_bad_lengths_and_hex(
                raw in arb_git_oid_str(),
                bad_len in prop_oneof![0usize..40, 41usize..64, 65usize..80],
                bad_is_sha256 in any::<bool>(),
            ) {
                let padded_upper = format!("  {}  ", raw.to_ascii_uppercase());
                let parsed = GitOid::try_new(&padded_upper);
                prop_assert!(parsed.is_ok());
                if let Ok(oid) = parsed {
                    prop_assert_eq!(oid.as_str(), raw.as_str());
                    prop_assert_eq!(oid.is_sha1(), raw.len() == 40);
                    prop_assert_eq!(oid.is_sha256(), raw.len() == 64);
                }
                let wrong = "a".repeat(bad_len);
                prop_assert_eq!(
                    GitOid::try_new(&wrong),
                    Err(GitOidError::InvalidLength { len: bad_len })
                );
                let bad_hex = if bad_is_sha256 { "g".repeat(64) } else { "g".repeat(40) };
                prop_assert_eq!(GitOid::try_new(&bad_hex), Err(GitOidError::InvalidHex));
            }
        }
    }

    mod as_str {
        use super::*;

        proptest! {
            #[test]
            fn returns_exact_canonical_hex(raw in arb_git_oid_str()) {
                let parsed = GitOid::try_new(&raw);
                prop_assert!(parsed.is_ok());
                if let Ok(oid) = parsed {
                    prop_assert_eq!(oid.as_str(), raw.as_str());
                }
            }
        }
    }

    mod is_sha1 {
        use super::*;

        proptest! {
            #[test]
            fn matches_40_byte_length(raw in arb_git_oid_str()) {
                if let Ok(oid) = GitOid::try_new(&raw) {
                    prop_assert_eq!(oid.is_sha1(), raw.len() == 40);
                }
            }
        }
    }

    mod is_sha256 {
        use super::*;

        proptest! {
            #[test]
            fn matches_64_byte_length(raw in arb_git_oid_str()) {
                if let Ok(oid) = GitOid::try_new(&raw) {
                    prop_assert_eq!(oid.is_sha256(), raw.len() == 64);
                }
            }
        }
    }

    mod from_str {
        use super::*;

        proptest! {
            #[test]
            fn matches_try_new_for_valid_and_invalid(
                valid in arb_git_oid_str(),
                bad_len in prop_oneof![0usize..40, 41usize..64, 65usize..80],
            ) {
                prop_assert_eq!(GitOid::from_str(&valid), GitOid::try_new(&valid));
                let bad = "a".repeat(bad_len);
                prop_assert_eq!(GitOid::from_str(&bad), Err(GitOidError::InvalidLength { len: bad_len }));
            }
        }
    }

    mod clone {
        use super::*;

        proptest! {
            #[test]
            fn preserves_value_and_variant(raw in arb_git_oid_str()) {
                if let Ok(oid) = GitOid::try_new(&raw) {
                    prop_assert_eq!(oid.clone(), oid);
                }
            }
        }
    }
}

proptest! {

    #[test]
    fn requirement_tag_and_crate_name_round_trip_and_reject_malformed(
        prefix in "[A-Z]{1,12}",
        digits in "[0-9]{1,8}",
        crate_raw in "[a-z][a-z0-9_-]{0,20}",
        rule_raw in "[A-Za-z0-9_.:/-]{1,24}",
        summary_raw in "[A-Za-z0-9][A-Za-z0-9 _.-]{0,31}",
    ) {
        let tag_str = format!("@{prefix}-{digits}");
        let parsed_tag = RequirementTag::parse(&format!(" {tag_str} "));
        prop_assert!(parsed_tag.is_ok());
        if let Ok(tag) = parsed_tag {
            prop_assert_eq!(format!("{tag}"), tag_str);
            prop_assert_eq!(
                RequirementTag::from_parts(tag.prefix().clone(), tag.digits().clone()),
                tag.clone()
            );
            #[cfg(feature = "serde")]
            {
                let encoded = serde_json::to_string(&tag);
                prop_assert!(encoded.is_ok());
                if let Ok(json) = encoded {
                    prop_assert_eq!(serde_json::from_str::<RequirementTag>(&json).ok(), Some(tag));
                }
                prop_assert!(serde_json::from_str::<RequirementTag>("\"bad\"").is_err());
                prop_assert!(serde_json::from_str::<RequirementTag>("123").is_err());
            }
        }

        prop_assert_eq!(RequirementTag::parse("NOAT-01"), Err(RequirementTagError::MissingAtPrefix));
        prop_assert_eq!(RequirementTag::parse("@NOSEP"), Err(RequirementTagError::MissingSeparator));
        prop_assert_eq!(RequirementTag::parse("@low-01"), Err(RequirementTagError::InvalidPrefix));
        prop_assert_eq!(RequirementTag::parse("@BABL-zz"), Err(RequirementTagError::InvalidDigits));

        let cn = CrateName::try_new(crate_raw);
        prop_assert!(cn.is_ok());
        if let Ok(name) = cn {
            prop_assert_eq!(LeadingLowercaseAscii::check(name.as_str()), Ok(()));
        }
        prop_assert_eq!(LeadingLowercaseAscii::check("-dash"), Err(LeadingLowercaseError));
        prop_assert!(RuleId::try_new(rule_raw).is_ok());
        prop_assert!(SignalSummary::try_new(summary_raw.clone()).is_ok());
        prop_assert!(RationaleText::try_new(summary_raw.clone()).is_ok());
        prop_assert!(MutantSpec::try_new(summary_raw).is_ok());
    }
}

#[cfg(feature = "proptest")]
proptest! {
    #[test]
    fn arbitrary_feature_impls_produce_valid_git_oids_and_tags(
        oid in any::<GitOid>(),
        tag in any::<RequirementTag>(),
        summary in any::<SignalSummary>(),
    ) {
        prop_assert_eq!(GitOid::try_new(oid.as_str()), Ok(oid));
        prop_assert_eq!(RequirementTag::parse(&format!("{tag}")), Ok(tag));
        prop_assert_eq!(SignalSummary::try_new(String::from(summary.as_str())), Ok(summary));
    }
}

fn oracle_sanitize_lossy_prop(raw: &str) -> Option<String> {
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

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]

    #[test]
    fn signal_summary_try_new_accepts_512_byte_boundary_and_rejects_invalid(
        body in "[ -~]{1,32}",
        pad_left in "[ \t\n\r\x0c]{0,4}",
        pad_right in "[ \t\n\r\x0c]{0,4}",
        bad_byte in prop_oneof![Just('\x00'), Just('\x1f'), Just('\x7f'), Just('é')],
    ) {
        let raw = format!("{pad_left}{body}{pad_right}");
        let trimmed = raw.trim_ascii();
        let res = SignalSummary::try_new(raw.clone());
        if trimmed.is_empty() {
            prop_assert!(res.is_err());
        } else {
            prop_assert_eq!(res.as_ref().map(SignalSummary::as_str), Ok(trimmed));
            if let Ok(valid) = res {
                let borrowed: &str = valid.borrow();
                prop_assert_eq!(borrowed, trimmed);
                prop_assert_eq!(SignalSummary::from_str(&raw), Ok(valid.clone()));
                prop_assert_eq!(SignalSummary::try_from(raw.as_str()), Ok(valid.clone()));
                prop_assert_eq!(SignalSummary::try_from(raw.clone()), Ok(valid.clone()));
                prop_assert_eq!(valid.as_ref(), trimmed);
                prop_assert_eq!(format!("{valid}"), trimmed);
                prop_assert_eq!(valid.as_inner().as_str(), trimmed);
                #[cfg(feature = "serde")]
                {
                    let json = serde_json::to_string(&valid).ok();
                    prop_assert!(json.is_some());
                    if let Some(j) = json {
                        prop_assert_eq!(serde_json::from_str::<SignalSummary>(&j).ok(), Some(valid.clone()));
                    }
                }
                prop_assert_eq!(valid.into_inner(), trimmed);
            }
        }

        // Exact 512-byte acceptance boundary and 513-byte rejection boundary.
        let exact_512 = "a".repeat(MAX_SIGNAL_SUMMARY_BYTES);
        let exact_512_res = SignalSummary::try_new(exact_512.clone());
        prop_assert_eq!(exact_512_res.as_ref().map(SignalSummary::as_str), Ok(exact_512.as_str()));
        let over = "a".repeat(MAX_SIGNAL_SUMMARY_BYTES + 1);
        prop_assert!(SignalSummary::try_new(over).is_err());

        let bad_raw = format!("x{bad_byte}y");
        prop_assert!(SignalSummary::try_new(bad_raw).is_err());
        prop_assert!(SignalSummary::from_str("").is_err());
        prop_assert!(SignalSummary::try_from(String::new()).is_err());
        #[cfg(feature = "serde")]
        {
            prop_assert!(serde_json::from_str::<SignalSummary>("\"café\"").is_err());
            prop_assert!(serde_json::from_str::<SignalSummary>("123").is_err());
            let over_cap = format!("\"{}ok\"", " ".repeat(575));
            prop_assert!(serde_json::from_str::<SignalSummary>(&over_cap).is_err());
            let within_cap = format!("\"{}ok\"", " ".repeat(574));
            let within_cap_ok = serde_json::from_str::<SignalSummary>(&within_cap).ok();
            prop_assert_eq!(within_cap_ok.as_ref().map(SignalSummary::as_str), Some("ok"));
        }
    }
}

mod signal_summary {
    use super::*;

    mod try_from_lossy {
        use super::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(64))]

            #[test]
            fn matches_escape_before_truncate_oracle_for_arbitrary_unicode(
                raw in prop_oneof![
                    any::<String>(),
                    "[ \t\n\r\u{85}\u{9f}]{0,8}",
                    (500usize..=514, prop::sample::select(vec!['a', ' ', 'é', '\u{100}', '─', '😀', '\u{10ffff}']))
                        .prop_map(|(n, ch)| format!("{}{ch}Z", "a".repeat(n))),
                ]
            ) {
                let got = SignalSummary::try_from_lossy(&raw);
                let expected = oracle_sanitize_lossy_prop(&raw);
                prop_assert_eq!(got.as_ref().map(|s| String::from(s.as_str())), expected);
                if let Some(summary) = got {
                    let s = summary.as_str();
                    prop_assert!(!s.is_empty() && s.len() <= MAX_SIGNAL_SUMMARY_BYTES);
                    prop_assert!(s.bytes().all(|b| (0x20..=0x7E).contains(&b)));
                    prop_assert!(!s.starts_with(' ') && !s.ends_with(' '));
                    prop_assert_eq!(SignalSummary::try_new(String::from(s)), Ok(summary));
                }

                // Exact 512-byte acceptance boundary.
                let exact_512 = "a".repeat(MAX_SIGNAL_SUMMARY_BYTES);
                let exact_512_lossy = SignalSummary::try_from_lossy(&exact_512);
                prop_assert_eq!(
                    exact_512_lossy.as_ref().map(SignalSummary::as_str),
                    Some(exact_512.as_str())
                );

                // Deterministic coverage of all 5 Unicode escape width branches and nibbles 0..=f.
                let wide = " \x00\u{a0}\u{e9}\u{ff}\u{100}\u{fff}\u{1000}\u{2500}\u{3478}\u{ffff}\u{10000}\u{1f600}\u{fffff}\u{100000}\u{10abcd}\u{10ffff} ";
                prop_assert_eq!(
                    SignalSummary::try_from_lossy(wide).as_ref().map(|s| String::from(s.as_str())),
                    oracle_sanitize_lossy_prop(wide)
                );
                let boundary_space = format!("{}   é", "a".repeat(508));
                let boundary_got = SignalSummary::try_from_lossy(&boundary_space);
                let expected_508 = "a".repeat(508);
                prop_assert_eq!(
                    boundary_got.as_ref().map(SignalSummary::as_str),
                    Some(expected_508.as_str())
                );
                let ascii_cut = format!("{} b", "a".repeat(512));
                let ascii_got = SignalSummary::try_from_lossy(&ascii_cut);
                let expected_512 = "a".repeat(512);
                prop_assert_eq!(
                    ascii_got.as_ref().map(SignalSummary::as_str),
                    Some(expected_512.as_str())
                );
            }
        }
    }

    mod from_lossy_with_fallback {
        use super::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(64))]

            #[test]
            fn always_produces_valid_signal_summary_for_any_unicode_inputs(
                raw in prop_oneof![any::<String>(), Just(String::from(" \t\n\u{85} "))],
                fallback in prop_oneof![any::<String>(), Just(String::from(" \x07 "))],
            ) {
                let summary = SignalSummary::from_lossy_with_fallback(&raw, &fallback);
                let s = summary.as_str();
                prop_assert!(!s.is_empty() && s.len() <= MAX_SIGNAL_SUMMARY_BYTES);
                prop_assert!(s.bytes().all(|b| (0x20..=0x7E).contains(&b)));
                prop_assert!(!s.starts_with(' ') && !s.ends_with(' '));
                let expected = oracle_sanitize_lossy_prop(&raw)
                    .or_else(|| oracle_sanitize_lossy_prop(&fallback))
                    .unwrap_or_else(|| String::from("empty summary"));
                prop_assert_eq!(s, expected.as_str());

                let fb_used = SignalSummary::from_lossy_with_fallback(" \t\u{85} ", "fb ─");
                prop_assert_eq!(fb_used.as_str(), "fb \\u{2500}");
                let def_used = SignalSummary::from_lossy_with_fallback(" \t ", " \x07 ");
                prop_assert_eq!(def_used.as_str(), "empty summary");
            }
        }
    }
}

mod human_verdict {
    use super::*;

    mod resulting_claim_status {
        use super::*;

        proptest! {
            #[test]
            fn maps_every_variant_to_authorized_claim_status(verdict in arb_human_verdict()) {
                let status = verdict.resulting_claim_status();
                prop_assert!(SignalSource::HumanRuling.allows_status(status));
                let expected = match verdict {
                    HumanVerdict::Accepted | HumanVerdict::Modified => ClaimStatus::Accepted,
                    HumanVerdict::Superseded => ClaimStatus::Superseded,
                    HumanVerdict::Rejected => ClaimStatus::Rejected,
                    HumanVerdict::Contested => ClaimStatus::Contested,
                    HumanVerdict::Deferred => ClaimStatus::Proposed,
                };
                prop_assert_eq!(status, expected);
            }
        }
    }

    mod is_decisive {
        use super::*;

        proptest! {
            #[test]
            fn agrees_with_decisive_variant_partition(verdict in arb_human_verdict()) {
                prop_assert_eq!(
                    verdict.is_decisive(),
                    matches!(
                        verdict,
                        HumanVerdict::Accepted
                            | HumanVerdict::Modified
                            | HumanVerdict::Superseded
                            | HumanVerdict::Rejected
                    )
                );
            }
        }
    }
}
