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

    #[test]
    fn accepts_only_one() {
        assert!(!check_format_version_wire(0));
        assert!(check_format_version_wire(1));
        assert!(!check_format_version_wire(2));
        assert!(!check_format_version_wire(u8::MAX));
    }
}

mod check_claim_transition {
    use super::*;

    #[test]
    fn matches_exact_transition_table() {
        for &cur in ClaimStatus::members() {
            for &next in ClaimStatus::members() {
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
                assert_eq!(check_claim_transition(cur, next), expected);
                if cur.is_terminal() {
                    assert!(!check_claim_transition(cur, next));
                }
                if cur == next {
                    assert!(!check_claim_transition(cur, next));
                }
            }
        }
        assert!(!check_claim_transition(ClaimStatus::Observed, ClaimStatus::Accepted));
    }
}

mod check_layer_supersedes {
    use super::*;

    #[test]
    fn matches_prevention_ladder_rank_order() {
        for &a in PreventionLayer::members() {
            for &b in PreventionLayer::members() {
                assert_eq!(check_layer_supersedes(a, b), a.strength_rank() >= b.strength_rank());
            }
        }
    }
}

mod check_source_allows_status {
    use super::*;

    #[test]
    fn enforces_automated_and_human_ruling_boundaries() {
        for &src in SignalSource::members() {
            for &st in ClaimStatus::members() {
                let expected = if src.is_human() {
                    matches!(
                        st,
                        ClaimStatus::Proposed
                            | ClaimStatus::Accepted
                            | ClaimStatus::Contested
                            | ClaimStatus::Superseded
                            | ClaimStatus::Rejected
                    )
                } else {
                    !st.requires_human_ruling()
                };
                assert_eq!(check_source_allows_status(src, st), expected);
            }
        }
    }
}

mod check_human_verdict_status {
    use super::*;

    #[test]
    fn maps_every_verdict_to_expected_authorized_status() {
        assert_eq!(check_human_verdict_status(HumanVerdict::Accepted), ClaimStatus::Accepted);
        assert_eq!(check_human_verdict_status(HumanVerdict::Modified), ClaimStatus::Accepted);
        assert_eq!(check_human_verdict_status(HumanVerdict::Superseded), ClaimStatus::Superseded);
        assert_eq!(check_human_verdict_status(HumanVerdict::Rejected), ClaimStatus::Rejected);
        assert_eq!(check_human_verdict_status(HumanVerdict::Contested), ClaimStatus::Contested);
        assert_eq!(check_human_verdict_status(HumanVerdict::Deferred), ClaimStatus::Proposed);
    }
}

mod check_body_status_compatible {
    use super::*;

    #[test]
    fn matches_exhaustive_body_status_verdict_matrix() {
        for &kind in SignalBodyKind::members() {
            for &st in ClaimStatus::members() {
                let expected_none = match kind {
                    SignalBodyKind::Observation => {
                        matches!(st, ClaimStatus::Observed | ClaimStatus::Inferred)
                    }
                    SignalBodyKind::Proposal => {
                        matches!(st, ClaimStatus::Proposed | ClaimStatus::Superseded)
                    }
                    SignalBodyKind::PreferenceTension => st == ClaimStatus::Contested,
                    SignalBodyKind::HumanRuling => false,
                };
                assert_eq!(check_body_status_compatible(kind, st, None), expected_none);
                for &v in HumanVerdict::members() {
                    let expected_some =
                        kind == SignalBodyKind::HumanRuling && check_human_verdict_status(v) == st;
                    assert_eq!(check_body_status_compatible(kind, st, Some(v)), expected_some);
                }
            }
        }
    }
}

mod check_clean_backtest_catch {
    use super::*;

    #[test]
    fn holds_iff_pre_fix_caught_and_zero_false_positives() {
        assert!(check_clean_backtest_catch(true, 0));
        assert!(!check_clean_backtest_catch(true, 1));
        assert!(!check_clean_backtest_catch(false, 0));
        assert!(!check_clean_backtest_catch(false, 2));
    }
}

mod check_failure_class_target_layer {
    use super::*;

    #[test]
    fn maps_every_failure_class_to_expected_prevention_layer() {
        assert_eq!(
            check_failure_class_target_layer(FailureClass::InvalidStateRepresentation),
            PreventionLayer::TypeShape
        );
        assert_eq!(
            check_failure_class_target_layer(FailureClass::BoundaryInvariantViolation),
            PreventionLayer::BoundaryProof
        );
        assert_eq!(
            check_failure_class_target_layer(FailureClass::StaticPolicyViolation),
            PreventionLayer::DeterministicTool
        );
        assert_eq!(
            check_failure_class_target_layer(FailureClass::OracleOrCoverageGap),
            PreventionLayer::Evaluation
        );
        assert_eq!(
            check_failure_class_target_layer(FailureClass::ProcessGuidanceGap),
            PreventionLayer::Guidance
        );
    }
}

mod check_route_prevention_layer {
    use super::*;

    #[test]
    fn selects_stronger_layer_without_regressing() {
        for &cur in PreventionLayer::members() {
            for &rec in PreventionLayer::members() {
                let routed = check_route_prevention_layer(cur, rec);
                assert!(routed.can_supersede(cur));
                assert!(routed.can_supersede(rec));
                let expected = if rec.strength_rank() >= cur.strength_rank() { rec } else { cur };
                assert_eq!(routed, expected);
            }
        }
    }
}

mod check_promote_one_layer {
    use super::*;

    #[test]
    fn promotes_one_step_and_saturates_at_type_shape() {
        assert_eq!(check_promote_one_layer(PreventionLayer::Guidance), PreventionLayer::Evaluation);
        assert_eq!(
            check_promote_one_layer(PreventionLayer::Evaluation),
            PreventionLayer::DeterministicTool
        );
        assert_eq!(
            check_promote_one_layer(PreventionLayer::DeterministicTool),
            PreventionLayer::BoundaryProof
        );
        assert_eq!(
            check_promote_one_layer(PreventionLayer::BoundaryProof),
            PreventionLayer::TypeShape
        );
        assert_eq!(check_promote_one_layer(PreventionLayer::TypeShape), PreventionLayer::TypeShape);
    }
}

mod check_layer_gain {
    use super::*;

    #[test]
    fn computes_non_negative_strength_delta() {
        for &cur in PreventionLayer::members() {
            for &tgt in PreventionLayer::members() {
                let gain = check_layer_gain(cur, tgt);
                let expected = tgt.strength_rank().saturating_sub(cur.strength_rank());
                assert_eq!(gain, expected);
            }
        }
    }
}

mod check_orthogonal_challenge_kind {
    use super::*;

    #[test]
    fn classifies_contested_foreign_and_disconfirming_challenges() {
        for &src in SignalSource::members() {
            for &st in ClaimStatus::members() {
                for &kind in SignalBodyKind::members() {
                    for witness in [false, true] {
                        let expected = if st == ClaimStatus::Contested
                            || kind == SignalBodyKind::PreferenceTension
                        {
                            Some(OrthogonalChallengeKind::ContestedPreferenceTension)
                        } else if src == SignalSource::CrossReview {
                            Some(OrthogonalChallengeKind::ForeignPackFinding)
                        } else if witness
                            && matches!(
                                src,
                                SignalSource::DstSweep
                                    | SignalSource::DstCov
                                    | SignalSource::DstMutants
                            )
                        {
                            Some(OrthogonalChallengeKind::DisconfirmingCounterexample)
                        } else {
                            None
                        };
                        assert_eq!(
                            check_orthogonal_challenge_kind(src, st, kind, witness),
                            expected
                        );
                    }
                }
            }
        }
    }
}

mod check_challenge_lane {
    use super::*;

    #[test]
    fn routes_challenges_independently_of_alignment_score() {
        for score in [0u32, 1, 500, u32::MAX] {
            assert_eq!(check_challenge_lane(None, score), SignalLane::AlignmentRanked);
            for &kind in OrthogonalChallengeKind::members() {
                assert_eq!(
                    check_challenge_lane(Some(kind), score),
                    SignalLane::OrthogonalChallenge
                );
            }
        }
    }
}

mod check_retirement_gate {
    use super::*;

    #[test]
    fn enforces_strictly_stronger_replacement_and_full_mutant_kill() {
        assert_eq!(
            check_retirement_gate(PreventionLayer::Evaluation, PreventionLayer::Evaluation, 5, 5),
            RetirementGateStatus::ReplacementNotStronger
        );
        assert_eq!(
            check_retirement_gate(PreventionLayer::Guidance, PreventionLayer::TypeShape, 5, 5),
            RetirementGateStatus::ReplacementNotStronger
        );
        assert_eq!(
            check_retirement_gate(PreventionLayer::TypeShape, PreventionLayer::Evaluation, 3, 4),
            RetirementGateStatus::InvalidMutationCounts
        );
        assert_eq!(
            check_retirement_gate(PreventionLayer::TypeShape, PreventionLayer::Evaluation, 0, 0),
            RetirementGateStatus::PendingMutationEvidence
        );
        assert_eq!(
            check_retirement_gate(PreventionLayer::TypeShape, PreventionLayer::Evaluation, 5, 4),
            RetirementGateStatus::SurvivingMutantsRemain
        );
        assert_eq!(
            check_retirement_gate(PreventionLayer::TypeShape, PreventionLayer::Evaluation, 5, 5),
            RetirementGateStatus::Satisfied
        );
    }
}

mod check_preference_transition {
    use super::*;

    #[test]
    fn blocks_terminal_exits_and_self_transitions() {
        for &cur in PreferenceStatus::members() {
            for &next in PreferenceStatus::members() {
                let expected = matches!(
                    (cur, next),
                    (
                        PreferenceStatus::Active,
                        PreferenceStatus::Contested
                            | PreferenceStatus::Superseded
                            | PreferenceStatus::Retired
                    ) | (
                        PreferenceStatus::Contested,
                        PreferenceStatus::Active
                            | PreferenceStatus::Superseded
                            | PreferenceStatus::Retired
                    )
                );
                assert_eq!(check_preference_transition(cur, next), expected);
            }
        }
    }
}

mod check_alignment_score {
    use super::*;

    #[test]
    fn computes_bounded_monotone_alignment_score() {
        assert_eq!(check_alignment_score(0, 0, 0, WorkStratum::L1, false), 15);
        assert_eq!(check_alignment_score(1, 0, 0, WorkStratum::L1, false), 25);
        assert_eq!(check_alignment_score(0, 1, 0, WorkStratum::L1, false), 40);
        assert_eq!(check_alignment_score(0, 0, 2, WorkStratum::L1, false), 95);
        assert_eq!(check_alignment_score(0, 0, 99, WorkStratum::L1, false), 175);
        assert_eq!(check_alignment_score(0, 0, 0, WorkStratum::L4, true), 110);
        assert_eq!(check_alignment_score(u16::MAX, u16::MAX, 4, WorkStratum::L4, true), 2_293_995);
    }
}

mod check_backtest_verdict {
    use super::*;

    #[test]
    fn matches_clean_catch_equivalence() {
        assert_eq!(check_backtest_verdict(false, 0), BacktestVerdict::MissedPreFix);
        assert_eq!(check_backtest_verdict(false, 3), BacktestVerdict::MissedPreFix);
        assert_eq!(check_backtest_verdict(true, 0), BacktestVerdict::CleanCatch);
        assert_eq!(check_backtest_verdict(true, 1), BacktestVerdict::PostFixFalsePositive);
        assert_eq!(check_backtest_verdict(true, u32::MAX), BacktestVerdict::PostFixFalsePositive);
    }
}

mod check_candidate_target_layer {
    use super::*;

    #[test]
    fn maps_all_four_detector_kinds() {
        assert_eq!(
            check_candidate_target_layer(CandidateDetectorKind::ClippyConfig),
            PreventionLayer::DeterministicTool
        );
        assert_eq!(
            check_candidate_target_layer(CandidateDetectorKind::AstGrepRule),
            PreventionLayer::DeterministicTool
        );
        assert_eq!(
            check_candidate_target_layer(CandidateDetectorKind::XtaskVerifyCheck),
            PreventionLayer::DeterministicTool
        );
        assert_eq!(
            check_candidate_target_layer(CandidateDetectorKind::GeneratorImprovement),
            PreventionLayer::Evaluation
        );
    }
}

mod check_candidate_signal_source {
    use super::*;

    #[test]
    fn maps_every_kind_to_automated_observed_source() {
        assert_eq!(
            check_candidate_signal_source(CandidateDetectorKind::ClippyConfig),
            SignalSource::StaticVerify
        );
        assert_eq!(
            check_candidate_signal_source(CandidateDetectorKind::AstGrepRule),
            SignalSource::StaticVerify
        );
        assert_eq!(
            check_candidate_signal_source(CandidateDetectorKind::XtaskVerifyCheck),
            SignalSource::StaticVerify
        );
        assert_eq!(
            check_candidate_signal_source(CandidateDetectorKind::GeneratorImprovement),
            SignalSource::DstSweep
        );
    }
}

mod check_burndown_gate {
    use super::*;

    #[test]
    fn enforces_disabled_ratification_and_branch_safety() {
        let statuses: [Option<ClaimStatus>; 8] = [
            None,
            Some(ClaimStatus::Observed),
            Some(ClaimStatus::Inferred),
            Some(ClaimStatus::Proposed),
            Some(ClaimStatus::Accepted),
            Some(ClaimStatus::Contested),
            Some(ClaimStatus::Superseded),
            Some(ClaimStatus::Rejected),
        ];
        for &mode in BurndownMode::members() {
            for &status in &statuses {
                for &branch in DraftBranchSafety::members() {
                    let ratified = status == Some(ClaimStatus::Accepted);
                    let expected = match mode {
                        BurndownMode::Disabled => BurndownGateStatus::Disabled,
                        BurndownMode::QueuePlanTask => {
                            if ratified {
                                BurndownGateStatus::Permitted
                            } else {
                                BurndownGateStatus::UnratifiedRule
                            }
                        }
                        BurndownMode::DraftBranch => {
                            if !ratified {
                                BurndownGateStatus::UnratifiedRule
                            } else if branch != DraftBranchSafety::SafeDraft {
                                BurndownGateStatus::ProtectedBranchForbidden
                            } else {
                                BurndownGateStatus::Permitted
                            }
                        }
                    };
                    assert_eq!(check_burndown_gate(mode, status, branch), expected);
                }
            }
        }
    }
}

mod check_verdict_applies_rule_transitions {
    use super::*;

    #[test]
    fn permits_only_accepted_modified_and_superseded() {
        assert!(check_verdict_applies_rule_transitions(HumanVerdict::Accepted));
        assert!(check_verdict_applies_rule_transitions(HumanVerdict::Modified));
        assert!(check_verdict_applies_rule_transitions(HumanVerdict::Superseded));
        assert!(!check_verdict_applies_rule_transitions(HumanVerdict::Rejected));
        assert!(!check_verdict_applies_rule_transitions(HumanVerdict::Contested));
        assert!(!check_verdict_applies_rule_transitions(HumanVerdict::Deferred));
    }
}

mod check_status_applies_rule_transitions {
    use super::*;

    #[test]
    fn permits_only_accepted_and_superseded() {
        for &status in ClaimStatus::members() {
            assert_eq!(
                check_status_applies_rule_transitions(status),
                matches!(status, ClaimStatus::Accepted | ClaimStatus::Superseded)
            );
        }
    }
}

mod check_should_parse_legacy_rationale_markers {
    use super::*;

    #[test]
    fn parses_legacy_markers_only_when_explicit_transitions_absent_and_status_applies() {
        for &status in ClaimStatus::members() {
            assert!(!check_should_parse_legacy_rationale_markers(true, status));
            assert_eq!(
                check_should_parse_legacy_rationale_markers(false, status),
                check_status_applies_rule_transitions(status)
            );
        }
    }
}

mod check_ruling_contradicts_trade_off_winner {
    use super::*;

    #[test]
    fn flags_only_agreeing_verdicts_targeting_trade_off_winner() {
        for &verdict in HumanVerdict::members() {
            assert!(!check_ruling_contradicts_trade_off_winner(verdict, false));
            assert_eq!(
                check_ruling_contradicts_trade_off_winner(verdict, true),
                check_verdict_applies_rule_transitions(verdict)
            );
        }
    }
}

mod check_backtest_proposal_presence {
    use super::*;

    #[test]
    fn partitions_none_active_decided_and_reproposable_states() {
        for newer in [false, true] {
            let p_none = check_backtest_proposal_presence(None, newer);
            assert_eq!(p_none, BacktestProposalPresence::None);
            assert!(p_none.allows_new_proposal());

            for &status in ClaimStatus::members() {
                let presence = check_backtest_proposal_presence(Some(status), newer);
                if !status.is_terminal() {
                    assert_eq!(presence, BacktestProposalPresence::Active);
                    assert!(!presence.allows_new_proposal());
                } else if newer {
                    assert_eq!(presence, BacktestProposalPresence::TerminalBeforeNewBacktest);
                    assert!(presence.allows_new_proposal());
                } else {
                    assert_eq!(presence, BacktestProposalPresence::DecidedForLatestBacktest);
                    assert!(!presence.allows_new_proposal());
                }
            }
        }
    }
}

mod check_backtest_proposal_eligibility {
    use super::*;

    #[test]
    fn allows_only_clean_catch_without_active_or_decided_proposal() {
        let presences = [
            BacktestProposalPresence::None,
            BacktestProposalPresence::Active,
            BacktestProposalPresence::DecidedForLatestBacktest,
            BacktestProposalPresence::TerminalBeforeNewBacktest,
        ];
        for &verdict in BacktestVerdict::members() {
            for presence in presences {
                let elig = check_backtest_proposal_eligibility(verdict, presence);
                let expected = match verdict {
                    BacktestVerdict::MissedPreFix => {
                        BacktestProposalEligibility::SuppressedMissedPreFix
                    }
                    BacktestVerdict::PostFixFalsePositive => {
                        BacktestProposalEligibility::SuppressedPostFixFalsePositive
                    }
                    BacktestVerdict::CleanCatch => {
                        if presence.allows_new_proposal() {
                            BacktestProposalEligibility::Eligible
                        } else {
                            BacktestProposalEligibility::SuppressedAlreadyRecorded
                        }
                    }
                };
                assert_eq!(elig, expected);
                assert_eq!(
                    elig.is_eligible(),
                    verdict.is_clean_catch() && presence.allows_new_proposal()
                );
            }
        }
    }
}

mod backtest_proposal_presence {
    use super::*;

    mod allows_new_proposal {
        use super::*;

        #[test]
        fn allows_only_none_and_terminal_before_new_backtest() {
            assert!(BacktestProposalPresence::None.allows_new_proposal());
            assert!(!BacktestProposalPresence::Active.allows_new_proposal());
            assert!(!BacktestProposalPresence::DecidedForLatestBacktest.allows_new_proposal());
            assert!(BacktestProposalPresence::TerminalBeforeNewBacktest.allows_new_proposal());
        }
    }
}

mod backtest_proposal_eligibility {
    use super::*;

    mod is_eligible {
        use super::*;

        #[test]
        fn returns_true_only_for_eligible_variant() {
            assert!(BacktestProposalEligibility::Eligible.is_eligible());
            assert!(!BacktestProposalEligibility::SuppressedMissedPreFix.is_eligible());
            assert!(!BacktestProposalEligibility::SuppressedPostFixFalsePositive.is_eligible());
            assert!(!BacktestProposalEligibility::SuppressedAlreadyRecorded.is_eligible());
        }
    }
}
