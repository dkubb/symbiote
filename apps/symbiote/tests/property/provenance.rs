use proptest::prelude::*;
use serde_json::json;
use symbiote_kernel::{JobId, SessionId};
use symbiote_runtime::{ArtifactStore as _, InMemoryArtifactStore};

use super::{
    GitCommitOid, ReconcileRationaleProvenance, WorktreeCommitChange, WorktreeCommitProvenance,
    WorktreeCommitSpan, load_reconcile_rationale_artifact, load_worktree_commit_span,
};
use crate::cli::ReconcileEvidence;
use crate::reconcile::derive_retry_witness_id;

mod git_commit_oid {
    use super::*;

    proptest! {
        #[test]
        fn accepts_valid_lowercase_hex_oids_and_classifies_sha1_and_sha256(
            raw in "[0-9a-f]{40,64}",
        ) {
            let oid = GitCommitOid::try_new(raw.clone());
            prop_assert!(oid.is_ok());
            if let Ok(valid) = oid {
                prop_assert_eq!(valid.as_str(), raw.as_str());
                prop_assert_eq!(valid.is_sha1(), raw.len() == 40);
                prop_assert_eq!(valid.is_sha256(), raw.len() == 64);
                prop_assert_eq!(valid.first_byte(), raw.as_bytes()[0]);
            }
        }
    }
}

mod worktree_commit_span {
    use super::*;

    proptest! {
        #[test]
        fn classifies_change_and_round_trips_through_artifact_store(
            start_raw in "[0-9a-f]{40}",
            end_raw in prop::option::of("[0-9a-f]{40}"),
        ) {
            let Ok(start) = GitCommitOid::try_new(start_raw) else {
                return Err(TestCaseError::fail("valid start OID"));
            };
            let span = match end_raw {
                Some(raw) => {
                    let Ok(end) = GitCommitOid::try_new(raw) else {
                        return Err(TestCaseError::fail("valid end OID"));
                    };
                    WorktreeCommitSpan::completed(start.clone(), end)
                }
                None => WorktreeCommitSpan::started(start.clone()),
            };
            let expected_change = match &span.end_commit {
                None => WorktreeCommitChange::InProgress,
                Some(end) if *end == span.start_commit => WorktreeCommitChange::Unchanged,
                Some(_) => WorktreeCommitChange::Changed,
            };
            prop_assert_eq!(span.change(), expected_change);
            prop_assert_eq!(span.is_complete(), span.end_commit.is_some());

            let mut store = InMemoryArtifactStore::new();
            let Ok(bytes) = serde_json::to_vec(&json!({
                "format_version": 1,
                "kind": "worktree_commit_span",
                "start_commit": span.start_commit.as_str(),
                "end_commit": span.end_commit.as_ref().map(GitCommitOid::as_str),
            })) else {
                return Err(TestCaseError::fail("serialize span"));
            };
            let Ok(digest) = store.put(&bytes) else {
                return Err(TestCaseError::fail("put span"));
            };
            prop_assert_eq!(
                load_worktree_commit_span(&store, &digest),
                WorktreeCommitProvenance::Resolved { artifact_digest: digest, span }
            );
        }
    }
}

mod reconcile_rationale_artifact {
    use super::*;

    proptest! {
        #[test]
        fn round_trips_rationale_and_witness_binding(
            session_raw in 1u64..=16,
            job_raw in 1u64..=32,
            text in "[a-zA-Z0-9 _.-]{1,64}",
            with_witness in any::<bool>(),
        ) {
            let Ok(evidence) = ReconcileEvidence::try_new(text) else {
                return Ok(());
            };
            let Some(sid) = SessionId::try_from_u64(session_raw) else {
                return Err(TestCaseError::fail("valid SessionId"));
            };
            let Some(job) = JobId::try_from_u64(job_raw) else {
                return Err(TestCaseError::fail("valid JobId"));
            };
            let witness = with_witness.then(|| derive_retry_witness_id(sid, job, &evidence));
            let mut store = InMemoryArtifactStore::new();
            let Ok(bytes) = serde_json::to_vec(&json!({
                "format_version": 1,
                "kind": "reconcile_rationale",
                "rationale": evidence.as_str(),
            })) else {
                return Err(TestCaseError::fail("serialize rationale"));
            };
            let Ok(digest) = store.put(&bytes) else {
                return Err(TestCaseError::fail("put rationale"));
            };
            prop_assert_eq!(
                load_reconcile_rationale_artifact(&store, Some(sid), job, witness, &digest),
                ReconcileRationaleProvenance::Resolved {
                    witness_id: witness,
                    artifact_digest: digest,
                    rationale: evidence,
                }
            );
        }
    }
}
