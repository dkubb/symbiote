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
        fn accepts_exact_sha1_or_sha256_and_rejects_intermediate_lengths(
            raw in prop_oneof!["[0-9a-f]{40}", "[0-9a-f]{64}"],
            bad_len in prop_oneof![0usize..40, 41usize..64, 65usize..80],
        ) {
            let oid = GitCommitOid::try_new(raw.clone());
            prop_assert!(oid.is_ok());
            if let Ok(valid) = oid {
                prop_assert_eq!(valid.as_str(), raw.as_str());
                prop_assert_eq!(valid.is_sha1(), raw.len() == 40);
                prop_assert_eq!(valid.is_sha256(), raw.len() == 64);
            }
            prop_assert!(GitCommitOid::try_new("a".repeat(bad_len)).is_err());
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
                WorktreeCommitProvenance::Resolved { artifact_digest: digest, span: span.clone() }
            );
            for alg in [
                symbiote_kernel::DigestAlgorithm::Sha256,
                symbiote_kernel::DigestAlgorithm::Fnv1a128,
            ] {
                let Ok(labeled) = store.put_with_algorithm(alg, &bytes) else {
                    return Err(TestCaseError::fail("put labeled span"));
                };
                prop_assert_eq!(
                    load_worktree_commit_span(&store, &labeled),
                    WorktreeCommitProvenance::Resolved {
                        artifact_digest: labeled,
                        span: span.clone(),
                    }
                );
            }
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
                    rationale: evidence.clone(),
                }
            );
            for alg in [
                symbiote_kernel::DigestAlgorithm::Sha256,
                symbiote_kernel::DigestAlgorithm::Fnv1a128,
            ] {
                let Ok(labeled) = store.put_with_algorithm(alg, &bytes) else {
                    return Err(TestCaseError::fail("put labeled rationale"));
                };
                prop_assert_eq!(
                    load_reconcile_rationale_artifact(&store, Some(sid), job, witness, &labeled),
                    ReconcileRationaleProvenance::Resolved {
                        witness_id: witness,
                        artifact_digest: labeled,
                        rationale: evidence.clone(),
                    }
                );
            }
        }
    }
}

mod complete_provenance_surface {
    use core::str::FromStr;
    use std::fs::{self, File};
    use std::io;
    use std::path::Path;

    use proptest::prelude::*;
    use serde_json::json;
    use symbiote_kernel::{ArtifactDigest, JobId, RetryWitnessId, SessionId};
    use symbiote_runtime::{
        ArtifactLookup, ArtifactStatus, ArtifactStore, ArtifactStoreError, InMemoryArtifactStore,
        LogTailHealth,
    };

    #[cfg(unix)]
    use super::super::sync_provenance_dir_with;
    use super::super::{
        DurableProvenanceIndex, GitCommitOid, MAX_PROVENANCE_ARTIFACT_BYTES,
        MAX_RECONCILE_PROVENANCE_PER_JOB, PROVENANCE_LOG_FILE_NAME, ProvenanceAppendOps,
        ProvenanceFormatVersion, ProvenanceIndex, ReconcileProvenanceList,
        ReconcileRationaleProvenance, WorktreeCommitChange, WorktreeCommitProvenance,
        WorktreeCommitSpan, append_provenance_bytes_with, is_safe_git_ref_name,
        load_provenance_index_readonly, load_provenance_index_readonly_with_health,
        load_provenance_log_with, load_reconcile_rationale_artifact, load_worktree_commit_span,
        parse_provenance_index_bytes_with_max_lines, probe_git_head_oid, read_bounded_reader_utf8,
        read_provenance_index_from_reader, record_reconcile_rationale_provenance,
        record_worktree_commit_provenance, store_reconcile_rationale_artifact,
        store_worktree_commit_span,
    };
    use crate::cli::ReconcileEvidence;
    use crate::reconcile::derive_retry_witness_id;
    use crate::status::{OpenReadOnlyRegularError, ProvenanceLogTailHealth};

    struct ErrReader;

    impl io::Read for ErrReader {
        fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
            Err(io::Error::other("injected read failure"))
        }
    }

    struct ConfigurableArtifactStore {
        fail_put: bool,
        override_get: Option<ArtifactLookup>,
        inner: InMemoryArtifactStore,
    }

    impl ConfigurableArtifactStore {
        fn new(fail_put: bool, override_get: Option<ArtifactLookup>) -> Self {
            Self { fail_put, override_get, inner: InMemoryArtifactStore::new() }
        }
    }

    impl ArtifactStore for ConfigurableArtifactStore {
        fn put(&mut self, bytes: &[u8]) -> Result<ArtifactDigest, ArtifactStoreError> {
            if self.fail_put {
                Err(ArtifactStoreError::PayloadTooLarge { size: 1, max_bytes: 0 })
            } else {
                self.inner.put(bytes)
            }
        }

        fn get(&self, digest: &ArtifactDigest) -> ArtifactLookup {
            if let Some(ref ov) = self.override_get { ov.clone() } else { self.inner.get(digest) }
        }
    }

    use std::fmt::Write as _;

    struct FailSerialize;

    impl serde::Serialize for FailSerialize {
        fn serialize<S: serde::Serializer>(&self, _s: S) -> Result<S::Ok, S::Error> {
            Err(serde::ser::Error::custom("serialize boom"))
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(4))]

        #[test]
        fn covers_git_head_probing_worktrees_packed_refs_and_ref_validation(
            oid_a_raw in "[0-9a-f]{40}",
            oid_b_raw in "[0-9a-f]{40}",
            slug in "[a-z0-9]{2,8}",
        ) {
            // Version domain, WorktreeCommitChange, WorktreeCommitSpan::clone, ReconcileProvenanceList
            let current = ProvenanceFormatVersion::CURRENT.as_u8();
            prop_assert_eq!(
                ProvenanceFormatVersion::from_str(&current.to_string()),
                Ok(ProvenanceFormatVersion::CURRENT)
            );
            prop_assert!(ProvenanceFormatVersion::from_str("abc").is_err());
            prop_assert!(ProvenanceFormatVersion::from_str(&(current + 1).to_string()).is_err());
            prop_assert_eq!(ProvenanceFormatVersion::CURRENT.to_string(), current.to_string());
            for &ch in WorktreeCommitChange::members() {
                prop_assert_eq!(WorktreeCommitChange::parse(ch.as_str()), Ok(ch));
            }

            if let (Ok(oid_a), Ok(oid_b), Ok(d1), Ok(ev1)) = (
                GitCommitOid::try_new(oid_a_raw),
                GitCommitOid::try_new(oid_b_raw),
                ArtifactDigest::from_bytes(b"rec-1"),
                ReconcileEvidence::from_str("checked"),
            ) {
                let same_span = WorktreeCommitSpan::completed(oid_a.clone(), oid_a.clone());
                prop_assert_eq!(same_span.clone().change(), WorktreeCommitChange::Unchanged);
                let rec_item = ReconcileRationaleProvenance::Resolved {
                    witness_id: None,
                    artifact_digest: d1,
                    rationale: ev1,
                };
                if let Ok(list) = ReconcileProvenanceList::try_new(vec![rec_item.clone()]) {
                    let s: &[ReconcileRationaleProvenance] = &list;
                    prop_assert_eq!(s.len(), 1);
                    prop_assert_eq!(list.as_slice().len(), 1);
                }
                prop_assert!(
                    ReconcileProvenanceList::try_new(vec![
                        rec_item;
                        MAX_RECONCILE_PROVENANCE_PER_JOB + 1
                    ])
                    .is_err()
                );

                // read_bounded_reader_utf8: Ok, too big, invalid utf8, io err
                prop_assert_eq!(read_bounded_reader_utf8(&mut &b"hello"[..], 5), Some("hello".to_owned()));
                prop_assert_eq!(read_bounded_reader_utf8(&mut &b"hello!"[..], 5), None);
                prop_assert_eq!(read_bounded_reader_utf8(&mut &[0xffu8][..], 5), None);
                prop_assert_eq!(read_bounded_reader_utf8(&mut ErrReader, 5), None);

                // is_safe_git_ref_name
                prop_assert!(!is_safe_git_ref_name(""));
                prop_assert!(!is_safe_git_ref_name("/refs/heads/main"));
                prop_assert!(!is_safe_git_ref_name("refs/heads/a\0b"));
                prop_assert!(!is_safe_git_ref_name("refs\\heads\\main"));
                prop_assert!(!is_safe_git_ref_name("refs//heads/main"));
                prop_assert!(!is_safe_git_ref_name("refs/./main"));
                prop_assert!(!is_safe_git_ref_name("refs/../main"));
                prop_assert!(is_safe_git_ref_name("refs/heads/main"));

                // Probe non-git dir, standard .git dir, loose ref, symref cycle, unsafe symref, packed-refs
                let base = std::env::temp_dir().join(format!("sym-prov-git-{}-{slug}", std::process::id()));
                drop(fs::remove_dir_all(&base));
                let non_git = base.join("nogit");
                prop_assert!(fs::create_dir_all(&non_git).is_ok());
                // Non-git dir inside /tmp (assuming /tmp has no .git)
                drop(probe_git_head_oid(&non_git));

                let std_repo = base.join("std_repo");
                let dot_git = std_repo.join(".git");
                prop_assert!(fs::create_dir_all(dot_git.join("refs/heads")).is_ok());
                let nested = std_repo.join("sub/dir");
                prop_assert!(fs::create_dir_all(&nested).is_ok());

                // Detached HEAD
                let head_a = format!("{}\n", oid_a.as_str());
                let head_b = format!("{}\n", oid_b.as_str());
                prop_assert!(fs::write(dot_git.join("HEAD"), &head_a).is_ok());
                prop_assert_eq!(probe_git_head_oid(&nested), Some(oid_a.clone()));
                // Unsafe ref in HEAD
                prop_assert!(fs::write(dot_git.join("HEAD"), "ref: ../escape\n").is_ok());
                prop_assert_eq!(probe_git_head_oid(&nested), None);
                // Loose ref
                prop_assert!(fs::write(dot_git.join("HEAD"), "ref: refs/heads/main\n").is_ok());
                prop_assert!(fs::write(dot_git.join("refs/heads/main"), &head_b).is_ok());
                prop_assert_eq!(probe_git_head_oid(&nested), Some(oid_b.clone()));
                // Symref loop exceeding MAX_GIT_SYMREF_DEPTH
                prop_assert!(fs::write(dot_git.join("refs/heads/main"), "ref: refs/heads/main\n").is_ok());
                prop_assert_eq!(probe_git_head_oid(&nested), None);
                // Packed refs (comment, peeled, blank, malformed no-space line, non-matching, matching)
                drop(fs::remove_file(dot_git.join("refs/heads/main")));
                let packed_body = format!(
                    "# comment\n\nmalformed_no_space\n^{}\n{} refs/heads/other\n{} refs/heads/main\n",
                    oid_a.as_str(),
                    oid_a.as_str(),
                    oid_b.as_str()
                );
                prop_assert!(fs::write(dot_git.join("packed-refs"), &packed_body).is_ok());
                prop_assert_eq!(probe_git_head_oid(&nested), Some(oid_b.clone()));
                // Unborn branch not in packed-refs & missing HEAD file
                prop_assert!(fs::write(dot_git.join("HEAD"), "ref: refs/heads/unborn\n").is_ok());
                prop_assert_eq!(probe_git_head_oid(&nested), None);
                drop(fs::remove_file(dot_git.join("HEAD")));
                prop_assert_eq!(probe_git_head_oid(&nested), None);

                // Linked worktree (.git file): invalid UTF-8, missing gitdir: prefix, empty gitdir, missing target dir,
                // non-file/non-dir (.git FIFO), absolute gitdir without commondir, relative gitdir with commondir
                let wt_bad = base.join("wt_bad");
                prop_assert!(fs::create_dir_all(&wt_bad).is_ok());
                prop_assert!(fs::write(wt_bad.join(".git"), [0xffu8, 0xfe]).is_ok());
                prop_assert_eq!(probe_git_head_oid(&wt_bad), None);
                prop_assert!(fs::write(wt_bad.join(".git"), "not-a-gitdir-line\n").is_ok());
                prop_assert_eq!(probe_git_head_oid(&wt_bad), None);
                prop_assert!(fs::write(wt_bad.join(".git"), "gitdir:   \n").is_ok());
                prop_assert_eq!(probe_git_head_oid(&wt_bad), None);
                prop_assert!(fs::write(wt_bad.join(".git"), "gitdir: nonexistent-dir\n").is_ok());
                prop_assert_eq!(probe_git_head_oid(&wt_bad), None);
                #[cfg(unix)]
                {
                    let wt_fifo = base.join("wt_fifo");
                    prop_assert!(fs::create_dir_all(&wt_fifo).is_ok());
                    let fifo_path = wt_fifo.join(".git");
                    #[expect(
                        clippy::disallowed_methods,
                        reason = "creates a Unix FIFO fixture to test non-regular .git path rejection"
                    )]
                    let mkfifo_ok = std::process::Command::new("mkfifo")
                        .arg(&fifo_path)
                        .status()
                        .is_ok_and(|s| s.success());
                    if mkfifo_ok {
                        drop(probe_git_head_oid(&wt_fifo));
                    }
                }

                let common = base.join("common_git");
                let wt_git = common.join("worktrees/w1");
                let wt_dir = base.join("wt_work");
                prop_assert!(fs::create_dir_all(common.join("refs/heads")).is_ok());
                prop_assert!(fs::create_dir_all(&wt_git).is_ok());
                prop_assert!(fs::create_dir_all(&wt_dir).is_ok());
                // Standard .git directory (meta.is_dir() == true)
                let std_repo = base.join("std_repo");
                prop_assert!(fs::create_dir_all(std_repo.join(".git")).is_ok());
                prop_assert!(fs::write(std_repo.join(".git/HEAD"), &head_a).is_ok());
                prop_assert_eq!(probe_git_head_oid(&std_repo), Some(oid_a.clone()));

                // Absolute gitdir without commondir
                let abs_gitdir = format!("gitdir: {}\n", wt_git.display());
                prop_assert!(fs::write(wt_dir.join(".git"), &abs_gitdir).is_ok());
                prop_assert!(fs::write(wt_git.join("HEAD"), &head_a).is_ok());
                prop_assert_eq!(probe_git_head_oid(&wt_dir), Some(oid_a.clone()));
                // Relative gitdir + commondir -> loose ref in common_dir, packed-refs in common_dir, packed-refs in git_dir
                prop_assert!(fs::write(wt_dir.join(".git"), "gitdir: ../common_git/worktrees/w1\n").is_ok());
                prop_assert!(fs::write(wt_git.join("commondir"), "../..\n").is_ok());
                prop_assert!(fs::write(wt_git.join("HEAD"), "ref: refs/heads/shared\n").is_ok());
                prop_assert!(fs::write(common.join("refs/heads/shared"), &head_b).is_ok());
                prop_assert_eq!(probe_git_head_oid(&wt_dir), Some(oid_b.clone()));
                drop(fs::remove_file(common.join("refs/heads/shared")));
                // packed-refs in git_dir (absent in common_dir)
                let wt_packed = format!("{} refs/heads/shared\n", oid_a.as_str());
                prop_assert!(fs::write(wt_git.join("packed-refs"), &wt_packed).is_ok());
                prop_assert_eq!(probe_git_head_oid(&wt_dir), Some(oid_a));

                drop(fs::remove_dir_all(&base));
            }
        }

        #[test]
        fn covers_artifact_codecs_index_validation_and_durable_append_error_paths(
            oid_raw in "[0-9a-f]{40}",
            slug in "[a-z0-9]{2,8}",
        ) {
            if let (Ok(oid), Ok(ev_text)) = (
                GitCommitOid::try_new(oid_raw),
                ReconcileEvidence::from_str("operator confirmed exit"),
            ) {
                let span = WorktreeCommitSpan::completed(oid.clone(), oid);
                let sid = SessionId::const_new::<1>();
                let job = JobId::const_new::<1>();

                // encode_json_bytes error path via failing Serialize
                prop_assert!(super::super::encode_json_bytes(&FailSerialize, "f").is_err());

                // Store Ok and Put Err
                let mut ok_store = ConfigurableArtifactStore::new(false, None);
                let mut fail_store = ConfigurableArtifactStore::new(true, None);
                let d_wt = store_worktree_commit_span(&mut ok_store, &span);
                prop_assert!(d_wt.is_ok());
                prop_assert!(store_worktree_commit_span(&mut fail_store, &span).is_err());
                let d_rec = store_reconcile_rationale_artifact(&mut ok_store, &ev_text);
                prop_assert!(d_rec.is_ok());
                prop_assert!(store_reconcile_rationale_artifact(&mut fail_store, &ev_text).is_err());

                // Load Resolved on ConfigurableArtifactStore so every monomorphization arm is covered
                if let Ok(ref valid_d) = d_wt {
                    let is_res = matches!(
                        load_worktree_commit_span(&ok_store, valid_d),
                        WorktreeCommitProvenance::Resolved { .. }
                    );
                    prop_assert!(is_res);
                }
                if let Ok(ref valid_r) = d_rec {
                    let is_rec_res = matches!(
                        load_reconcile_rationale_artifact(&ok_store, Some(sid), job, None, valid_r),
                        ReconcileRationaleProvenance::Resolved { .. }
                    );
                    prop_assert!(is_rec_res);
                }

                // Load Unavailable + every decode error for worktree_commit_span
                if let Ok(valid_d) = d_wt {
                    let unavail_store = ConfigurableArtifactStore::new(
                        false,
                        Some(ArtifactLookup::Unavailable(ArtifactStatus::DurablyMissing)),
                    );
                    let is_unavail = matches!(
                        load_worktree_commit_span(&unavail_store, &valid_d),
                        WorktreeCommitProvenance::Unavailable { status: ArtifactStatus::DurablyMissing, .. }
                    );
                    prop_assert!(is_unavail);

                    // Digest mismatch
                    let mismatch_store = ConfigurableArtifactStore::new(
                        false,
                        Some(ArtifactLookup::Available(b"tampered".to_vec())),
                    );
                    let is_mis = matches!(
                        load_worktree_commit_span(&mismatch_store, &valid_d),
                        WorktreeCommitProvenance::Unavailable { status: ArtifactStatus::Invalid, .. }
                    );
                    prop_assert!(is_mis);

                    // Oversized, invalid JSON, bad version, bad kind, bad start_commit, bad end_commit
                    let bad_wt_payloads: Vec<Vec<u8>> = vec![
                        vec![b'a'; MAX_PROVENANCE_ARTIFACT_BYTES + 1],
                        b"{not json".to_vec(),
                        serde_json::to_vec(&json!({"format_version": 2, "kind": "worktree_commit_span", "start_commit": span.start_commit.as_str(), "end_commit": null})).unwrap_or_default(),
                        serde_json::to_vec(&json!({"format_version": 1, "kind": "wrong", "start_commit": span.start_commit.as_str(), "end_commit": null})).unwrap_or_default(),
                        serde_json::to_vec(&json!({"format_version": 1, "kind": "worktree_commit_span", "start_commit": "bad", "end_commit": null})).unwrap_or_default(),
                        serde_json::to_vec(&json!({"format_version": 1, "kind": "worktree_commit_span", "start_commit": span.start_commit.as_str(), "end_commit": "bad"})).unwrap_or_default(),
                    ];
                    for payload in bad_wt_payloads {
                        if let Ok(d) = ArtifactDigest::from_bytes(&payload) {
                            let s = ConfigurableArtifactStore::new(
                                false,
                                Some(ArtifactLookup::Available(payload)),
                            );
                            let inv = matches!(
                                load_worktree_commit_span(&s, &d),
                                WorktreeCommitProvenance::Unavailable { status: ArtifactStatus::Invalid, .. }
                            );
                            prop_assert!(inv);
                        }
                    }
                }

                // Load Unavailable + every decode error for reconcile_rationale
                if let Ok(valid_rd) = d_rec {
                    let unavail_store = ConfigurableArtifactStore::new(
                        false,
                        Some(ArtifactLookup::Unavailable(ArtifactStatus::DurablyMissing)),
                    );
                    let is_unavail = matches!(
                        load_reconcile_rationale_artifact(&unavail_store, Some(sid), job, None, &valid_rd),
                        ReconcileRationaleProvenance::Unavailable { status: ArtifactStatus::DurablyMissing, .. }
                    );
                    prop_assert!(is_unavail);

                    let mismatch_store = ConfigurableArtifactStore::new(
                        false,
                        Some(ArtifactLookup::Available(b"tampered".to_vec())),
                    );
                    let is_mis = matches!(
                        load_reconcile_rationale_artifact(&mismatch_store, Some(sid), job, None, &valid_rd),
                        ReconcileRationaleProvenance::Unavailable { status: ArtifactStatus::Invalid, .. }
                    );
                    prop_assert!(is_mis);

                    let bad_rec_payloads: Vec<Vec<u8>> = vec![
                        vec![b'b'; MAX_PROVENANCE_ARTIFACT_BYTES + 1],
                        b"{bad".to_vec(),
                        serde_json::to_vec(&json!({"format_version": 9, "kind": "reconcile_rationale", "rationale": "ok"})).unwrap_or_default(),
                        serde_json::to_vec(&json!({"format_version": 1, "kind": "wrong", "rationale": "ok"})).unwrap_or_default(),
                        serde_json::to_vec(&json!({"format_version": 1, "kind": "reconcile_rationale", "rationale": "   "})).unwrap_or_default(),
                    ];
                    for payload in bad_rec_payloads {
                        if let Ok(d) = ArtifactDigest::from_bytes(&payload) {
                            let s = ConfigurableArtifactStore::new(
                                false,
                                Some(ArtifactLookup::Available(payload)),
                            );
                            let inv = matches!(
                                load_reconcile_rationale_artifact(&s, Some(sid), job, None, &d),
                                ReconcileRationaleProvenance::Unavailable { status: ArtifactStatus::Invalid, .. }
                            );
                            prop_assert!(inv);
                        }
                    }
                    // Witness mismatch
                    let wrong_witness = RetryWitnessId::const_new::<1>();
                    let actual_witness = derive_retry_witness_id(sid, job, &ev_text);
                    let mismatched = if wrong_witness == actual_witness {
                        RetryWitnessId::const_new::<2>()
                    } else {
                        wrong_witness
                    };
                    let is_wmis = matches!(
                        load_reconcile_rationale_artifact(&ok_store, Some(sid), job, Some(mismatched), &valid_rd),
                        ReconcileRationaleProvenance::Unavailable { status: ArtifactStatus::Invalid, .. }
                    );
                    prop_assert!(is_wmis);
                }

                // ProvenanceIndex parsing: empty, clean, torn, non-UTF8, max_lines, max_bytes, read err, bad JSON,
                // bad fields for WorktreeCommits & ReconcileRationale, dedup, overflow (>17)
                let empty_rep = parse_provenance_index_bytes_with_max_lines(b"", 10);
                prop_assert!(empty_rep.is_ok_and(|r| r.tail_health == LogTailHealth::Clean && r.committed_len == 0));

                if let Ok(valid_d) = ArtifactDigest::from_bytes(b"idx-ok") {
                    let wt_line = format!(
                        "{{\"kind\":\"worktree_commits\",\"format_version\":1,\"job_id\":1,\"artifact_digest\":\"{}\"}}\n",
                        valid_d.as_str()
                    );
                    let torn_input = format!("{wt_line}{{\"kind\":\"partial");
                    let torn_rep = parse_provenance_index_bytes_with_max_lines(torn_input.as_bytes(), 10);
                    prop_assert!(torn_rep.is_ok());
                    if let Ok(r) = torn_rep {
                        prop_assert_eq!(r.tail_health, LogTailHealth::TornTrailingLine);
                        prop_assert_eq!(r.index.worktree_digest(job), Some(&valid_d));
                        prop_assert_eq!(r.index.worktree_commits().len(), 1);
                        prop_assert!(r.index.reconcile_entries(job).is_empty());
                    }

                    // Non-UTF-8, max_lines, invalid JSON, reader I/O err, max_bytes
                    let two_lines = format!("{wt_line}{wt_line}");
                    let bad_json_line = b"{bad\n";
                    prop_assert!(parse_provenance_index_bytes_with_max_lines(&[0xff, b'\n'], 10).is_err());
                    prop_assert!(parse_provenance_index_bytes_with_max_lines(two_lines.as_bytes(), 1).is_err());
                    prop_assert!(parse_provenance_index_bytes_with_max_lines(bad_json_line, 10).is_err());
                    prop_assert!(read_provenance_index_from_reader(Path::new("p"), &mut ErrReader, 1024, 10).is_err());
                    prop_assert!(read_provenance_index_from_reader(Path::new("p"), &mut wt_line.as_bytes(), 4, 10).is_err());

                    // Invalid WorktreeCommits / ReconcileRationale lines
                    let bad_lines = [
                        format!("{{\"kind\":\"worktree_commits\",\"format_version\":2,\"job_id\":1,\"artifact_digest\":\"{}\"}}\n", valid_d.as_str()),
                        format!("{{\"kind\":\"worktree_commits\",\"format_version\":1,\"job_id\":0,\"artifact_digest\":\"{}\"}}\n", valid_d.as_str()),
                        "{\"kind\":\"worktree_commits\",\"format_version\":1,\"job_id\":1,\"artifact_digest\":\"bad\"}\n".to_owned(),
                        format!("{{\"kind\":\"reconcile_rationale\",\"format_version\":2,\"job_id\":1,\"witness_id\":null,\"artifact_digest\":\"{}\"}}\n", valid_d.as_str()),
                        format!("{{\"kind\":\"reconcile_rationale\",\"format_version\":1,\"job_id\":0,\"witness_id\":null,\"artifact_digest\":\"{}\"}}\n", valid_d.as_str()),
                        format!("{{\"kind\":\"reconcile_rationale\",\"format_version\":1,\"job_id\":1,\"witness_id\":0,\"artifact_digest\":\"{}\"}}\n", valid_d.as_str()),
                        "{\"kind\":\"reconcile_rationale\",\"format_version\":1,\"job_id\":1,\"witness_id\":1,\"artifact_digest\":\"bad\"}\n".to_owned(),
                    ];
                    for line in bad_lines {
                        prop_assert!(parse_provenance_index_bytes_with_max_lines(line.as_bytes(), 10).is_err());
                    }

                    // Dedup + overflow > MAX_RECONCILE_PROVENANCE_PER_JOB (17)
                    let mut many = String::new();
                    let dup_line = format!(
                        "{{\"kind\":\"reconcile_rationale\",\"format_version\":1,\"job_id\":1,\"witness_id\":null,\"artifact_digest\":\"{}\"}}\n",
                        valid_d.as_str()
                    );
                    many.push_str(&dup_line);
                    many.push_str(&dup_line); // duplicate ignored
                    for w in 1u64..=(MAX_RECONCILE_PROVENANCE_PER_JOB as u64) {
                        let _ = writeln!(
                            many,
                            "{{\"kind\":\"reconcile_rationale\",\"format_version\":1,\"job_id\":1,\"witness_id\":{w},\"artifact_digest\":\"{}\"}}",
                            valid_d.as_str()
                        );
                    }
                    // 1 (None) + 17 (Some(1..=17)) = 18 -> exceeds 17!
                    prop_assert!(parse_provenance_index_bytes_with_max_lines(many.as_bytes(), 64).is_err());
                }

                // Filesystem load / DurableProvenanceIndex / record_worktree_commit_provenance /
                // record_reconcile_rationale_provenance / append_provenance_bytes_with / sync_provenance_dir_with
                let base = std::env::temp_dir().join(format!("sym-prov-fs-{}-{slug}", std::process::id()));
                drop(fs::remove_dir_all(&base));
                prop_assert!(fs::create_dir_all(&base).is_ok());

                // Missing file -> Missing / empty
                prop_assert_eq!(
                    load_provenance_index_readonly_with_health(&base),
                    Ok((ProvenanceIndex::default(), ProvenanceLogTailHealth::Missing))
                );
                prop_assert_eq!(load_provenance_index_readonly(&base), Ok(ProvenanceIndex::default()));
                let empty_durable = DurableProvenanceIndex::load(&base);
                prop_assert!(empty_durable.is_ok_and(|d| d.index().worktree_commits().is_empty()));

                // Non-regular (directory) & DanglingSymlink & before_read error via load_provenance_log_with
                let non_reg_res = load_provenance_log_with(
                    &base,
                    &mut |_| Err(OpenReadOnlyRegularError::NonRegular),
                    &mut |_| Ok(()),
                );
                prop_assert!(non_reg_res.is_err());
                let dang_res = load_provenance_log_with(
                    &base,
                    &mut |_| Err(OpenReadOnlyRegularError::DanglingSymlink(io::Error::new(io::ErrorKind::NotFound, "dangling"))),
                    &mut |_| Ok(()),
                );
                prop_assert!(dang_res.is_err());

                // Record worktree + reconcile rationale (creates file then appends) + error paths
                prop_assert!(record_worktree_commit_provenance(&base, &mut fail_store, job, &span).is_err());
                let bad_append_dir = base.join("bad_append");
                prop_assert!(fs::create_dir_all(bad_append_dir.join(PROVENANCE_LOG_FILE_NAME)).is_ok());
                prop_assert!(record_worktree_commit_provenance(&bad_append_dir, &mut ok_store, job, &span).is_err());
                prop_assert!(load_provenance_index_readonly_with_health(&bad_append_dir).is_err());
                prop_assert!(DurableProvenanceIndex::load(&bad_append_dir).is_err());

                // Invalid JSON inside provenance.jsonl fails read inside load_provenance_log_with (line 973)
                let corrupt_dir = base.join("corrupt_prov");
                let bad_jsonl = "{bad\n";
                prop_assert!(fs::create_dir_all(&corrupt_dir).is_ok());
                prop_assert!(fs::write(corrupt_dir.join(PROVENANCE_LOG_FILE_NAME), bad_jsonl).is_ok());
                prop_assert!(load_provenance_index_readonly(&corrupt_dir).is_err());

                let recorded_wt = record_worktree_commit_provenance(&base, &mut ok_store, job, &span);
                prop_assert!(recorded_wt.is_ok());
                if let Ok(rec_d) = ArtifactDigest::from_bytes(b"rec-on-disk") {
                    prop_assert!(
                        record_reconcile_rationale_provenance(&base, job, Some(RetryWitnessId::const_new::<3>()), &rec_d)
                            .is_ok()
                    );
                }
                // before_read error on existing file
                let before_err = load_provenance_log_with(
                    &base,
                    &mut crate::status::open_readonly_regular_file,
                    &mut |_| Err(io::Error::other("sync fail")),
                );
                prop_assert!(before_err.is_err());

                // Torn trailing line: first fail truncate_and_sync_file via with_sync (2nd call fails), then succeed!
                let log_path = base.join(PROVENANCE_LOG_FILE_NAME);
                if let Ok(mut f) = fs::OpenOptions::new().append(true).open(&log_path) {
                    use std::io::Write as _;
                    drop(f.write_all(b"{\"partial_torn"));
                }
                let ro_torn = load_provenance_index_readonly_with_health(&base);
                prop_assert!(ro_torn.is_ok_and(|(_, h)| h == ProvenanceLogTailHealth::TornTrailingLine));
                {
                    use std::rc::Rc;
                    use std::sync::atomic::{AtomicUsize, Ordering};
                    let calls = Rc::new(AtomicUsize::new(0));
                    let calls_clone = Rc::clone(&calls);
                    let fail_second_sync = Rc::new(move |f: &File| {
                        let n = calls_clone.fetch_add(1, Ordering::Relaxed);
                        if n == 0 {
                            symbiote_runtime::sync_probe::sync_data(f)
                        } else {
                            Err(io::Error::other("injected truncate sync failure"))
                        }
                    });
                    let dur_err = symbiote_runtime::sync_probe::with_sync(fail_second_sync, || {
                        DurableProvenanceIndex::load(&base)
                    });
                    prop_assert!(dur_err.is_err());
                }
                // Re-append torn bytes (truncate already ran before the 2nd sync failed) and repair cleanly!
                if let Ok(mut f) = fs::OpenOptions::new().append(true).open(&log_path) {
                    use std::io::Write as _;
                    drop(f.write_all(b"{\"partial_torn2"));
                }
                let dur_repaired = DurableProvenanceIndex::load(&base);
                prop_assert!(dur_repaired.is_ok());
                let ro_clean = load_provenance_index_readonly_with_health(&base);
                prop_assert!(ro_clean.is_ok_and(|(_, h)| h == ProvenanceLogTailHealth::Clean));

                // sync_provenance_dir_with error branches
                #[cfg(unix)]
                {
                    prop_assert!(
                        sync_provenance_dir_with(
                            &base,
                            &mut |_| Err(io::Error::other("open dir fail")),
                            &mut |_| Ok(()),
                        )
                        .is_err()
                    );
                    prop_assert!(
                        sync_provenance_dir_with(
                            &base,
                            &mut |p| File::open(p),
                            &mut |_| Err(io::Error::other("sync dir fail")),
                        )
                        .is_err()
                    );
                }

                // append_provenance_bytes_with every error branch (open, meta, non-file, write, sync_file, sync_dir)
                let tmp_f = base.join("append-test.jsonl");
                let empty_json_line = b"{}\n";
                prop_assert!(fs::write(&tmp_f, "").is_ok());
                {
                    let mut open_err = |_: &Path| Err(io::Error::other("open"));
                    let mut meta_ok = File::metadata;
                    let mut write_ok = |_: &mut File, _: &[u8]| Ok(());
                    let mut sync_ok = |_: &File| Ok(());
                    let mut dir_ok = |_: &Path| Ok(());
                    let mut ops = ProvenanceAppendOps {
                        open: &mut open_err,
                        meta: &mut meta_ok,
                        write: &mut write_ok,
                        sync_file: &mut sync_ok,
                        sync_dir: &mut dir_ok,
                    };
                    prop_assert!(append_provenance_bytes_with(&base, &tmp_f, empty_json_line, false, &mut ops).is_err());
                }
                {
                    let mut open_ok = |p: &Path| fs::OpenOptions::new().append(true).open(p);
                    let mut meta_err = |_: &File| Err(io::Error::other("meta"));
                    let mut write_ok = |_: &mut File, _: &[u8]| Ok(());
                    let mut sync_ok = |_: &File| Ok(());
                    let mut dir_ok = |_: &Path| Ok(());
                    let mut ops = ProvenanceAppendOps {
                        open: &mut open_ok,
                        meta: &mut meta_err,
                        write: &mut write_ok,
                        sync_file: &mut sync_ok,
                        sync_dir: &mut dir_ok,
                    };
                    prop_assert!(append_provenance_bytes_with(&base, &tmp_f, empty_json_line, false, &mut ops).is_err());
                }
                {
                    // non-file metadata (open directory `base` instead of file)
                    let mut open_dir = |_: &Path| File::open(&base);
                    let mut meta_ok = File::metadata;
                    let mut write_ok = |_: &mut File, _: &[u8]| Ok(());
                    let mut sync_ok = |_: &File| Ok(());
                    let mut dir_ok = |_: &Path| Ok(());
                    let mut ops = ProvenanceAppendOps {
                        open: &mut open_dir,
                        meta: &mut meta_ok,
                        write: &mut write_ok,
                        sync_file: &mut sync_ok,
                        sync_dir: &mut dir_ok,
                    };
                    prop_assert!(append_provenance_bytes_with(&base, &tmp_f, empty_json_line, false, &mut ops).is_err());
                }
                {
                    let mut open_ok = |p: &Path| fs::OpenOptions::new().append(true).open(p);
                    let mut meta_ok = File::metadata;
                    let mut write_err = |_: &mut File, _: &[u8]| Err(io::Error::other("write"));
                    let mut sync_ok = |_: &File| Ok(());
                    let mut dir_ok = |_: &Path| Ok(());
                    let mut ops = ProvenanceAppendOps {
                        open: &mut open_ok,
                        meta: &mut meta_ok,
                        write: &mut write_err,
                        sync_file: &mut sync_ok,
                        sync_dir: &mut dir_ok,
                    };
                    prop_assert!(append_provenance_bytes_with(&base, &tmp_f, empty_json_line, false, &mut ops).is_err());
                }
                {
                    let mut open_ok = |p: &Path| fs::OpenOptions::new().append(true).open(p);
                    let mut meta_ok = File::metadata;
                    let mut write_ok = |_: &mut File, _: &[u8]| Ok(());
                    let mut sync_err = |_: &File| Err(io::Error::other("sync"));
                    let mut dir_ok = |_: &Path| Ok(());
                    let mut ops = ProvenanceAppendOps {
                        open: &mut open_ok,
                        meta: &mut meta_ok,
                        write: &mut write_ok,
                        sync_file: &mut sync_err,
                        sync_dir: &mut dir_ok,
                    };
                    prop_assert!(append_provenance_bytes_with(&base, &tmp_f, empty_json_line, false, &mut ops).is_err());
                }
                {
                    let mut open_ok = |p: &Path| fs::OpenOptions::new().append(true).open(p);
                    let mut meta_ok = File::metadata;
                    let mut write_ok = |_: &mut File, _: &[u8]| Ok(());
                    let mut sync_ok = |_: &File| Ok(());
                    let mut dir_err = |_: &Path| Err(crate::AppError::Io { operation: "sync", detail: "dir".to_owned() });
                    let mut ops = ProvenanceAppendOps {
                        open: &mut open_ok,
                        meta: &mut meta_ok,
                        write: &mut write_ok,
                        sync_file: &mut sync_ok,
                        sync_dir: &mut dir_err,
                    };
                    prop_assert!(append_provenance_bytes_with(&base, &tmp_f, empty_json_line, false, &mut ops).is_err());
                }

                drop(fs::remove_dir_all(&base));
            }
        }
    }
}
