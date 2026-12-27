//! Verus-verified fresh-start state-directory classification and leftover validation.
//!
//! Pure, zero-I/O decision laws shared across `run-plan`, `sym status`,
//! `run-plan --resume`, and `sym reconcile` so an unstarted state directory
//! (`StatusDisposition::NotStarted`) is never trapped in a dead end while the
//! `@APP-43` missing-`event_log.jsonl` damage boundary and non-empty user
//! directories remain fail-closed.

use super::bindings::MAX_PLAN_BINDINGS_BYTES;

/// Canonical leading bytes emitted by `serde_json` for every `PersistedPlanBindings` file.
const PLAN_BINDINGS_JSON_PREFIX: &[u8] = b"{\"format_version\":";

verin::verus! {
    /// Observed state of `event_log.jsonl` during fresh-start classification.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub enum EventLogFreshState {
        /// `event_log.jsonl` does not exist on disk.
        Absent,
        /// `event_log.jsonl` exists as an empty regular file with zero persisted events.
        Empty,
        /// `event_log.jsonl` exists with zero persisted events and one incomplete trailing line.
        TornFirstLine,
        /// `event_log.jsonl` contains at least one persisted event.
        HasPersistedEvents,
    }

    /// Observed state of `contexts.jsonl` during fresh-start classification.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub enum ContextLogFreshState {
        /// `contexts.jsonl` does not exist on disk.
        Absent,
        /// `contexts.jsonl` exists as a zero-byte regular file.
        Empty,
        /// `contexts.jsonl` exists as a valid non-empty regular file.
        NonEmpty,
    }

    /// Observed state of `plan_bindings.json` during fresh-start classification.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub enum PlanBindingsFreshState {
        /// `plan_bindings.json` does not exist on disk.
        Absent,
        /// `plan_bindings.json` exists and passes full wire validation.
        Valid,
        /// `plan_bindings.json` exists but is malformed, unsupported, or non-regular.
        Invalid,
    }

    /// Observed state of the `artifacts` entry during fresh-start classification.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub enum ArtifactsDirFreshState {
        /// `artifacts` does not exist on disk.
        Absent,
        /// `artifacts` exists as an empty real directory (never a symlink).
        EmptyDir,
        /// `artifacts` exists with entries inside it, or is not a real directory.
        NonEmptyOrInvalid,
    }

    /// Closed classification of a symbiote temporary filename inside a `Session` state directory.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub enum SymbioteTempFileKind {
        /// Temporary file created while materializing `event_log.jsonl`.
        EventLog,
        /// Temporary file created while materializing `contexts.jsonl`.
        ContextLog,
        /// Temporary file created while publishing `plan_bindings.json`.
        PlanBindings,
    }

    /// Complete observed classification of a durable state directory prior to fresh startup.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub struct FreshStateDirObservation {
        /// Observed state of `event_log.jsonl`.
        pub event_log: EventLogFreshState,
        /// Observed state of `contexts.jsonl`.
        pub context_log: ContextLogFreshState,
        /// Observed state of `plan_bindings.json`.
        pub plan_bindings: PlanBindingsFreshState,
        /// Observed state of the `artifacts` entry.
        pub artifacts_dir: ArtifactsDirFreshState,
        /// Whether zero-byte symbiote log temp files (`.event_log.jsonl.tmp.*` or `.contexts.jsonl.tmp.*`) exist.
        pub has_log_temp_files: bool,
        /// Whether validated symbiote bindings temp files (`.plan_bindings.json.tmp.*`) exist.
        pub has_bindings_temp_files: bool,
        /// Whether any unrecognized, non-regular, or post-start entry (such as `provenance.jsonl`) exists.
        pub has_other_entries: bool,
    }

    /// Closed startup decision for a fresh `run-plan` invocation against an existing state directory.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub enum FreshStartDecision {
        /// Directory is empty or holds only clean unstarted symbiote leftovers without `plan_bindings.json`;
        /// publish `plan_bindings.json` non-destructively via exclusive hard-link.
        StartFresh,
        /// Directory holds clean unstarted symbiote leftovers including a validated `plan_bindings.json`
        /// beside an empty or torn-first-line `event_log.jsonl`; atomically replace that verified bindings file.
        StartReplacingBindings,
        /// Directory already contains persisted events; refuse and advise `--resume`.
        RefuseAlreadyStarted,
        /// `event_log.jsonl` is absent beside non-empty or post-log state (`@APP-43` damage boundary).
        RefuseMissingEventLogDamage,
        /// Directory contains invalid, non-empty `artifacts`, or unrecognized entries; refuse without mutating.
        RefuseNonEmpty,
    }

    /// Specification predicate: an existing directory without `event_log.jsonl` is an unstarted
    /// directory (never storage damage) iff it contains at most an empty `contexts.jsonl` and
    /// zero-byte symbiote log creation temp files.
    pub open spec fn spec_unstarted_without_event_log(obs: FreshStateDirObservation) -> bool {
        obs.event_log == EventLogFreshState::Absent
            && matches!(obs.context_log, ContextLogFreshState::Absent | ContextLogFreshState::Empty)
            && obs.plan_bindings == PlanBindingsFreshState::Absent
            && obs.artifacts_dir == ArtifactsDirFreshState::Absent
            && !obs.has_bindings_temp_files
            && !obs.has_other_entries
    }

    /// Specification predicate: a directory whose `event_log.jsonl` exists with zero persisted
    /// events (empty or torn first line) is cleanly startable iff `plan_bindings.json` is not
    /// invalid, `artifacts` is absent or an empty real directory, and no unrecognized or
    /// post-start entries (such as `provenance.jsonl`) exist.
    pub open spec fn spec_unstarted_with_zero_event_log(obs: FreshStateDirObservation) -> bool {
        matches!(obs.event_log, EventLogFreshState::Empty | EventLogFreshState::TornFirstLine)
            && obs.plan_bindings != PlanBindingsFreshState::Invalid
            && obs.artifacts_dir != ArtifactsDirFreshState::NonEmptyOrInvalid
            && !obs.has_other_entries
    }

    /// Verified decision predicate for `@APP-43` unstarted directories without `event_log.jsonl`.
    pub(crate) const fn is_unstarted_without_event_log_verified(
        obs: FreshStateDirObservation,
    ) -> (out: bool)
        ensures
            out <==> spec_unstarted_without_event_log(obs),
    {
        matches!(obs.event_log, EventLogFreshState::Absent)
            && matches!(obs.context_log, ContextLogFreshState::Absent | ContextLogFreshState::Empty)
            && matches!(obs.plan_bindings, PlanBindingsFreshState::Absent)
            && matches!(obs.artifacts_dir, ArtifactsDirFreshState::Absent)
            && !obs.has_bindings_temp_files
            && !obs.has_other_entries
    }

    /// Verified total classification of fresh `run-plan` startup admissibility.
    pub(crate) const fn classify_fresh_start_verified(
        obs: FreshStateDirObservation,
    ) -> (out: FreshStartDecision)
        ensures
            obs.event_log == EventLogFreshState::HasPersistedEvents
                <==> out == FreshStartDecision::RefuseAlreadyStarted,
            (obs.event_log == EventLogFreshState::Absent
                && !spec_unstarted_without_event_log(obs))
                <==> out == FreshStartDecision::RefuseMissingEventLogDamage,
            spec_unstarted_without_event_log(obs)
                ==> out == FreshStartDecision::StartFresh,
            (spec_unstarted_with_zero_event_log(obs)
                && obs.plan_bindings == PlanBindingsFreshState::Absent)
                ==> out == FreshStartDecision::StartFresh,
            (spec_unstarted_with_zero_event_log(obs)
                && obs.plan_bindings == PlanBindingsFreshState::Valid)
                <==> out == FreshStartDecision::StartReplacingBindings,
            (matches!(obs.event_log, EventLogFreshState::Empty | EventLogFreshState::TornFirstLine)
                && !spec_unstarted_with_zero_event_log(obs))
                <==> out == FreshStartDecision::RefuseNonEmpty,
            (out == FreshStartDecision::StartFresh) <==> (
                spec_unstarted_without_event_log(obs)
                    || (spec_unstarted_with_zero_event_log(obs)
                        && obs.plan_bindings == PlanBindingsFreshState::Absent)
            ),
    {
        match obs.event_log {
            EventLogFreshState::HasPersistedEvents => FreshStartDecision::RefuseAlreadyStarted,
            EventLogFreshState::Absent => {
                if is_unstarted_without_event_log_verified(obs) {
                    FreshStartDecision::StartFresh
                } else {
                    FreshStartDecision::RefuseMissingEventLogDamage
                }
            }
            EventLogFreshState::Empty | EventLogFreshState::TornFirstLine => {
                if obs.has_other_entries
                    || matches!(obs.artifacts_dir, ArtifactsDirFreshState::NonEmptyOrInvalid)
                {
                    return FreshStartDecision::RefuseNonEmpty;
                }
                match obs.plan_bindings {
                    PlanBindingsFreshState::Absent => FreshStartDecision::StartFresh,
                    PlanBindingsFreshState::Valid => FreshStartDecision::StartReplacingBindings,
                    PlanBindingsFreshState::Invalid => FreshStartDecision::RefuseNonEmpty,
                }
            }
        }
    }

    /// Proof that `@APP-43` damage cases (missing `event_log.jsonl` beside non-empty
    /// `contexts.jsonl`, `plan_bindings.json`, `artifacts`, bindings temp files, or
    /// any other entry such as `provenance.jsonl`) always refuse as missing-event-log damage.
    proof fn lemma_missing_event_log_with_damage_always_refused(obs: FreshStateDirObservation)
        requires
            obs.event_log == EventLogFreshState::Absent,
            obs.context_log == ContextLogFreshState::NonEmpty
                || obs.plan_bindings != PlanBindingsFreshState::Absent
                || obs.artifacts_dir != ArtifactsDirFreshState::Absent
                || obs.has_bindings_temp_files
                || obs.has_other_entries,
        ensures
            !spec_unstarted_without_event_log(obs),
    {
    }

    /// Proof that non-empty or invalid `artifacts`, invalid `plan_bindings.json`, or any
    /// unrecognized/post-start entry is never admitted for fresh startup.
    proof fn lemma_non_empty_artifacts_or_other_entries_never_started(
        obs: FreshStateDirObservation,
    )
        requires
            obs.artifacts_dir == ArtifactsDirFreshState::NonEmptyOrInvalid
                || obs.plan_bindings == PlanBindingsFreshState::Invalid
                || obs.has_other_entries,
        ensures
            !spec_unstarted_without_event_log(obs),
            !spec_unstarted_with_zero_event_log(obs),
    {
    }

    /// Proof that a torn first line in `event_log.jsonl` (zero persisted events, matching
    /// `sym status` `not_started`) has identical startup admissibility to an empty
    /// `event_log.jsonl`, so early power loss during `SessionStarted` never traps startup.
    proof fn lemma_torn_first_line_matches_empty_event_log_admissibility(
        obs: FreshStateDirObservation,
    )
        requires
            obs.event_log == EventLogFreshState::TornFirstLine,
        ensures
            spec_unstarted_with_zero_event_log(obs)
                == spec_unstarted_with_zero_event_log(
                    FreshStateDirObservation { event_log: EventLogFreshState::Empty, ..obs }
                ),
    {
    }

    /// Proof that replacing an existing `plan_bindings.json` is permitted only when
    /// `event_log.jsonl` is present with zero persisted events, `plan_bindings.json` is
    /// validated, `artifacts` is absent or an empty real directory, and no other entries exist.
    proof fn lemma_replace_bindings_requires_present_zero_event_log_and_valid_bindings(
        obs: FreshStateDirObservation,
    )
        requires
            spec_unstarted_with_zero_event_log(obs),
            obs.plan_bindings == PlanBindingsFreshState::Valid,
        ensures
            matches!(obs.event_log, EventLogFreshState::Empty | EventLogFreshState::TornFirstLine),
            obs.artifacts_dir != ArtifactsDirFreshState::NonEmptyOrInvalid,
            !obs.has_other_entries,
    {
    }
}

/// Return `true` when an existing directory without `event_log.jsonl` is a clean
/// unstarted state directory rather than `@APP-43` storage damage.
#[inline]
#[must_use]
pub const fn is_unstarted_without_event_log(observation: FreshStateDirObservation) -> bool {
    is_unstarted_without_event_log_verified(observation)
}

/// Classify whether a fresh `run-plan` invocation may start in an existing state
/// directory, replace a validated leftover `plan_bindings.json`, or refuse without
/// mutating disk state.
#[inline]
#[must_use]
pub const fn classify_fresh_start(observation: FreshStateDirObservation) -> FreshStartDecision {
    classify_fresh_start_verified(observation)
}

fn is_canonical_positive_u64(s: &str) -> bool {
    matches!(s.as_bytes().first(), Some(b'1'..=b'9'))
        && s.bytes().all(|b| b.is_ascii_digit())
        && s.parse::<u64>().is_ok()
}

fn is_canonical_u64(s: &str) -> bool {
    s == "0" || is_canonical_positive_u64(s)
}

/// Classify a directory entry name as one of Symbiote's exact temporary filenames
/// (`.<artifact>.tmp.<positive_owner_id>.<seq>`), returning `None` for any other name.
#[must_use]
pub fn classify_symbiote_temp_file_name(file_name: &str) -> Option<SymbioteTempFileKind> {
    let (kind, rest) = if let Some(rest) = file_name.strip_prefix(".event_log.jsonl.tmp.") {
        (SymbioteTempFileKind::EventLog, rest)
    } else if let Some(rest) = file_name.strip_prefix(".contexts.jsonl.tmp.") {
        (SymbioteTempFileKind::ContextLog, rest)
    } else {
        let rest = file_name.strip_prefix(".plan_bindings.json.tmp.")?;
        (SymbioteTempFileKind::PlanBindings, rest)
    };
    let (owner, seq) = rest.split_once('.')?;
    (is_canonical_positive_u64(owner) && is_canonical_u64(seq)).then_some(kind)
}

/// Return `true` when `bytes` is empty or matches the canonical JSON prefix written
/// to a temporary `plan_bindings.json` file within `MAX_PLAN_BINDINGS_BYTES`.
#[must_use]
pub fn is_valid_bindings_temp_prefix(bytes: &[u8]) -> bool {
    if bytes.len() > MAX_PLAN_BINDINGS_BYTES {
        return false;
    }
    let check_len = bytes.len().min(PLAN_BINDINGS_JSON_PREFIX.len());
    bytes[..check_len] == PLAN_BINDINGS_JSON_PREFIX[..check_len]
}

#[cfg(test)]
#[path = "../../tests/unit/fresh_state.rs"]
mod tests;

#[cfg(test)]
#[path = "../../tests/property/fresh_state.rs"]
mod proptests;
