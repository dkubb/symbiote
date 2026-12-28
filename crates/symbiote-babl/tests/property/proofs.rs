use proptest::prelude::*;

use symbiote_babl::{
    BacktestProposalEligibility, BacktestProposalPresence, BacktestVerdict, BurndownGateStatus,
    BurndownMode, CandidateDetectorKind, ClaimStatus, DraftBranchSafety, FailureClass,
    HumanVerdict, OrthogonalChallengeKind, PreferenceStatus, PreventionLayer, RetirementGateStatus,
    SignalBodyKind, SignalLane, SignalSource, WorkStratum, check_alignment_score,
    check_backtest_proposal_eligibility, check_backtest_proposal_presence, check_backtest_verdict,
    check_body_status_compatible, check_burndown_gate, check_candidate_signal_source,
    check_candidate_target_layer, check_challenge_lane, check_claim_transition,
    check_clean_backtest_catch, check_failure_class_target_layer, check_format_version_wire,
    check_human_verdict_status, check_layer_gain, check_layer_supersedes,
    check_orthogonal_challenge_kind, check_preference_transition, check_promote_one_layer,
    check_retirement_gate, check_route_prevention_layer, check_ruling_contradicts_trade_off_winner,
    check_should_parse_legacy_rationale_markers, check_source_allows_status,
    check_status_applies_rule_transitions, check_verdict_applies_rule_transitions,
};

mod check_format_version_wire {
    use super::*;

    proptest! {
        #[test]
        fn matches_exact_v1_predicate(raw in any::<u8>()) {
            prop_assert_eq!(check_format_version_wire(raw), raw == 1);
        }
    }
}

mod check_claim_transition {
    use super::*;

    proptest! {
        #[test]
        fn preserves_terminal_absorption_and_anti_reflexivity(
            cur in prop::sample::select(ClaimStatus::members()),
            next in prop::sample::select(ClaimStatus::members()),
        ) {
            let allowed = check_claim_transition(cur, next);
            if cur.is_terminal() || cur == next {
                prop_assert!(!allowed);
            }
            if cur == ClaimStatus::Observed && next == ClaimStatus::Accepted {
                prop_assert!(!allowed);
            }
            let expected = matches!(
                (cur, next),
                (
                    ClaimStatus::Observed,
                    ClaimStatus::Inferred
                        | ClaimStatus::Proposed
                        | ClaimStatus::Contested
                        | ClaimStatus::Rejected
                ) | (
                    ClaimStatus::Inferred,
                    ClaimStatus::Proposed
                        | ClaimStatus::Contested
                        | ClaimStatus::Superseded
                        | ClaimStatus::Rejected
                ) | (
                    ClaimStatus::Proposed,
                    ClaimStatus::Accepted
                        | ClaimStatus::Contested
                        | ClaimStatus::Superseded
                        | ClaimStatus::Rejected
                ) | (
                    ClaimStatus::Contested,
                    ClaimStatus::Proposed
                        | ClaimStatus::Accepted
                        | ClaimStatus::Superseded
                        | ClaimStatus::Rejected
                ) | (ClaimStatus::Accepted, ClaimStatus::Contested | ClaimStatus::Superseded)
            );
            prop_assert_eq!(allowed, expected);
        }
    }
}

mod check_layer_supersedes {
    use super::*;

    proptest! {
        #[test]
        fn is_total_reflexive_and_antisymmetric(
            a in prop::sample::select(PreventionLayer::members()),
            b in prop::sample::select(PreventionLayer::members()),
            c in prop::sample::select(PreventionLayer::members()),
        ) {
            prop_assert!(check_layer_supersedes(a, a));
            if check_layer_supersedes(a, b) && check_layer_supersedes(b, a) {
                prop_assert_eq!(a, b);
            }
            if check_layer_supersedes(a, b) && check_layer_supersedes(b, c) {
                prop_assert!(check_layer_supersedes(a, c));
            }
            prop_assert_eq!(check_layer_supersedes(a, b), a.strength_rank() >= b.strength_rank());
        }
    }
}

mod check_source_allows_status {
    use super::*;

    proptest! {
        #[test]
        fn enforces_source_and_status_authorization_matrix(
            src in prop::sample::select(SignalSource::members()),
            st in prop::sample::select(ClaimStatus::members()),
        ) {
            if src.is_automated() && st.requires_human_ruling() {
                prop_assert!(!check_source_allows_status(src, st));
            }
            if src.is_human() && st.is_raw_observation() {
                prop_assert!(!check_source_allows_status(src, st));
            }
            let expected = if src.is_human() {
                !matches!(st, ClaimStatus::Observed | ClaimStatus::Inferred)
            } else {
                !st.requires_human_ruling()
            };
            prop_assert_eq!(check_source_allows_status(src, st), expected);
        }
    }
}

mod check_human_verdict_status {
    use super::*;

    proptest! {
        #[test]
        fn maps_every_verdict_to_authorized_claim_status(
            verdict in prop::sample::select(HumanVerdict::members()),
        ) {
            let mapped = check_human_verdict_status(verdict);
            prop_assert!(check_source_allows_status(SignalSource::HumanRuling, mapped));
            let expected = match verdict {
                HumanVerdict::Accepted | HumanVerdict::Modified => ClaimStatus::Accepted,
                HumanVerdict::Superseded => ClaimStatus::Superseded,
                HumanVerdict::Rejected => ClaimStatus::Rejected,
                HumanVerdict::Contested => ClaimStatus::Contested,
                HumanVerdict::Deferred => ClaimStatus::Proposed,
            };
            prop_assert_eq!(mapped, expected);
        }
    }
}

mod check_body_status_compatible {
    use super::*;

    proptest! {
        #[test]
        fn matches_exact_compatibility_spec(
            kind in prop::sample::select(SignalBodyKind::members()),
            st in prop::sample::select(ClaimStatus::members()),
            verdict in prop::option::of(prop::sample::select(HumanVerdict::members())),
        ) {
            let expected = match kind {
                SignalBodyKind::Observation => {
                    verdict.is_none() && matches!(st, ClaimStatus::Observed | ClaimStatus::Inferred)
                }
                SignalBodyKind::Proposal => {
                    verdict.is_none() && matches!(st, ClaimStatus::Proposed | ClaimStatus::Superseded)
                }
                SignalBodyKind::PreferenceTension => verdict.is_none() && st == ClaimStatus::Contested,
                SignalBodyKind::HumanRuling => {
                    verdict.is_some_and(|v| check_human_verdict_status(v) == st)
                }
            };
            prop_assert_eq!(check_body_status_compatible(kind, st, verdict), expected);
        }
    }
}

mod check_clean_backtest_catch {
    use super::*;

    proptest! {
        #[test]
        fn holds_iff_pre_fix_caught_and_zero_false_positives(
            pre_fix_caught in any::<bool>(),
            post_fix_fps in 0u32..4,
        ) {
            prop_assert_eq!(
                check_clean_backtest_catch(pre_fix_caught, post_fix_fps),
                pre_fix_caught && post_fix_fps == 0
            );
        }
    }
}

mod check_failure_class_target_layer {
    use super::*;

    proptest! {
        #[test]
        fn maps_each_class_deterministically(
            class in prop::sample::select(FailureClass::members()),
        ) {
            let expected = match class {
                FailureClass::InvalidStateRepresentation => PreventionLayer::TypeShape,
                FailureClass::BoundaryInvariantViolation => PreventionLayer::BoundaryProof,
                FailureClass::StaticPolicyViolation => PreventionLayer::DeterministicTool,
                FailureClass::OracleOrCoverageGap => PreventionLayer::Evaluation,
                FailureClass::ProcessGuidanceGap => PreventionLayer::Guidance,
            };
            prop_assert_eq!(check_failure_class_target_layer(class), expected);
        }
    }
}

mod check_route_prevention_layer {
    use super::*;

    proptest! {
        #[test]
        fn is_monotone_and_idempotent(
            cur in prop::sample::select(PreventionLayer::members()),
            rec in prop::sample::select(PreventionLayer::members()),
        ) {
            let routed = check_route_prevention_layer(cur, rec);
            prop_assert!(routed.can_supersede(cur));
            prop_assert!(routed.can_supersede(rec));
            prop_assert_eq!(check_route_prevention_layer(routed, rec), routed);
        }
    }
}

mod check_promote_one_layer {
    use super::*;

    proptest! {
        #[test]
        fn promotes_strictly_below_type_shape(
            layer in prop::sample::select(PreventionLayer::members()),
        ) {
            let promoted = check_promote_one_layer(layer);
            prop_assert!(promoted.can_supersede(layer));
            if layer == PreventionLayer::TypeShape {
                prop_assert_eq!(promoted, PreventionLayer::TypeShape);
            } else {
                prop_assert!(promoted.is_stronger_than(layer));
            }
        }
    }
}

mod check_layer_gain {
    use super::*;

    proptest! {
        #[test]
        fn matches_positive_strength_delta(
            cur in prop::sample::select(PreventionLayer::members()),
            tgt in prop::sample::select(PreventionLayer::members()),
        ) {
            let gain = check_layer_gain(cur, tgt);
            prop_assert!(gain <= 4);
            prop_assert_eq!(gain == 0, !tgt.is_stronger_than(cur));
            prop_assert_eq!(gain, tgt.strength_rank().saturating_sub(cur.strength_rank()));
        }
    }
}

mod check_orthogonal_challenge_kind {
    use super::*;

    proptest! {
        #[test]
        fn never_misses_foreign_contested_or_disconfirming_signals(
            src in prop::sample::select(SignalSource::members()),
            st in prop::sample::select(ClaimStatus::members()),
            kind in prop::sample::select(SignalBodyKind::members()),
            witness in any::<bool>(),
        ) {
            let out = check_orthogonal_challenge_kind(src, st, kind, witness);
            if st == ClaimStatus::Contested || kind == SignalBodyKind::PreferenceTension {
                prop_assert_eq!(out, Some(OrthogonalChallengeKind::ContestedPreferenceTension));
            } else if src == SignalSource::CrossReview {
                prop_assert_eq!(out, Some(OrthogonalChallengeKind::ForeignPackFinding));
            } else if witness
                && matches!(
                    src,
                    SignalSource::DstSweep | SignalSource::DstCov | SignalSource::DstMutants
                )
            {
                prop_assert_eq!(out, Some(OrthogonalChallengeKind::DisconfirmingCounterexample));
            } else {
                prop_assert_eq!(out, None);
            }
        }
    }
}

mod check_challenge_lane {
    use super::*;

    proptest! {
        #[test]
        fn is_score_invariant_for_challenges(
            kind in prop::option::of(prop::sample::select(OrthogonalChallengeKind::members())),
            score_a in any::<u32>(),
            score_b in any::<u32>(),
        ) {
            let lane_a = check_challenge_lane(kind, score_a);
            let lane_b = check_challenge_lane(kind, score_b);
            prop_assert_eq!(lane_a, lane_b);
            if kind.is_some() {
                prop_assert_eq!(lane_a, SignalLane::OrthogonalChallenge);
            } else {
                prop_assert_eq!(lane_a, SignalLane::AlignmentRanked);
            }
        }
    }
}

mod check_retirement_gate {
    use super::*;

    proptest! {
        #[test]
        fn fails_closed_unless_stronger_and_all_mutants_killed(
            replacement in prop::sample::select(PreventionLayer::members()),
            retired in prop::sample::select(PreventionLayer::members()),
            tested in 0u32..8,
            killed in 0u32..8,
        ) {
            let status = check_retirement_gate(replacement, retired, tested, killed);
            let expected_satisfied = replacement.is_stronger_than(retired) && tested > 0 && killed == tested;
            prop_assert_eq!(status.is_satisfied(), expected_satisfied);
            let expected = if !replacement.is_stronger_than(retired) {
                RetirementGateStatus::ReplacementNotStronger
            } else if killed > tested {
                RetirementGateStatus::InvalidMutationCounts
            } else if tested == 0 {
                RetirementGateStatus::PendingMutationEvidence
            } else if killed < tested {
                RetirementGateStatus::SurvivingMutantsRemain
            } else {
                RetirementGateStatus::Satisfied
            };
            prop_assert_eq!(status, expected);
        }
    }
}

mod check_preference_transition {
    use super::*;

    proptest! {
        #[test]
        fn enforces_terminal_absorption_and_anti_reflexivity(
            cur in prop::sample::select(PreferenceStatus::members()),
            next in prop::sample::select(PreferenceStatus::members()),
        ) {
            let allowed = check_preference_transition(cur, next);
            if cur.is_terminal() || cur == next {
                prop_assert!(!allowed);
            }
            let expected = !cur.is_terminal() && cur != next;
            prop_assert_eq!(allowed, expected);
        }
    }
}

mod check_alignment_score {
    use super::*;

    proptest! {
        #[test]
        fn is_bounded_and_monotone_in_recurrence_and_preferences(
            rec in 0u16..100,
            prefs in 0u16..100,
            gain in 0u8..8,
            stratum in prop::sample::select(WorkStratum::members()),
            backtest in any::<bool>(),
        ) {
            let base = check_alignment_score(rec, prefs, gain, stratum, backtest);
            prop_assert!((15..=2_293_995).contains(&base));
            let more_rec = check_alignment_score(rec + 1, prefs, gain, stratum, backtest);
            let more_prefs = check_alignment_score(rec, prefs + 1, gain, stratum, backtest);
            prop_assert!(more_rec > base);
            prop_assert!(more_prefs > base);
            let clamped = u32::from(gain.min(4));
            let expected = u32::from(rec) * 10
                + u32::from(prefs) * 25
                + clamped * 40
                + u32::from(stratum.rank()) * 15
                + if backtest { 50 } else { 0 };
            prop_assert_eq!(base, expected);
        }
    }
}

mod check_backtest_verdict {
    use super::*;

    proptest! {
        #[test]
        fn coincides_with_clean_backtest_catch(
            pre_caught in any::<bool>(),
            post_fp in 0u32..8,
        ) {
            let verdict = check_backtest_verdict(pre_caught, post_fp);
            prop_assert_eq!(
                verdict.is_clean_catch(),
                check_clean_backtest_catch(pre_caught, post_fp)
            );
            let expected = if !pre_caught {
                BacktestVerdict::MissedPreFix
            } else if post_fp == 0 {
                BacktestVerdict::CleanCatch
            } else {
                BacktestVerdict::PostFixFalsePositive
            };
            prop_assert_eq!(verdict, expected);
        }
    }
}

mod check_candidate_target_layer {
    use super::*;

    proptest! {
        #[test]
        fn maps_detector_kinds_to_valid_layers(
            kind in prop::sample::select(CandidateDetectorKind::members()),
        ) {
            let layer = check_candidate_target_layer(kind);
            let expected = match kind {
                CandidateDetectorKind::GeneratorImprovement => PreventionLayer::Evaluation,
                CandidateDetectorKind::ClippyConfig
                | CandidateDetectorKind::AstGrepRule
                | CandidateDetectorKind::XtaskVerifyCheck => PreventionLayer::DeterministicTool,
            };
            prop_assert_eq!(layer, expected);
        }
    }
}

mod check_candidate_signal_source {
    use super::*;

    proptest! {
        #[test]
        fn maps_detector_kinds_to_authorized_automated_sources(
            kind in prop::sample::select(CandidateDetectorKind::members()),
        ) {
            let src = check_candidate_signal_source(kind);
            prop_assert!(src.is_automated());
            prop_assert!(check_source_allows_status(src, ClaimStatus::Observed));
            let expected = match kind {
                CandidateDetectorKind::GeneratorImprovement => SignalSource::DstSweep,
                CandidateDetectorKind::ClippyConfig
                | CandidateDetectorKind::AstGrepRule
                | CandidateDetectorKind::XtaskVerifyCheck => SignalSource::StaticVerify,
            };
            prop_assert_eq!(src, expected);
        }
    }
}

mod check_burndown_gate {
    use super::*;

    proptest! {
        #[test]
        fn fails_closed_unless_enabled_ratified_and_branch_safe(
            mode in prop::sample::select(BurndownMode::members()),
            has_status in any::<bool>(),
            status in prop::sample::select(ClaimStatus::members()),
            branch in prop::sample::select(DraftBranchSafety::members()),
        ) {
            let rule_status = if has_status { Some(status) } else { None };
            let gate = check_burndown_gate(mode, rule_status, branch);
            if mode == BurndownMode::Disabled {
                prop_assert_eq!(gate, BurndownGateStatus::Disabled);
                prop_assert!(!gate.permits_execution());
            } else if rule_status != Some(ClaimStatus::Accepted) {
                prop_assert_eq!(gate, BurndownGateStatus::UnratifiedRule);
                prop_assert!(!gate.permits_execution());
            } else if mode == BurndownMode::DraftBranch && branch != DraftBranchSafety::SafeDraft {
                prop_assert_eq!(gate, BurndownGateStatus::ProtectedBranchForbidden);
                prop_assert!(!gate.permits_execution());
            } else {
                prop_assert_eq!(gate, BurndownGateStatus::Permitted);
                prop_assert!(gate.permits_execution());
            }
        }
    }
}

mod check_verdict_applies_rule_transitions {
    use super::*;

    proptest! {
        #[test]
        fn agrees_with_resulting_claim_status(
            verdict in prop::sample::select(HumanVerdict::members()),
        ) {
            let expected = matches!(
                verdict,
                HumanVerdict::Accepted | HumanVerdict::Modified | HumanVerdict::Superseded
            );
            prop_assert_eq!(check_verdict_applies_rule_transitions(verdict), expected);
            prop_assert_eq!(
                check_verdict_applies_rule_transitions(verdict),
                check_status_applies_rule_transitions(check_human_verdict_status(verdict))
            );
        }
    }
}

mod check_status_applies_rule_transitions {
    use super::*;

    proptest! {
        #[test]
        fn matches_accepted_and_superseded_only(
            status in prop::sample::select(ClaimStatus::members()),
        ) {
            prop_assert_eq!(
                check_status_applies_rule_transitions(status),
                matches!(status, ClaimStatus::Accepted | ClaimStatus::Superseded)
            );
        }
    }
}

mod check_should_parse_legacy_rationale_markers {
    use super::*;

    proptest! {
        #[test]
        fn never_parses_when_explicit_rule_transitions_present(
            has_explicit in any::<bool>(),
            status in prop::sample::select(ClaimStatus::members()),
        ) {
            let parse_legacy = check_should_parse_legacy_rationale_markers(has_explicit, status);
            if has_explicit {
                prop_assert!(!parse_legacy);
            } else {
                prop_assert_eq!(parse_legacy, check_status_applies_rule_transitions(status));
            }
        }
    }
}

mod check_ruling_contradicts_trade_off_winner {
    use super::*;

    proptest! {
        #[test]
        fn fires_iff_agreeing_verdict_targets_winner(
            verdict in prop::sample::select(HumanVerdict::members()),
            targets_winner in any::<bool>(),
        ) {
            let expected = check_verdict_applies_rule_transitions(verdict) && targets_winner;
            prop_assert_eq!(
                check_ruling_contradicts_trade_off_winner(verdict, targets_winner),
                expected
            );
        }
    }
}

mod check_backtest_proposal_presence {
    use super::*;

    proptest! {
        #[test]
        fn partitions_presence_and_blocks_active_proposals(
            status in prop::option::of(prop::sample::select(ClaimStatus::members())),
            newer in any::<bool>(),
        ) {
            let presence = check_backtest_proposal_presence(status, newer);
            match status {
                None => {
                    prop_assert_eq!(presence, BacktestProposalPresence::None);
                    prop_assert!(presence.allows_new_proposal());
                }
                Some(s) if !s.is_terminal() => {
                    prop_assert_eq!(presence, BacktestProposalPresence::Active);
                    prop_assert!(!presence.allows_new_proposal());
                }
                Some(_) if newer => {
                    prop_assert_eq!(presence, BacktestProposalPresence::TerminalBeforeNewBacktest);
                    prop_assert!(presence.allows_new_proposal());
                }
                Some(_) => {
                    prop_assert_eq!(presence, BacktestProposalPresence::DecidedForLatestBacktest);
                    prop_assert!(!presence.allows_new_proposal());
                }
            }
        }
    }
}

mod check_backtest_proposal_eligibility {
    use super::*;

    proptest! {
        #[test]
        fn matches_clean_catch_and_presence_biconditional(
            verdict in prop::sample::select(BacktestVerdict::members()),
            status in prop::option::of(prop::sample::select(ClaimStatus::members())),
            newer in any::<bool>(),
        ) {
            let presence = check_backtest_proposal_presence(status, newer);
            let elig = check_backtest_proposal_eligibility(verdict, presence);
            let expected_eligible = verdict.is_clean_catch() && presence.allows_new_proposal();
            prop_assert_eq!(elig.is_eligible(), expected_eligible);
            if !verdict.is_clean_catch() {
                prop_assert!(!elig.is_eligible());
            }
            if matches!(status, Some(s) if !s.is_terminal()) {
                prop_assert_eq!(presence, BacktestProposalPresence::Active);
                prop_assert!(!elig.is_eligible());
            }
            if verdict == BacktestVerdict::MissedPreFix {
                prop_assert_eq!(elig, BacktestProposalEligibility::SuppressedMissedPreFix);
            } else if verdict == BacktestVerdict::PostFixFalsePositive {
                prop_assert_eq!(elig, BacktestProposalEligibility::SuppressedPostFixFalsePositive);
            } else if presence.allows_new_proposal() {
                prop_assert_eq!(elig, BacktestProposalEligibility::Eligible);
            } else {
                prop_assert_eq!(elig, BacktestProposalEligibility::SuppressedAlreadyRecorded);
            }
        }
    }
}

mod backtest_proposal_presence {
    use super::*;

    mod allows_new_proposal {
        use super::*;

        proptest! {
            #[test]
            fn agrees_with_non_blocking_variants(
                status in prop::option::of(prop::sample::select(ClaimStatus::members())),
                newer in any::<bool>(),
            ) {
                let presence = check_backtest_proposal_presence(status, newer);
                let expected = matches!(
                    presence,
                    BacktestProposalPresence::None
                        | BacktestProposalPresence::TerminalBeforeNewBacktest
                );
                prop_assert_eq!(presence.allows_new_proposal(), expected);
            }
        }
    }
}

mod backtest_proposal_eligibility {
    use super::*;

    mod is_eligible {
        use super::*;

        proptest! {
            #[test]
            fn returns_true_iff_variant_is_eligible(
                verdict in prop::sample::select(BacktestVerdict::members()),
                status in prop::option::of(prop::sample::select(ClaimStatus::members())),
                newer in any::<bool>(),
            ) {
                let presence = check_backtest_proposal_presence(status, newer);
                let elig = check_backtest_proposal_eligibility(verdict, presence);
                prop_assert_eq!(elig.is_eligible(), elig == BacktestProposalEligibility::Eligible);
            }
        }
    }
}
