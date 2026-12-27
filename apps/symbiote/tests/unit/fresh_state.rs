use symbiote::{
    ArtifactsDirFreshState, ContextLogFreshState, EventLogFreshState, FreshStartDecision,
    FreshStateDirObservation, PlanBindingsFreshState, SymbioteTempFileKind, classify_fresh_start,
    classify_symbiote_temp_file_name, is_unstarted_without_event_log,
    is_valid_bindings_temp_prefix,
};

const ALL_EVENT_LOGS: [EventLogFreshState; 4] = [
    EventLogFreshState::Absent,
    EventLogFreshState::Empty,
    EventLogFreshState::TornFirstLine,
    EventLogFreshState::HasPersistedEvents,
];

const ALL_CONTEXT_LOGS: [ContextLogFreshState; 3] =
    [ContextLogFreshState::Absent, ContextLogFreshState::Empty, ContextLogFreshState::NonEmpty];

const ALL_PLAN_BINDINGS: [PlanBindingsFreshState; 3] = [
    PlanBindingsFreshState::Absent,
    PlanBindingsFreshState::Valid,
    PlanBindingsFreshState::Invalid,
];

const ALL_ARTIFACTS: [ArtifactsDirFreshState; 3] = [
    ArtifactsDirFreshState::Absent,
    ArtifactsDirFreshState::EmptyDir,
    ArtifactsDirFreshState::NonEmptyOrInvalid,
];

fn all_observations() -> Vec<FreshStateDirObservation> {
    let mut out = Vec::with_capacity(4 * 3 * 3 * 3 * 8);
    for event_log in ALL_EVENT_LOGS {
        for context_log in ALL_CONTEXT_LOGS {
            for plan_bindings in ALL_PLAN_BINDINGS {
                for artifacts_dir in ALL_ARTIFACTS {
                    for has_log_temp_files in [false, true] {
                        for has_bindings_temp_files in [false, true] {
                            for has_other_entries in [false, true] {
                                out.push(FreshStateDirObservation {
                                    event_log,
                                    context_log,
                                    plan_bindings,
                                    artifacts_dir,
                                    has_log_temp_files,
                                    has_bindings_temp_files,
                                    has_other_entries,
                                });
                            }
                        }
                    }
                }
            }
        }
    }
    out
}

mod is_unstarted_without_event_log {
    use super::*;

    #[test]
    fn matches_app_43_unstarted_boundary_across_entire_finite_domain() {
        for obs in all_observations() {
            let expected = obs.event_log == EventLogFreshState::Absent
                && matches!(
                    obs.context_log,
                    ContextLogFreshState::Absent | ContextLogFreshState::Empty
                )
                && obs.plan_bindings == PlanBindingsFreshState::Absent
                && obs.artifacts_dir == ArtifactsDirFreshState::Absent
                && !obs.has_bindings_temp_files
                && !obs.has_other_entries;
            assert_eq!(is_unstarted_without_event_log(obs), expected, "{obs:?}");
        }
    }
}

mod classify_fresh_start {
    use super::*;

    #[test]
    fn matches_total_decision_table_across_entire_finite_domain() {
        for obs in all_observations() {
            let expected = match obs.event_log {
                EventLogFreshState::HasPersistedEvents => FreshStartDecision::RefuseAlreadyStarted,
                EventLogFreshState::Absent => {
                    if is_unstarted_without_event_log(obs) {
                        FreshStartDecision::StartFresh
                    } else {
                        FreshStartDecision::RefuseMissingEventLogDamage
                    }
                }
                EventLogFreshState::Empty | EventLogFreshState::TornFirstLine => {
                    if obs.has_other_entries
                        || obs.artifacts_dir == ArtifactsDirFreshState::NonEmptyOrInvalid
                        || obs.plan_bindings == PlanBindingsFreshState::Invalid
                    {
                        FreshStartDecision::RefuseNonEmpty
                    } else if obs.plan_bindings == PlanBindingsFreshState::Valid {
                        FreshStartDecision::StartReplacingBindings
                    } else {
                        FreshStartDecision::StartFresh
                    }
                }
            };
            assert_eq!(classify_fresh_start(obs), expected, "{obs:?}");
        }
    }
}

mod classify_symbiote_temp_file_name {
    use super::*;

    #[test]
    fn accepts_exact_symbiote_temp_names_and_rejects_malformed_or_other_names() {
        assert_eq!(
            classify_symbiote_temp_file_name(".event_log.jsonl.tmp.1.0"),
            Some(SymbioteTempFileKind::EventLog)
        );
        assert_eq!(
            classify_symbiote_temp_file_name(".contexts.jsonl.tmp.42.99"),
            Some(SymbioteTempFileKind::ContextLog)
        );
        assert_eq!(
            classify_symbiote_temp_file_name(
                ".plan_bindings.json.tmp.18446744073709551615.18446744073709551615"
            ),
            Some(SymbioteTempFileKind::PlanBindings)
        );
        assert_eq!(
            classify_symbiote_temp_file_name(".plan_bindings.json.tmp.9.10"),
            Some(SymbioteTempFileKind::PlanBindings)
        );

        for invalid in [
            "",
            "plan_bindings.json",
            ".plan_bindings.json.tmp",
            ".plan_bindings.json.tmp.",
            ".plan_bindings.json.tmp.1",
            ".plan_bindings.json.tmp.0.1",
            ".plan_bindings.json.tmp.01.1",
            ".plan_bindings.json.tmp.1.00",
            ".plan_bindings.json.tmp.1.01",
            ".plan_bindings.json.tmp.1.2.3",
            ".plan_bindings.json.tmp.1.",
            ".plan_bindings.json.tmp..1",
            ".plan_bindings.json.tmp.-1.1",
            ".plan_bindings.json.tmp.+1.1",
            ".plan_bindings.json.tmp.1a.1",
            ".plan_bindings.json.tmp.1.1a",
            ".plan_bindings.json.tmp.18446744073709551616.1",
            ".plan_bindings.json.tmp.1.18446744073709551616",
            ".plan_bindings.json.tmp-1-2",
            ".other.jsonl.tmp.1.1",
            ".provenance.jsonl.tmp.1.1",
            ".event_log.jsonl.tmp.0.0",
            ".contexts.jsonl.tmp.a.1",
        ] {
            assert_eq!(classify_symbiote_temp_file_name(invalid), None, "{invalid:?}");
        }
    }
}

mod is_valid_bindings_temp_prefix {
    use super::*;

    #[test]
    fn accepts_empty_and_matching_prefixes_within_bound_and_rejects_mismatches_or_oversize() {
        let prefix = b"{\"format_version\":";
        for cut in 0..=prefix.len() {
            assert!(is_valid_bindings_temp_prefix(&prefix[..cut]), "cut={cut}");
        }
        assert!(is_valid_bindings_temp_prefix(
            b"{\"format_version\":2,\"filter\":\"runnable\",\"bindings\":[]}"
        ));

        assert!(!is_valid_bindings_temp_prefix(b"hello"));
        assert!(!is_valid_bindings_temp_prefix(b"{\"format_versioX\":2}"));
        assert!(!is_valid_bindings_temp_prefix(b"["));

        let mut at_limit = vec![b' '; 4 * 1024 * 1024];
        at_limit[..prefix.len()].copy_from_slice(prefix);
        assert!(is_valid_bindings_temp_prefix(&at_limit));

        at_limit.push(b' ');
        assert!(!is_valid_bindings_temp_prefix(&at_limit));
    }
}
