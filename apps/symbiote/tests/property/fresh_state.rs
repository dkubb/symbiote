use proptest::prelude::*;
use symbiote::{
    ArtifactsDirFreshState, ContextLogFreshState, EventLogFreshState, FreshStartDecision,
    FreshStateDirObservation, PlanBindingsFreshState, SymbioteTempFileKind, classify_fresh_start,
    classify_symbiote_temp_file_name, is_unstarted_without_event_log,
    is_valid_bindings_temp_prefix,
};

fn arb_event_log() -> impl Strategy<Value = EventLogFreshState> {
    prop_oneof![
        Just(EventLogFreshState::Absent),
        Just(EventLogFreshState::Empty),
        Just(EventLogFreshState::TornFirstLine),
        Just(EventLogFreshState::HasPersistedEvents),
    ]
}

fn arb_context_log() -> impl Strategy<Value = ContextLogFreshState> {
    prop_oneof![
        Just(ContextLogFreshState::Absent),
        Just(ContextLogFreshState::Empty),
        Just(ContextLogFreshState::NonEmpty),
    ]
}

fn arb_plan_bindings() -> impl Strategy<Value = PlanBindingsFreshState> {
    prop_oneof![
        Just(PlanBindingsFreshState::Absent),
        Just(PlanBindingsFreshState::Valid),
        Just(PlanBindingsFreshState::Invalid),
    ]
}

fn arb_artifacts_dir() -> impl Strategy<Value = ArtifactsDirFreshState> {
    prop_oneof![
        Just(ArtifactsDirFreshState::Absent),
        Just(ArtifactsDirFreshState::EmptyDir),
        Just(ArtifactsDirFreshState::NonEmptyOrInvalid),
    ]
}

fn arb_observation() -> impl Strategy<Value = FreshStateDirObservation> {
    (
        arb_event_log(),
        arb_context_log(),
        arb_plan_bindings(),
        arb_artifacts_dir(),
        any::<bool>(),
        any::<bool>(),
        any::<bool>(),
    )
        .prop_map(
            |(
                event_log,
                context_log,
                plan_bindings,
                artifacts_dir,
                has_log_temp_files,
                has_bindings_temp_files,
                has_other_entries,
            )| FreshStateDirObservation {
                event_log,
                context_log,
                plan_bindings,
                artifacts_dir,
                has_log_temp_files,
                has_bindings_temp_files,
                has_other_entries,
            },
        )
}

mod is_unstarted_without_event_log {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(512))]

        #[test]
        fn satisfies_app_43_unstarted_without_event_log_biconditional(obs in arb_observation()) {
            let expected = obs.event_log == EventLogFreshState::Absent
                && matches!(
                    obs.context_log,
                    ContextLogFreshState::Absent | ContextLogFreshState::Empty
                )
                && obs.plan_bindings == PlanBindingsFreshState::Absent
                && obs.artifacts_dir == ArtifactsDirFreshState::Absent
                && !obs.has_bindings_temp_files
                && !obs.has_other_entries;
            prop_assert_eq!(is_unstarted_without_event_log(obs), expected);
        }
    }
}

mod classify_fresh_start {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(512))]

        #[test]
        fn satisfies_verus_fresh_start_partition_and_damage_invariants(obs in arb_observation()) {
            let decision = classify_fresh_start(obs);
            match obs.event_log {
                EventLogFreshState::HasPersistedEvents => {
                    prop_assert_eq!(decision, FreshStartDecision::RefuseAlreadyStarted);
                }
                EventLogFreshState::Absent => {
                    if is_unstarted_without_event_log(obs) {
                        prop_assert_eq!(decision, FreshStartDecision::StartFresh);
                    } else {
                        prop_assert_eq!(decision, FreshStartDecision::RefuseMissingEventLogDamage);
                    }
                }
                EventLogFreshState::Empty | EventLogFreshState::TornFirstLine => {
                    let torn_equiv = classify_fresh_start(FreshStateDirObservation {
                        event_log: EventLogFreshState::Empty,
                        ..obs
                    });
                    prop_assert_eq!(decision, torn_equiv);
                    if obs.has_other_entries
                        || obs.artifacts_dir == ArtifactsDirFreshState::NonEmptyOrInvalid
                        || obs.plan_bindings == PlanBindingsFreshState::Invalid
                    {
                        prop_assert_eq!(decision, FreshStartDecision::RefuseNonEmpty);
                    } else if obs.plan_bindings == PlanBindingsFreshState::Valid {
                        prop_assert_eq!(decision, FreshStartDecision::StartReplacingBindings);
                    } else {
                        prop_assert_eq!(decision, FreshStartDecision::StartFresh);
                    }
                }
            }
        }
    }
}

mod classify_symbiote_temp_file_name {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(256))]

        #[test]
        fn round_trips_canonical_names_and_rejects_non_canonical_or_unknown(
            kind_idx in 0u8..3,
            owner in 1u64..=u64::MAX,
            seq in 0u64..=u64::MAX,
            bad_suffix in "[^0-9]{1,8}",
        ) {
            let (prefix, expected_kind) = match kind_idx {
                0 => (".event_log.jsonl.tmp.", SymbioteTempFileKind::EventLog),
                1 => (".contexts.jsonl.tmp.", SymbioteTempFileKind::ContextLog),
                _ => (".plan_bindings.json.tmp.", SymbioteTempFileKind::PlanBindings),
            };
            let valid_name = format!("{prefix}{owner}.{seq}");
            prop_assert_eq!(classify_symbiote_temp_file_name(&valid_name), Some(expected_kind));

            // Zero owner is always rejected.
            prop_assert_eq!(
                classify_symbiote_temp_file_name(&format!("{prefix}0.{seq}")),
                None
            );
            // Zero seq is accepted for any positive owner.
            prop_assert_eq!(
                classify_symbiote_temp_file_name(&format!("{prefix}{owner}.0")),
                Some(expected_kind)
            );
            // Leading zero on owner or seq is rejected.
            prop_assert_eq!(
                classify_symbiote_temp_file_name(&format!("{prefix}0{owner}.{seq}")),
                None
            );
            prop_assert_eq!(
                classify_symbiote_temp_file_name(&format!("{prefix}{owner}.0{seq}")),
                None
            );
            // Missing dot separator is rejected.
            prop_assert_eq!(
                classify_symbiote_temp_file_name(&format!("{prefix}{owner}")),
                None
            );
            // Extra dot or non-digit characters in owner/seq are rejected.
            prop_assert_eq!(
                classify_symbiote_temp_file_name(&format!("{prefix}{owner}.{seq}.1")),
                None
            );
            prop_assert_eq!(
                classify_symbiote_temp_file_name(&format!("{prefix}{owner}{bad_suffix}.{seq}")),
                None
            );
            prop_assert_eq!(
                classify_symbiote_temp_file_name(&format!("{prefix}{owner}.{seq}{bad_suffix}")),
                None
            );
            // Overflow beyond u64::MAX is rejected.
            prop_assert_eq!(
                classify_symbiote_temp_file_name(&format!("{prefix}18446744073709551616.{seq}")),
                None
            );
            prop_assert_eq!(
                classify_symbiote_temp_file_name(&format!("{prefix}{owner}.18446744073709551616")),
                None
            );
            // Unknown prefix is rejected.
            prop_assert_eq!(
                classify_symbiote_temp_file_name(&format!(".unknown.tmp.{owner}.{seq}")),
                None
            );
        }
    }
}

mod is_valid_bindings_temp_prefix {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(128))]

        #[test]
        fn accepts_matching_prefixes_and_rejects_mismatched_or_oversized_buffers(
            cut in 0usize..=18,
            tail in proptest::collection::vec(any::<u8>(), 0..64),
            flip_idx in 0usize..18,
            flip_mask in 1u8..=u8::MAX,
        ) {
            let prefix = b"{\"format_version\":";
            prop_assert!(is_valid_bindings_temp_prefix(&prefix[..cut]));

            let mut full = prefix.to_vec();
            full.extend_from_slice(&tail);
            prop_assert!(is_valid_bindings_temp_prefix(&full));

            let mut corrupted = prefix.to_vec();
            corrupted[flip_idx] ^= flip_mask;
            prop_assert!(!is_valid_bindings_temp_prefix(&corrupted));

            // Boundary check at MAX_PLAN_BINDINGS_BYTES (4 MiB) vs MAX_PLAN_BINDINGS_BYTES + 1.
            if cut == 0 {
                let mut at_limit = vec![b' '; 4 * 1024 * 1024];
                at_limit[..prefix.len()].copy_from_slice(prefix);
                prop_assert!(is_valid_bindings_temp_prefix(&at_limit));
                at_limit.push(b' ');
                prop_assert!(!is_valid_bindings_temp_prefix(&at_limit));
            }
        }
    }
}
