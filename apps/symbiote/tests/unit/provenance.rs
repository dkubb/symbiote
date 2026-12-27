#![expect(
    clippy::disallowed_methods,
    reason = "tests exercise real OS clocks, threads, or subprocess fixtures"
)]

use core::str::FromStr as _;
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::json;
use symbiote_kernel::{ArtifactDigest, JobId, RetryWitnessId, SessionId};
use symbiote_runtime::{
    ArtifactLookup, ArtifactStatus, ArtifactStore, ArtifactStoreError, InMemoryArtifactStore,
};

use super::{
    DurableProvenanceIndex, GitCommitOid, MAX_PROVENANCE_ARTIFACT_BYTES,
    MAX_RECONCILE_PROVENANCE_PER_JOB, PROVENANCE_LOG_FILE_NAME, ProvenanceFormatVersion,
    ReconcileProvenanceList, ReconcileRationaleProvenance, WorktreeCommitChange,
    WorktreeCommitProvenance, WorktreeCommitSpan, is_safe_git_ref_name,
    load_provenance_index_readonly, load_provenance_index_readonly_with_health,
    load_reconcile_rationale_artifact, load_worktree_commit_span,
    parse_provenance_index_bytes_with_max_lines, probe_git_head_oid, read_bounded_reader_utf8,
    read_provenance_index_from_reader,
};
use crate::cli::ReconcileEvidence;
use crate::reconcile::derive_retry_witness_id;
use crate::session::AppError;

static PROV_TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempProvDir {
    path: PathBuf,
}

impl TempProvDir {
    fn new(label: &str) -> io::Result<Self> {
        let pid = std::process::id();
        for _ in 0..64 {
            let seq = PROV_TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!("symbiote-prov-unit-{label}-{pid}-{seq}"));
            match fs::create_dir(&path) {
                Ok(()) => return Ok(Self { path }),
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                Err(err) => return Err(err),
            }
        }
        Err(io::Error::new(io::ErrorKind::AlreadyExists, "exhausted temp dir attempts"))
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempProvDir {
    fn drop(&mut self) {
        drop(fs::remove_dir_all(&self.path));
    }
}

struct MismatchArtifactStore {
    blobs: BTreeMap<ArtifactDigest, Vec<u8>>,
}

impl ArtifactStore for MismatchArtifactStore {
    fn put(&mut self, _bytes: &[u8]) -> Result<ArtifactDigest, ArtifactStoreError> {
        Err(ArtifactStoreError::Backend("read-only test store".to_owned()))
    }

    fn get(&self, digest: &ArtifactDigest) -> ArtifactLookup {
        match self.blobs.get(digest) {
            Some(bytes) => ArtifactLookup::Available(bytes.clone()),
            None => ArtifactLookup::Unavailable(ArtifactStatus::DurablyMissing),
        }
    }
}

struct FailingReader;

impl io::Read for FailingReader {
    fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
        Err(io::Error::other("injected read failure"))
    }
}

fn sha1_oid(ch: char) -> Option<GitCommitOid> {
    GitCommitOid::try_new(std::iter::repeat_n(ch, 40).collect::<String>()).ok()
}

fn sha256_oid(ch: char) -> Option<GitCommitOid> {
    GitCommitOid::try_new(std::iter::repeat_n(ch, 64).collect::<String>()).ok()
}

mod domain_types {
    use core::hash::{Hash as _, Hasher as _};
    use std::collections::hash_map::DefaultHasher;

    use super::*;

    #[test]
    fn provenance_format_version_and_git_commit_oid_enforce_bounds() {
        let checked = (|| -> Option<()> {
            assert_eq!(ProvenanceFormatVersion::CURRENT.as_u8(), 1);
            assert_eq!(
                ProvenanceFormatVersion::try_new(core::num::NonZeroU8::MIN),
                Ok(ProvenanceFormatVersion::CURRENT)
            );
            assert!(
                core::num::NonZeroU8::new(2)
                    .is_some_and(|v| ProvenanceFormatVersion::try_new(v).is_err())
            );
            assert_eq!(ProvenanceFormatVersion::CURRENT.to_string(), "1");
            assert_eq!(
                ProvenanceFormatVersion::from_str("1"),
                Ok(ProvenanceFormatVersion::CURRENT)
            );
            assert!(ProvenanceFormatVersion::from_str("0").is_err());
            assert!(ProvenanceFormatVersion::from_str("2").is_err());
            assert!(ProvenanceFormatVersion::from_str("bad").is_err());
            assert_eq!(ProvenanceFormatVersion::CURRENT.into_inner(), core::num::NonZeroU8::MIN);

            let sha1 = GitCommitOid::try_new(format!("  {}  ", "a".repeat(40))).ok()?;
            assert_eq!(sha1.to_string(), sha1.as_str());
            assert_eq!(GitCommitOid::from_str(sha1.as_str()), Ok(sha1.clone()));
            assert_eq!(GitCommitOid::try_new("A".repeat(40)), Ok(sha1.clone()));
            assert!(sha1.is_sha1());
            assert!(!sha1.is_sha256());

            let sha256 = sha256_oid('9')?;
            assert!(!sha256.is_sha1());
            assert!(sha256.is_sha256());

            for invalid_len in [39usize, 41, 63, 65] {
                assert!(GitCommitOid::try_new("a".repeat(invalid_len)).is_err());
            }
            assert!(GitCommitOid::try_new("g".repeat(40)).is_err());
            assert!(GitCommitOid::try_new("g".repeat(64)).is_err());

            let in_progress = WorktreeCommitSpan::started(sha1.clone());
            assert!(!in_progress.is_complete());
            assert_eq!(in_progress.change(), WorktreeCommitChange::InProgress);
            assert_eq!(in_progress.clone(), in_progress);

            let unchanged = WorktreeCommitSpan::completed(sha1.clone(), sha1.clone());
            assert!(unchanged.is_complete());
            assert_eq!(unchanged.change(), WorktreeCommitChange::Unchanged);

            let advanced = WorktreeCommitSpan::completed(sha1, sha1_oid('b')?);
            assert!(advanced.is_complete());
            assert_eq!(advanced.change(), WorktreeCommitChange::Changed);

            for member in WorktreeCommitChange::members() {
                assert_eq!(WorktreeCommitChange::parse(member.as_str()), Ok(*member));
                assert_eq!(member.to_string(), member.as_str());
                assert_eq!(WorktreeCommitChange::from_str(member.as_str()), Ok(*member));
                let encoded = serde_json::to_string(member).ok()?;
                assert_eq!(
                    serde_json::from_str::<WorktreeCommitChange>(&encoded).ok(),
                    Some(*member)
                );
            }
            assert!(WorktreeCommitChange::parse("unknown").is_err());
            assert!(serde_json::from_str::<WorktreeCommitChange>("\"unknown\"").is_err());
            assert!(serde_json::from_str::<WorktreeCommitChange>("123").is_err());

            let ver_json = serde_json::to_string(&ProvenanceFormatVersion::CURRENT).ok()?;
            assert_eq!(
                serde_json::from_str::<ProvenanceFormatVersion>(&ver_json).ok(),
                Some(ProvenanceFormatVersion::CURRENT)
            );
            assert!(serde_json::from_str::<ProvenanceFormatVersion>("0").is_err());
            assert!(serde_json::from_str::<ProvenanceFormatVersion>("2").is_err());
            assert!(serde_json::from_str::<ProvenanceFormatVersion>("\"bad\"").is_err());

            let oid_json = serde_json::to_string(&sha256).ok()?;
            assert_eq!(serde_json::from_str::<GitCommitOid>(&oid_json).ok(), Some(sha256));
            assert!(serde_json::from_str::<GitCommitOid>("\"short\"").is_err());
            assert!(serde_json::from_str::<GitCommitOid>("123").is_err());
            assert_eq!(WorktreeCommitProvenance::default(), WorktreeCommitProvenance::Unrecorded);
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn reconcile_provenance_list_bounds_deref_and_hashes() {
        let checked = (|| -> Option<()> {
            let digest = ArtifactDigest::from_bytes(b"rationale").ok()?;
            let entry = ReconcileRationaleProvenance::Resolved {
                witness_id: Some(RetryWitnessId::const_new::<7>()),
                artifact_digest: digest,
                rationale: ReconcileEvidence::from_str("operator confirmed exit").ok()?,
            };
            let list = ReconcileProvenanceList::try_new(vec![entry.clone()]).ok()?;
            assert_eq!(list.len(), 1);
            assert_eq!(list.as_slice(), core::slice::from_ref(&entry));
            let mut h1 = DefaultHasher::new();
            let mut h2 = DefaultHasher::new();
            list.hash(&mut h1);
            list.clone().hash(&mut h2);
            assert_eq!(h1.finish(), h2.finish());

            assert!(
                ReconcileProvenanceList::try_new(vec![entry; MAX_RECONCILE_PROVENANCE_PER_JOB + 1])
                    .is_err()
            );
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }
}

mod probe_git_head_oid {
    use super::*;

    #[test]
    fn resolves_standard_detached_packed_symref_and_linked_worktree_layouts() {
        let checked = (|| -> Option<()> {
            let tmp = TempProvDir::new("git-probe").ok()?;
            assert_eq!(probe_git_head_oid(tmp.path()), None);

            // Standard repo with loose ref and nested subdirectory lookup.
            let repo = tmp.path().join("repo");
            let sub = repo.join("nested/subdir");
            let git_dir = repo.join(".git");
            fs::create_dir_all(git_dir.join("refs/heads")).ok()?;
            fs::create_dir_all(&sub).ok()?;
            let c1 = sha1_oid('1')?;
            fs::write(git_dir.join("HEAD"), "ref: refs/heads/main\n").ok()?;
            // Unborn branch before ref exists returns None.
            assert_eq!(probe_git_head_oid(&repo), None);
            fs::write(git_dir.join("refs/heads/main"), format!("{}\n", c1.as_str())).ok()?;
            assert_eq!(probe_git_head_oid(&repo), Some(c1.clone()));
            assert_eq!(probe_git_head_oid(&sub), Some(c1.clone()));

            // Symbolic ref chain (depth 2) resolves; self-cycle terminates with None.
            fs::write(git_dir.join("refs/heads/alias"), "ref: refs/heads/main\n").ok()?;
            fs::write(git_dir.join("HEAD"), "ref: refs/heads/alias\n").ok()?;
            assert_eq!(probe_git_head_oid(&repo), Some(c1.clone()));
            fs::write(git_dir.join("refs/heads/cycle"), "ref: refs/heads/cycle\n").ok()?;
            fs::write(git_dir.join("HEAD"), "ref: refs/heads/cycle\n").ok()?;
            assert_eq!(probe_git_head_oid(&repo), None);

            // Detached HEAD resolves directly.
            let c2 = sha1_oid('2')?;
            fs::write(git_dir.join("HEAD"), format!("{}\n", c2.as_str())).ok()?;
            assert_eq!(probe_git_head_oid(&repo), Some(c2));

            // Packed refs fallback ignores blank lines, comments, peeled tags, and other refs.
            let c3 = sha1_oid('3')?;
            let c4 = sha1_oid('4')?;
            fs::write(git_dir.join("HEAD"), "ref: refs/heads/packed-branch\n").ok()?;
            fs::write(
                git_dir.join("packed-refs"),
                format!(
                    "# pack-refs with: peeled\n\nmalformed-without-space\n{} refs/heads/other\n^{}\n{} refs/heads/packed-branch\n",
                    c3.as_str(),
                    c1.as_str(),
                    c4.as_str(),
                ),
            )
            .ok()?;
            assert_eq!(probe_git_head_oid(&repo), Some(c4.clone()));
            fs::write(git_dir.join("HEAD"), "ref: refs/heads/missing-packed\n").ok()?;
            assert_eq!(probe_git_head_oid(&repo), None);

            // Linked worktree with relative gitdir + commondir pointing to shared repo.
            let wt_meta = git_dir.join("worktrees/wt1");
            fs::create_dir_all(&wt_meta).ok()?;
            fs::write(wt_meta.join("commondir"), "../..\n").ok()?;
            let wt_dir = tmp.path().join("wt1");
            fs::create_dir_all(&wt_dir).ok()?;
            fs::write(wt_dir.join(".git"), "gitdir: ../repo/.git/worktrees/wt1\n").ok()?;
            // Loose ref in common_dir.
            fs::write(wt_meta.join("HEAD"), "ref: refs/heads/main\n").ok()?;
            assert_eq!(probe_git_head_oid(&wt_dir), Some(c1));
            // Packed ref in common_dir.
            fs::write(wt_meta.join("HEAD"), "ref: refs/heads/packed-branch\n").ok()?;
            assert_eq!(probe_git_head_oid(&wt_dir), Some(c4));
            // Packed ref in git_dir when absent from common_dir.
            let c5 = sha1_oid('5')?;
            fs::write(wt_meta.join("HEAD"), "ref: refs/heads/wt-only-packed\n").ok()?;
            fs::write(
                wt_meta.join("packed-refs"),
                format!("{} refs/heads/wt-only-packed\n", c5.as_str()),
            )
            .ok()?;
            assert_eq!(probe_git_head_oid(&wt_dir), Some(c5));

            // Linked worktree with absolute gitdir and no commondir file.
            let solo_git = tmp.path().join("solo-gitdir");
            fs::create_dir_all(&solo_git).ok()?;
            let c6 = sha1_oid('6')?;
            fs::write(solo_git.join("HEAD"), format!("{}\n", c6.as_str())).ok()?;
            let solo_wt = tmp.path().join("solo-wt");
            fs::create_dir_all(&solo_wt).ok()?;
            fs::write(solo_wt.join(".git"), format!("gitdir: {}\n", solo_git.display())).ok()?;
            assert_eq!(probe_git_head_oid(&solo_wt), Some(c6));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn rejects_unsafe_ref_names_malformed_gitdir_and_oversized_or_invalid_files() {
        let checked = (|| -> Option<()> {
            assert!(is_safe_git_ref_name("refs/heads/main"));
            assert!(!is_safe_git_ref_name(""));
            assert!(!is_safe_git_ref_name("/refs/heads/main"));
            assert!(!is_safe_git_ref_name("refs/heads/a\0b"));
            assert!(!is_safe_git_ref_name("refs\\heads\\main"));
            assert!(!is_safe_git_ref_name("refs/../HEAD"));
            assert!(!is_safe_git_ref_name("refs/./main"));
            assert!(!is_safe_git_ref_name("refs//main"));

            assert_eq!(read_bounded_reader_utf8(&mut FailingReader, 64), None);
            assert_eq!(read_bounded_reader_utf8(&mut "abcdef".as_bytes(), 4), None);
            assert_eq!(read_bounded_reader_utf8(&mut &[0xffu8, 0xfe][..], 8), None);

            let tmp = TempProvDir::new("git-bad").ok()?;

            // Invalid gitdir pointer forms fail closed to None.
            let bad1 = tmp.path().join("bad1");
            fs::create_dir_all(&bad1).ok()?;
            fs::write(bad1.join(".git"), "not-a-gitdir-prefix\n").ok()?;
            assert_eq!(probe_git_head_oid(&bad1), None);

            let bad2 = tmp.path().join("bad2");
            fs::create_dir_all(&bad2).ok()?;
            fs::write(bad2.join(".git"), "gitdir:   \n").ok()?;
            assert_eq!(probe_git_head_oid(&bad2), None);

            let bad3 = tmp.path().join("bad3");
            fs::create_dir_all(&bad3).ok()?;
            fs::write(bad3.join(".git"), "gitdir: ./does-not-exist\n").ok()?;
            assert_eq!(probe_git_head_oid(&bad3), None);

            // Unsafe ref name inside HEAD fails closed to None.
            let bad4 = tmp.path().join("bad4");
            fs::create_dir_all(bad4.join(".git")).ok()?;
            fs::write(bad4.join(".git/HEAD"), "ref: ../../etc/passwd\n").ok()?;
            assert_eq!(probe_git_head_oid(&bad4), None);

            // Non-regular HEAD (directory) fails closed to None.
            let bad5 = tmp.path().join("bad5");
            fs::create_dir_all(bad5.join(".git/HEAD")).ok()?;
            assert_eq!(probe_git_head_oid(&bad5), None);

            // Non-file non-dir .git entry (Unix FIFO) is skipped cleanly.
            #[cfg(unix)]
            {
                let fifo_repo = tmp.path().join("fifo-repo");
                fs::create_dir_all(&fifo_repo).ok()?;
                let status = std::process::Command::new("mkfifo")
                    .arg(fifo_repo.join(".git"))
                    .status()
                    .ok()?;
                assert!(status.success());
                assert_eq!(probe_git_head_oid(&fifo_repo), None);
            }
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }
}

mod artifact_decoders {
    use super::*;

    #[test]
    fn load_worktree_commit_span_resolves_valid_and_rejects_corrupt_blobs() {
        let checked = (|| -> Option<()> {
            let mut store = InMemoryArtifactStore::new();
            let c1 = sha1_oid('a')?;
            let c2 = sha1_oid('b')?;

            let started_bytes = serde_json::to_vec(&json!({
                "format_version": 1,
                "kind": "worktree_commit_span",
                "start_commit": c1.as_str(),
                "end_commit": null,
            }))
            .ok()?;
            let started_digest = store.put(&started_bytes).ok()?;
            assert_eq!(
                load_worktree_commit_span(&store, &started_digest),
                WorktreeCommitProvenance::Resolved {
                    artifact_digest: started_digest.clone(),
                    span: WorktreeCommitSpan::started(c1.clone()),
                }
            );

            let done_bytes = serde_json::to_vec(&json!({
                "format_version": 1,
                "kind": "worktree_commit_span",
                "start_commit": c1.as_str(),
                "end_commit": c2.as_str(),
            }))
            .ok()?;
            let done_digest = store.put(&done_bytes).ok()?;
            assert_eq!(
                load_worktree_commit_span(&store, &done_digest),
                WorktreeCommitProvenance::Resolved {
                    artifact_digest: done_digest,
                    span: WorktreeCommitSpan::completed(c1.clone(), c2),
                }
            );

            // Missing digest -> DurablyMissing.
            let missing = ArtifactDigest::from_bytes(b"missing-wt").ok()?;
            assert!(matches!(
                load_worktree_commit_span(&store, &missing),
                WorktreeCommitProvenance::Unavailable {
                    status: ArtifactStatus::DurablyMissing,
                    ..
                }
            ));

            // Mismatched digest bytes -> Invalid.
            let mut bad_store = MismatchArtifactStore { blobs: BTreeMap::new() };
            drop(bad_store.blobs.insert(started_digest.clone(), b"tampered".to_vec()));
            assert!(matches!(
                load_worktree_commit_span(&bad_store, &started_digest),
                WorktreeCommitProvenance::Unavailable { status: ArtifactStatus::Invalid, .. }
            ));

            // Oversized payload, malformed JSON, wrong format_version, wrong kind, bad OIDs.
            let bad_payloads: Vec<Vec<u8>> = vec![
                vec![b' '; MAX_PROVENANCE_ARTIFACT_BYTES + 1],
                b"{not-json".to_vec(),
                serde_json::to_vec(&json!({
                    "format_version": 2,
                    "kind": "worktree_commit_span",
                    "start_commit": c1.as_str(),
                    "end_commit": null,
                }))
                .ok()?,
                serde_json::to_vec(&json!({
                    "format_version": 1,
                    "kind": "wrong_kind",
                    "start_commit": c1.as_str(),
                    "end_commit": null,
                }))
                .ok()?,
                serde_json::to_vec(&json!({
                    "format_version": 1,
                    "kind": "worktree_commit_span",
                    "start_commit": "short",
                    "end_commit": null,
                }))
                .ok()?,
                serde_json::to_vec(&json!({
                    "format_version": 1,
                    "kind": "worktree_commit_span",
                    "start_commit": c1.as_str(),
                    "end_commit": "short",
                }))
                .ok()?,
            ];
            for payload in bad_payloads {
                let d = store.put(&payload).ok()?;
                assert!(matches!(
                    load_worktree_commit_span(&store, &d),
                    WorktreeCommitProvenance::Unavailable { status: ArtifactStatus::Invalid, .. }
                ));
            }
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn load_reconcile_rationale_artifact_verifies_integrity_and_witness_binding() {
        let checked = (|| -> Option<()> {
            let mut store = InMemoryArtifactStore::new();
            let sid = SessionId::const_new::<1>();
            let job = JobId::const_new::<3>();
            let evidence = ReconcileEvidence::from_str("operator confirmed worker exited").ok()?;
            let witness = derive_retry_witness_id(sid, job, &evidence);

            let bytes = serde_json::to_vec(&json!({
                "format_version": 1,
                "kind": "reconcile_rationale",
                "rationale": evidence.as_str(),
            }))
            .ok()?;
            let digest = store.put(&bytes).ok()?;

            // Matching witness succeeds.
            assert_eq!(
                load_reconcile_rationale_artifact(&store, Some(sid), job, Some(witness), &digest),
                ReconcileRationaleProvenance::Resolved {
                    witness_id: Some(witness),
                    artifact_digest: digest.clone(),
                    rationale: evidence.clone(),
                }
            );
            // Cancelled (witness_id: None) succeeds.
            assert_eq!(
                load_reconcile_rationale_artifact(&store, Some(sid), job, None, &digest),
                ReconcileRationaleProvenance::Resolved {
                    witness_id: None,
                    artifact_digest: digest.clone(),
                    rationale: evidence.clone(),
                }
            );
            // Mismatched witness fails closed with Invalid.
            let wrong_witness = RetryWitnessId::try_from_u64(witness.as_u64() ^ 1)
                .unwrap_or(RetryWitnessId::const_new::<2>());
            assert!(matches!(
                load_reconcile_rationale_artifact(
                    &store,
                    Some(sid),
                    job,
                    Some(wrong_witness),
                    &digest,
                ),
                ReconcileRationaleProvenance::Unavailable { status: ArtifactStatus::Invalid, .. }
            ));

            // Missing digest -> DurablyMissing.
            let missing = ArtifactDigest::from_bytes(b"missing-rec").ok()?;
            assert!(matches!(
                load_reconcile_rationale_artifact(&store, Some(sid), job, Some(witness), &missing),
                ReconcileRationaleProvenance::Unavailable {
                    status: ArtifactStatus::DurablyMissing,
                    ..
                }
            ));

            // Digest mismatch -> Invalid.
            let mut bad_store = MismatchArtifactStore { blobs: BTreeMap::new() };
            drop(bad_store.blobs.insert(digest.clone(), b"tampered".to_vec()));
            assert!(matches!(
                load_reconcile_rationale_artifact(&bad_store, Some(sid), job, None, &digest),
                ReconcileRationaleProvenance::Unavailable { status: ArtifactStatus::Invalid, .. }
            ));

            // Oversized, bad JSON, bad version, bad kind, bad rationale.
            let bad_payloads: Vec<Vec<u8>> = vec![
                vec![b' '; MAX_PROVENANCE_ARTIFACT_BYTES + 1],
                b"not-json".to_vec(),
                serde_json::to_vec(&json!({
                    "format_version": 2,
                    "kind": "reconcile_rationale",
                    "rationale": "ok",
                }))
                .ok()?,
                serde_json::to_vec(&json!({
                    "format_version": 1,
                    "kind": "other",
                    "rationale": "ok",
                }))
                .ok()?,
                serde_json::to_vec(&json!({
                    "format_version": 1,
                    "kind": "reconcile_rationale",
                    "rationale": "   ",
                }))
                .ok()?,
            ];
            for payload in bad_payloads {
                let d = store.put(&payload).ok()?;
                assert!(matches!(
                    load_reconcile_rationale_artifact(&store, None, job, None, &d),
                    ReconcileRationaleProvenance::Unavailable {
                        status: ArtifactStatus::Invalid,
                        ..
                    }
                ));
            }
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn provenance_decoders_accept_labeled_sha256_and_fnv1a128_digests() {
        let checked = (|| -> Option<()> {
            let mut store = InMemoryArtifactStore::new();
            let c1 = sha1_oid('a')?;
            let sid = SessionId::const_new::<1>();
            let job = JobId::const_new::<3>();
            let evidence = ReconcileEvidence::from_str("operator confirmed worker exited").ok()?;
            let witness = derive_retry_witness_id(sid, job, &evidence);
            let wt_bytes = serde_json::to_vec(&json!({
                "format_version": 1,
                "kind": "worktree_commit_span",
                "start_commit": c1.as_str(),
                "end_commit": null,
            }))
            .ok()?;
            let rec_bytes = serde_json::to_vec(&json!({
                "format_version": 1,
                "kind": "reconcile_rationale",
                "rationale": evidence.as_str(),
            }))
            .ok()?;

            for alg in [
                symbiote_kernel::DigestAlgorithm::Sha256,
                symbiote_kernel::DigestAlgorithm::Fnv1a128,
            ] {
                let wt_digest = store.put_with_algorithm(alg, &wt_bytes).ok()?;
                assert!(wt_digest.is_labeled());
                assert_eq!(
                    load_worktree_commit_span(&store, &wt_digest),
                    WorktreeCommitProvenance::Resolved {
                        artifact_digest: wt_digest.clone(),
                        span: WorktreeCommitSpan::started(c1.clone()),
                    }
                );
                let mut bad_wt = MismatchArtifactStore { blobs: BTreeMap::new() };
                drop(bad_wt.blobs.insert(wt_digest.clone(), b"tampered".to_vec()));
                assert!(matches!(
                    load_worktree_commit_span(&bad_wt, &wt_digest),
                    WorktreeCommitProvenance::Unavailable { status: ArtifactStatus::Invalid, .. }
                ));

                let rec_digest = store.put_with_algorithm(alg, &rec_bytes).ok()?;
                assert!(rec_digest.is_labeled());
                assert_eq!(
                    load_reconcile_rationale_artifact(
                        &store,
                        Some(sid),
                        job,
                        Some(witness),
                        &rec_digest
                    ),
                    ReconcileRationaleProvenance::Resolved {
                        witness_id: Some(witness),
                        artifact_digest: rec_digest.clone(),
                        rationale: evidence.clone(),
                    }
                );
                let mut bad_rec = MismatchArtifactStore { blobs: BTreeMap::new() };
                drop(bad_rec.blobs.insert(rec_digest.clone(), b"tampered".to_vec()));
                assert!(matches!(
                    load_reconcile_rationale_artifact(&bad_rec, Some(sid), job, None, &rec_digest),
                    ReconcileRationaleProvenance::Unavailable {
                        status: ArtifactStatus::Invalid,
                        ..
                    }
                ));
            }
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }
}

mod provenance_index {
    use std::cell::RefCell;
    use std::rc::Rc;

    use symbiote_runtime::sync_probe::{sync_data, with_sync};

    use super::*;

    #[test]
    fn a_durable_index_is_synced_before_it_is_read() {
        let checked = (|| -> Option<()> {
            let tmp = TempProvDir::new("durable").ok()?;
            let log_path = tmp.path().join(PROVENANCE_LOG_FILE_NAME);
            let digest = ArtifactDigest::from_bytes(b"wt1").ok()?;
            let line = format!(
                "{}\n",
                json!({"format_version": 1, "kind": "worktree_commits", "job_id": 1, "artifact_digest": digest.as_str()})
            );
            fs::write(&log_path, &line).ok()?;

            // Seeking the synced handle to EOF proves sync runs strictly before reading
            // on the exact same open file descriptor.
            let synced = Rc::new(RefCell::new(Vec::new()));
            let seen = Rc::clone(&synced);
            let skip_at_sync = Rc::new(move |mut file: &fs::File| {
                seen.borrow_mut().push(file.metadata()?.len());
                io::Seek::seek(&mut file, io::SeekFrom::End(0)).map(drop)
            });
            let loaded =
                with_sync(skip_at_sync, || DurableProvenanceIndex::load(tmp.path())).ok()?;
            assert_eq!(*synced.borrow(), [u64::try_from(line.len()).ok()?]);
            assert_eq!(loaded.index().worktree_digest(JobId::const_new::<1>()), None);

            let loaded =
                with_sync(Rc::new(sync_data), || DurableProvenanceIndex::load(tmp.path())).ok()?;
            assert_eq!(loaded.index().worktree_digest(JobId::const_new::<1>()), Some(&digest));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn a_failed_sync_refuses_the_durable_index_and_a_readonly_load_syncs_nothing() {
        let checked = (|| -> Option<()> {
            let tmp = TempProvDir::new("durable-fail").ok()?;
            let fail = || Rc::new(|_: &fs::File| Err(io::Error::other("sync failed")));
            assert!(with_sync(fail(), || DurableProvenanceIndex::load(tmp.path())).is_ok());

            fs::write(tmp.path().join(PROVENANCE_LOG_FILE_NAME), b"").ok()?;
            assert!(matches!(
                with_sync(fail(), || DurableProvenanceIndex::load(tmp.path())),
                Err(AppError::Io { operation: "sync provenance log", .. })
            ));
            let digest = ArtifactDigest::from_bytes(b"wt1").ok()?;
            let line = json!({"format_version": 1, "kind": "worktree_commits", "job_id": 1, "artifact_digest": digest.as_str()});
            fs::write(tmp.path().join(PROVENANCE_LOG_FILE_NAME), format!("{line}\n")).ok()?;
            let syncs = Rc::new(RefCell::new(0_u32));
            let seen = Rc::clone(&syncs);
            let count = Rc::new(move |_: &fs::File| {
                *seen.borrow_mut() += 1;
                Ok(())
            });
            let looked = with_sync(count, || load_provenance_index_readonly(tmp.path())).ok()?;
            assert_eq!(looked.worktree_digest(JobId::const_new::<1>()), Some(&digest));
            assert_eq!(*syncs.borrow(), 0);
            let refused = with_sync(fail(), || DurableProvenanceIndex::load(tmp.path()));
            assert!(matches!(refused, Err(AppError::Io { operation: "sync provenance log", .. })));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn loads_valid_index_deduplicates_reconciliations_and_fails_closed_on_corruption() {
        let checked = (|| -> Option<()> {
            let tmp = TempProvDir::new("index").ok()?;
            // Absent file yields empty index.
            let empty = load_provenance_index_readonly(tmp.path()).ok()?;
            assert_eq!(empty.worktree_digest(JobId::const_new::<1>()), None);
            assert_eq!(empty.reconcile_entries(JobId::const_new::<1>()), []);

            // Empty file yields empty index.
            let log_path = tmp.path().join(PROVENANCE_LOG_FILE_NAME);
            fs::write(&log_path, b"").ok()?;
            assert_eq!(load_provenance_index_readonly(tmp.path()).ok()?, empty);

            // Valid worktree update (latest wins) and deduplicated reconciliations.
            let d1 = ArtifactDigest::from_bytes(b"wt1").ok()?;
            let d2 = ArtifactDigest::from_bytes(b"wt2").ok()?;
            let r1 = ArtifactDigest::from_bytes(b"rec1").ok()?;
            let r2 = ArtifactDigest::from_bytes(b"rec2").ok()?;
            let content = format!(
                "{}\n{}\n{}\n{}\n{}\n",
                json!({"format_version": 1, "kind": "worktree_commits", "job_id": 1, "artifact_digest": d1.as_str()}),
                json!({"format_version": 1, "kind": "worktree_commits", "job_id": 1, "artifact_digest": d2.as_str()}),
                json!({"format_version": 1, "kind": "reconcile_rationale", "job_id": 1, "witness_id": 42, "artifact_digest": r1.as_str()}),
                json!({"format_version": 1, "kind": "reconcile_rationale", "job_id": 1, "witness_id": 42, "artifact_digest": r1.as_str()}),
                json!({"format_version": 1, "kind": "reconcile_rationale", "job_id": 1, "witness_id": null, "artifact_digest": r2.as_str()}),
            );
            fs::write(&log_path, content).ok()?;
            let index = load_provenance_index_readonly(tmp.path()).ok()?;
            assert_eq!(index.worktree_digest(JobId::const_new::<1>()), Some(&d2));
            assert_eq!(
                index.reconcile_entries(JobId::const_new::<1>()),
                &[(Some(RetryWitnessId::const_new::<42>()), r1.clone()), (None, r2),]
            );

            // Non-regular (directory) and dangling symlink fail closed with Io error.
            fs::remove_file(&log_path).ok()?;
            fs::create_dir(&log_path).ok()?;
            assert!(matches!(
                load_provenance_index_readonly(tmp.path()),
                Err(AppError::Io { operation: "open provenance log", .. })
            ));
            fs::remove_dir(&log_path).ok()?;

            #[cfg(unix)]
            {
                std::os::unix::fs::symlink(tmp.path().join("missing-target"), &log_path).ok()?;
                assert!(matches!(
                    load_provenance_index_readonly(tmp.path()),
                    Err(AppError::Io { operation: "open provenance log", .. })
                ));
                fs::remove_file(&log_path).ok()?;
            }

            // Reader I/O error and byte-limit overflow.
            assert!(matches!(
                read_provenance_index_from_reader(&log_path, &mut FailingReader, 128, 16),
                Err(AppError::Io { operation: "read provenance log", .. })
            ));
            assert!(matches!(
                read_provenance_index_from_reader(&log_path, &mut "123456\n".as_bytes(), 4, 16),
                Err(AppError::InvalidConfig { field: "provenance", .. })
            ));

            // Line-limit overflow, invalid UTF-8, bad JSON, and bad fields fail closed on complete lines.
            let valid_line = format!(
                "{}\n",
                json!({"format_version": 1, "kind": "worktree_commits", "job_id": 1, "artifact_digest": d1.as_str()})
            );
            assert!(matches!(
                parse_provenance_index_bytes_with_max_lines(
                    format!("{valid_line}{valid_line}").as_bytes(),
                    1,
                ),
                Err(AppError::InvalidConfig { field: "provenance", .. })
            ));

            let bad_inputs: Vec<Vec<u8>> = vec![
                vec![0xffu8, b'\n'],
                b"not-json\n".to_vec(),
                b"not-json\n{\"partial".to_vec(),
                format!("{}\n", json!({"format_version": 2, "kind": "worktree_commits", "job_id": 1, "artifact_digest": d1.as_str()})).into_bytes(),
                format!("{}\n", json!({"format_version": 1, "kind": "worktree_commits", "job_id": 0, "artifact_digest": d1.as_str()})).into_bytes(),
                format!("{}\n", json!({"format_version": 1, "kind": "worktree_commits", "job_id": 1, "artifact_digest": "bad"})).into_bytes(),
                format!("{}\n", json!({"format_version": 2, "kind": "reconcile_rationale", "job_id": 1, "witness_id": 1, "artifact_digest": r1.as_str()})).into_bytes(),
                format!("{}\n", json!({"format_version": 1, "kind": "reconcile_rationale", "job_id": 0, "witness_id": 1, "artifact_digest": r1.as_str()})).into_bytes(),
                format!("{}\n", json!({"format_version": 1, "kind": "reconcile_rationale", "job_id": 1, "witness_id": 0, "artifact_digest": r1.as_str()})).into_bytes(),
                format!("{}\n", json!({"format_version": 1, "kind": "reconcile_rationale", "job_id": 1, "witness_id": 1, "artifact_digest": "bad"})).into_bytes(),
            ];
            for bad in bad_inputs {
                assert!(matches!(
                    parse_provenance_index_bytes_with_max_lines(&bad, 64),
                    Err(AppError::InvalidConfig { field: "provenance", .. })
                ));
            }

            // Exceeding MAX_RECONCILE_PROVENANCE_PER_JOB distinct entries for one job fails closed.
            let mut overflow_lines = String::new();
            for i in 1..=(MAX_RECONCILE_PROVENANCE_PER_JOB + 1) {
                let d = ArtifactDigest::from_bytes(format!("rec-{i}").as_bytes()).ok()?;
                overflow_lines.push_str(
                    &json!({"format_version": 1, "kind": "reconcile_rationale", "job_id": 1, "witness_id": i, "artifact_digest": d.as_str()}).to_string(),
                );
                overflow_lines.push('\n');
            }
            assert!(matches!(
                parse_provenance_index_bytes_with_max_lines(overflow_lines.as_bytes(), 64),
                Err(AppError::InvalidConfig { field: "provenance", .. })
            ));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn parses_torn_trailing_lines_and_preserves_complete_prefix() {
        let checked = (|| -> Option<()> {
            let d1 = ArtifactDigest::from_bytes(b"wt-torn-parse").ok()?;
            let valid_line = format!(
                "{}\n",
                json!({"format_version": 1, "kind": "worktree_commits", "job_id": 1, "artifact_digest": d1.as_str()})
            );
            let only_torn =
                parse_provenance_index_bytes_with_max_lines(b"{\"kind\":\"worktree_commits\"}", 64)
                    .ok()?;
            assert_eq!(only_torn.committed_len, 0);
            assert_eq!(only_torn.tail_health, symbiote_runtime::LogTailHealth::TornTrailingLine);
            assert_eq!(only_torn.index.worktree_digest(JobId::const_new::<1>()), None);

            let mut torn_after_valid = valid_line.as_bytes().to_vec();
            torn_after_valid.extend_from_slice(&[b'{', b'"', 0xffu8]);
            let parsed_torn =
                parse_provenance_index_bytes_with_max_lines(&torn_after_valid, 64).ok()?;
            assert_eq!(parsed_torn.committed_len, u64::try_from(valid_line.len()).ok()?);
            assert_eq!(parsed_torn.tail_health, symbiote_runtime::LogTailHealth::TornTrailingLine);
            assert_eq!(parsed_torn.index.worktree_digest(JobId::const_new::<1>()), Some(&d1));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn readonly_reports_missing_clean_and_torn_and_durable_load_truncates_and_syncs_torn_tail() {
        let checked = (|| -> Option<()> {
            let tmp = TempProvDir::new("torn-tail-parity").ok()?;
            let log_path = tmp.path().join(PROVENANCE_LOG_FILE_NAME);
            let d1 = ArtifactDigest::from_bytes(b"wt-torn-1").ok()?;
            let valid_line = format!(
                "{}\n",
                json!({"format_version": 1, "kind": "worktree_commits", "job_id": 1, "artifact_digest": d1.as_str()})
            );

            // Absent file -> Missing.
            let (idx, health) = load_provenance_index_readonly_with_health(tmp.path()).ok()?;
            assert_eq!(idx.worktree_digest(JobId::const_new::<1>()), None);
            assert_eq!(health, crate::status::ProvenanceLogTailHealth::Missing);

            // Clean newline-terminated file -> Clean.
            fs::write(&log_path, &valid_line).ok()?;
            let (idx, health) = load_provenance_index_readonly_with_health(tmp.path()).ok()?;
            assert_eq!(idx.worktree_digest(JobId::const_new::<1>()), Some(&d1));
            assert_eq!(health, crate::status::ProvenanceLogTailHealth::Clean);

            // Torn trailing line: read-only reports TornTrailingLine without mutating disk.
            let torn_content = format!("{valid_line}{{\"format_version\":1,\"kind\":\"worktree");
            fs::write(&log_path, &torn_content).ok()?;
            let (idx, health) = load_provenance_index_readonly_with_health(tmp.path()).ok()?;
            assert_eq!(idx.worktree_digest(JobId::const_new::<1>()), Some(&d1));
            assert_eq!(health, crate::status::ProvenanceLogTailHealth::TornTrailingLine);
            assert_eq!(fs::read_to_string(&log_path).ok()?, torn_content);

            // Failing the post-truncation sync fails DurableProvenanceIndex::load with truncate error.
            let calls = Rc::new(RefCell::new(0u32));
            let call_count = Rc::clone(&calls);
            let fail_second_sync = Rc::new(move |file: &fs::File| {
                let mut count = call_count.borrow_mut();
                *count += 1;
                if *count == 2 {
                    return Err(io::Error::other("truncate sync failed"));
                }
                file.sync_data()
            });
            let err = with_sync(fail_second_sync, || DurableProvenanceIndex::load(tmp.path()));
            assert!(matches!(err, Err(AppError::Io { operation: "truncate provenance log", .. })));

            // Rewrite torn tail and verify DurableProvenanceIndex::load syncs before read,
            // truncates to the durable newline boundary, and syncs the truncated file.
            fs::write(&log_path, &torn_content).ok()?;
            let lengths_at_sync = Rc::new(RefCell::new(Vec::new()));
            let seen_lengths = Rc::clone(&lengths_at_sync);
            let record_sync = Rc::new(move |file: &fs::File| {
                seen_lengths.borrow_mut().push(file.metadata()?.len());
                file.sync_data()
            });
            let durable =
                with_sync(record_sync, || DurableProvenanceIndex::load(tmp.path())).ok()?;
            assert_eq!(durable.index().worktree_digest(JobId::const_new::<1>()), Some(&d1));
            assert_eq!(
                *lengths_at_sync.borrow(),
                [u64::try_from(torn_content.len()).ok()?, u64::try_from(valid_line.len()).ok()?]
            );
            assert_eq!(fs::read_to_string(&log_path).ok()?, valid_line);

            let (_idx, after_health) =
                load_provenance_index_readonly_with_health(tmp.path()).ok()?;
            assert_eq!(after_health, crate::status::ProvenanceLogTailHealth::Clean);

            // Corrupt complete line + torn tail fails closed without truncating the file.
            let corrupt_with_torn = b"corrupt-complete\n{\"partial";
            fs::write(&log_path, corrupt_with_torn).ok()?;
            assert!(matches!(
                DurableProvenanceIndex::load(tmp.path()),
                Err(AppError::InvalidConfig { field: "provenance", .. })
            ));
            assert_eq!(fs::read(&log_path).ok()?.as_slice(), corrupt_with_torn);
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }
}

mod provenance_writers {
    use super::super::{
        ProvenanceAppendOps, append_provenance_bytes_with, encode_json_bytes,
        record_reconcile_rationale_provenance, record_worktree_commit_provenance,
        store_reconcile_rationale_artifact, store_worktree_commit_span,
    };
    use super::*;

    struct FailingSerialize;

    impl serde::Serialize for FailingSerialize {
        fn serialize<S: serde::Serializer>(&self, _serializer: S) -> Result<S::Ok, S::Error> {
            Err(serde::ser::Error::custom("injected serialize failure"))
        }
    }

    #[test]
    fn stores_and_records_worktree_and_reconcile_provenance_and_handles_errors() {
        let checked = (|| -> Option<()> {
            assert!(matches!(
                encode_json_bytes(&FailingSerialize, "provenance"),
                Err(AppError::InvalidConfig { field: "provenance", .. })
            ));

            let tmp = TempProvDir::new("writers").ok()?;
            let mut store = InMemoryArtifactStore::new();
            let c1 = sha1_oid('a')?;
            let c2 = sha1_oid('b')?;
            let job = JobId::const_new::<1>();
            let sid = SessionId::const_new::<1>();

            let d1 = record_worktree_commit_provenance(
                tmp.path(),
                &mut store,
                job,
                &WorktreeCommitSpan::started(c1.clone()),
            )
            .ok()?;
            let d2 = record_worktree_commit_provenance(
                tmp.path(),
                &mut store,
                job,
                &WorktreeCommitSpan::completed(c1.clone(), c2.clone()),
            )
            .ok()?;
            assert_ne!(d1, d2);

            let evidence = ReconcileEvidence::from_str("operator confirmed exit").ok()?;
            let witness = derive_retry_witness_id(sid, job, &evidence);
            let rec_digest = store_reconcile_rationale_artifact(&mut store, &evidence).ok()?;
            record_reconcile_rationale_provenance(tmp.path(), job, Some(witness), &rec_digest)
                .ok()?;
            record_reconcile_rationale_provenance(tmp.path(), job, None, &rec_digest).ok()?;

            let index = load_provenance_index_readonly(tmp.path()).ok()?;
            assert_eq!(index.worktree_commits().get(&job), Some(&d2));
            assert_eq!(
                load_worktree_commit_span(&store, &d2),
                WorktreeCommitProvenance::Resolved {
                    artifact_digest: d2,
                    span: WorktreeCommitSpan::completed(c1.clone(), c2),
                }
            );
            assert_eq!(
                index.reconcile_entries(job),
                &[(Some(witness), rec_digest.clone()), (None, rec_digest.clone())]
            );
            assert_eq!(
                load_reconcile_rationale_artifact(
                    &store,
                    Some(sid),
                    job,
                    Some(witness),
                    &rec_digest
                ),
                ReconcileRationaleProvenance::Resolved {
                    witness_id: Some(witness),
                    artifact_digest: rec_digest,
                    rationale: evidence.clone(),
                }
            );

            // ArtifactStore::put capacity errors propagate as Runtime(Artifact(_)).
            let mut tiny_store = InMemoryArtifactStore::with_max_bytes(1);
            assert!(matches!(
                store_worktree_commit_span(&mut tiny_store, &WorktreeCommitSpan::started(c1)),
                Err(AppError::Runtime(symbiote_runtime::RuntimeError::Artifact(_)))
            ));
            assert!(matches!(
                store_reconcile_rationale_artifact(&mut tiny_store, &evidence),
                Err(AppError::Runtime(symbiote_runtime::RuntimeError::Artifact(_)))
            ));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn sync_provenance_dir_with_fails_closed_on_open_and_sync_errors() {
        let checked = (|| -> Option<()> {
            let tmp = TempProvDir::new("dir-sync").ok()?;
            #[cfg(unix)]
            {
                assert!(matches!(
                    super::super::sync_provenance_dir_with(
                        tmp.path(),
                        &mut |_| Err(io::Error::other("open fail")),
                        &mut fs::File::sync_all,
                    ),
                    Err(AppError::Io { operation: "open provenance state directory", .. })
                ));
                assert!(matches!(
                    super::super::sync_provenance_dir_with(
                        tmp.path(),
                        &mut |p| fs::File::open(p),
                        &mut |_| Err(io::Error::other("sync fail")),
                    ),
                    Err(AppError::Io { operation: "sync provenance state directory", .. })
                ));
            }
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn append_provenance_bytes_with_fails_closed_on_open_and_metadata_errors() {
        let checked = (|| -> Option<()> {
            let tmp = TempProvDir::new("io-hooks-open").ok()?;
            let log_path = tmp.path().join(PROVENANCE_LOG_FILE_NAME);
            fs::write(&log_path, b"").ok()?;

            let open_ok = |p: &Path| fs::OpenOptions::new().create(true).append(true).open(p);
            let dir_meta = fs::metadata(tmp.path()).ok()?;

            assert!(matches!(
                append_provenance_bytes_with(
                    tmp.path(),
                    &log_path,
                    b"{}\n",
                    true,
                    &mut ProvenanceAppendOps {
                        open: &mut |_| Err(io::Error::other("open fail")),
                        meta: &mut fs::File::metadata,
                        write: &mut |_, _| Ok(()),
                        sync_file: &mut |_| Ok(()),
                        sync_dir: &mut |_| Ok(()),
                    },
                ),
                Err(AppError::Io { operation: "open provenance log for append", .. })
            ));
            assert!(matches!(
                append_provenance_bytes_with(
                    tmp.path(),
                    &log_path,
                    b"{}\n",
                    true,
                    &mut ProvenanceAppendOps {
                        open: &mut |p| open_ok(p),
                        meta: &mut |_| Err(io::Error::other("meta fail")),
                        write: &mut |_, _| Ok(()),
                        sync_file: &mut |_| Ok(()),
                        sync_dir: &mut |_| Ok(()),
                    },
                ),
                Err(AppError::Io { operation: "inspect provenance log", .. })
            ));
            assert!(matches!(
                append_provenance_bytes_with(
                    tmp.path(),
                    &log_path,
                    b"{}\n",
                    true,
                    &mut ProvenanceAppendOps {
                        open: &mut |p| open_ok(p),
                        meta: &mut |_| Ok(dir_meta.clone()),
                        write: &mut |_, _| Ok(()),
                        sync_file: &mut |_| Ok(()),
                        sync_dir: &mut |_| Ok(()),
                    },
                ),
                Err(AppError::Io { operation: "open provenance log for append", .. })
            ));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn append_provenance_bytes_with_fails_closed_on_write_and_sync_errors() {
        let checked = (|| -> Option<()> {
            let tmp = TempProvDir::new("io-hooks-write").ok()?;
            let log_path = tmp.path().join(PROVENANCE_LOG_FILE_NAME);
            fs::write(&log_path, b"").ok()?;

            let open_ok = |p: &Path| fs::OpenOptions::new().create(true).append(true).open(p);

            assert!(matches!(
                append_provenance_bytes_with(
                    tmp.path(),
                    &log_path,
                    b"{}\n",
                    true,
                    &mut ProvenanceAppendOps {
                        open: &mut |p| open_ok(p),
                        meta: &mut fs::File::metadata,
                        write: &mut |_, _| Err(io::Error::other("write fail")),
                        sync_file: &mut |_| Ok(()),
                        sync_dir: &mut |_| Ok(()),
                    },
                ),
                Err(AppError::Io { operation: "append provenance log", .. })
            ));
            assert!(matches!(
                append_provenance_bytes_with(
                    tmp.path(),
                    &log_path,
                    b"{}\n",
                    true,
                    &mut ProvenanceAppendOps {
                        open: &mut |p| open_ok(p),
                        meta: &mut fs::File::metadata,
                        write: &mut |_, _| Ok(()),
                        sync_file: &mut |_| Err(io::Error::other("sync_data fail")),
                        sync_dir: &mut |_| Ok(()),
                    },
                ),
                Err(AppError::Io { operation: "sync provenance log", .. })
            ));
            assert!(matches!(
                append_provenance_bytes_with(
                    tmp.path(),
                    &log_path,
                    b"{}\n",
                    false,
                    &mut ProvenanceAppendOps {
                        open: &mut |p| open_ok(p),
                        meta: &mut fs::File::metadata,
                        write: &mut |_, _| Ok(()),
                        sync_file: &mut |_| Ok(()),
                        sync_dir: &mut |_| Err(AppError::Io {
                            operation: "sync provenance state directory",
                            detail: "injected".to_owned(),
                        }),
                    },
                ),
                Err(AppError::Io { operation: "sync provenance state directory", .. })
            ));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn probe_and_record_worktree_provenance_propagate_oversized_and_store_errors() {
        struct FailingArtifactStore;
        impl ArtifactStore for FailingArtifactStore {
            fn put(
                &mut self,
                _bytes: &[u8],
            ) -> Result<ArtifactDigest, symbiote_runtime::ArtifactStoreError> {
                Err(symbiote_runtime::ArtifactStoreError::Backend(
                    "injected put failure".to_owned(),
                ))
            }
            fn get(&self, _digest: &ArtifactDigest) -> symbiote_runtime::ArtifactLookup {
                symbiote_runtime::ArtifactLookup::Unavailable(ArtifactStatus::DurablyMissing)
            }
        }

        let checked = (|| -> Option<()> {
            let tmp = TempProvDir::new("oversized-git-and-record-errors").ok()?;
            let oversized_repo = tmp.path.join("oversized-dotgit");
            fs::create_dir_all(&oversized_repo).ok()?;
            fs::write(oversized_repo.join(".git"), vec![b'x'; 70_000]).ok()?;
            assert_eq!(probe_git_head_oid(&oversized_repo), None);

            let oid = GitCommitOid::try_new("a".repeat(40)).ok()?;
            let span = WorktreeCommitSpan::started(oid);
            let mut failing = FailingArtifactStore;
            assert!(matches!(
                record_worktree_commit_provenance(
                    tmp.path(),
                    &mut failing,
                    JobId::const_new::<1>(),
                    &span,
                ),
                Err(AppError::Runtime(symbiote_runtime::RuntimeError::Artifact(_)))
            ));

            let blocked_dir = tmp.path.join("blocked-prov");
            fs::create_dir_all(blocked_dir.join(PROVENANCE_LOG_FILE_NAME)).ok()?;
            let mut mem = InMemoryArtifactStore::new();
            assert!(matches!(
                record_worktree_commit_provenance(
                    &blocked_dir,
                    &mut mem,
                    JobId::const_new::<1>(),
                    &span,
                ),
                Err(AppError::Io { .. } | AppError::InvalidConfig { .. })
            ));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }
}
