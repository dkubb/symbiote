//! Durable Git worktree commit-span and operator reconciliation rationale provenance.
//!
//! Stores immutable worktree commit spans and reconciliation rationales inside
//! the session's content-addressed [`ArtifactStore`] and indexes them from an
//! append-only `<state_dir>/provenance.jsonl` log without altering `plan_bindings.json`
//! or `event_log.jsonl` persisted formats.

use core::num::NonZeroU8;
use core::ops::Deref;
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};

use symbiote_kernel::{
    ArtifactDigest, JobId, MAX_RETRY_EVIDENCE_PER_JOB, RetryWitnessId, SessionId,
};
use symbiote_runtime::sync_probe::{Synced, sync_data, truncate_and_sync_file};
use symbiote_runtime::{
    ArtifactLookup, ArtifactStatus, ArtifactStore, LogTailHealth, RuntimeError,
};

use crate::cli::ReconcileEvidence;
use crate::plan_runner::{BoundedList, BoundedListError};
use crate::reconcile::derive_retry_witness_id;
use crate::session::AppError;
use crate::status::{
    OpenReadOnlyRegularError, ProvenanceLogTailHealth, StatusDiagnostic, bound_diagnostic,
    open_readonly_regular_file, open_readwrite_regular_file,
};

/// File name of the append-only JSONL provenance index inside a `Session` directory.
pub const PROVENANCE_LOG_FILE_NAME: &str = "provenance.jsonl";

/// Maximum permitted serialized byte size of `<state_dir>/provenance.jsonl` (`16 MiB`).
pub const MAX_PROVENANCE_LOG_BYTES: usize = 16 * 1024 * 1024;

/// Maximum permitted JSONL record count in `<state_dir>/provenance.jsonl` (`262,144`).
pub const MAX_PROVENANCE_LOG_LINES: usize = 262_144;

/// Maximum permitted byte size for one decoded provenance artifact blob (`8 KiB`).
pub const MAX_PROVENANCE_ARTIFACT_BYTES: usize = 8 * 1024;

const MAX_GIT_META_FILE_BYTES: usize = 4_096;
const MAX_GIT_PACKED_REFS_BYTES: usize = 16 * 1024 * 1024;
const MAX_GIT_SYMREF_DEPTH: usize = 8;

const WORKTREE_ARTIFACT_KIND: &str = "worktree_commit_span";
const RECONCILE_ARTIFACT_KIND: &str = "reconcile_rationale";

/// Bounded format version discriminator for persisted provenance records (`1..=1`).
#[verin::domain(1..=1)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ProvenanceFormatVersion(NonZeroU8);

const _: () =
    assert!(core::mem::size_of::<Option<ProvenanceFormatVersion>>() == core::mem::size_of::<u8>());

impl ProvenanceFormatVersion {
    /// Current persisted provenance format version (`1`).
    pub const CURRENT: Self = Self::const_new::<1>();
}

verin::verus! {
    /// Maximum number of reconciliation rationale records retained per `Job`
    /// (`MAX_RETRY_EVIDENCE_PER_JOB` explicit-policy retry witnesses in one doubt plus one
    /// cancellation reconciliation = `17`). A retry or cancellation terminates a `Job`.
    pub const MAX_RECONCILE_PROVENANCE_PER_JOB: usize = 17;

    impl ProvenanceFormatVersion {
        /// Return the underlying positive format version number (`1`).
        #[inline]
        #[must_use]
        pub const fn as_u8(self) -> (out: u8)
            ensures
                out == self@,
                out == 1,
        {
            self.as_inner().get()
        }
    }
}

const _: () = assert!(
    MAX_RECONCILE_PROVENANCE_PER_JOB == MAX_RETRY_EVIDENCE_PER_JOB + 1,
    "MAX_RECONCILE_PROVENANCE_PER_JOB must equal MAX_RETRY_EVIDENCE_PER_JOB + 1"
);

/// Validated lowercase hexadecimal Git commit object ID (40-byte SHA-1 to 64-byte SHA-256).
///
/// Leading and trailing ASCII whitespace is trimmed on construction. Valid values
/// contain `40..=64` lowercase ASCII hexadecimal bytes (`0-9`, `a-f`).
#[verin::domain(normalize(trim_ascii), bytes(40..=64), each_char(ascii_hexdigit_lower))]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GitCommitOid(String);

verin::verus! {
    impl GitCommitOid {
        /// Return the leading ASCII hexadecimal byte of this validated [`GitCommitOid`].
        #[inline]
        #[must_use]
        pub fn first_byte(&self) -> (out: u8)
            ensures
                out == self@[0],
                40 <= self@.len() && self@.len() <= 64,
                (b'0' <= out && out <= b'9') || (b'a' <= out && out <= b'f'),
        {
            self.as_str().as_bytes()[0]
        }

        /// Return `true` when this commit OID uses the 40-byte SHA-1 format.
        #[inline]
        #[must_use]
        pub fn is_sha1(&self) -> (out: bool)
            ensures
                out <==> self@.len() == 40,
        {
            self.as_str().len() == 40
        }

        /// Return `true` when this commit OID uses the 64-byte SHA-256 format.
        #[inline]
        #[must_use]
        pub fn is_sha256(&self) -> (out: bool)
            ensures
                out <==> self@.len() == 64,
        {
            self.as_str().len() == 64
        }
    }
}

/// Closed three-state classification of whether a Git worktree commit span advanced.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum WorktreeCommitChange {
    /// Only the pre-dispatch `start_commit` has been recorded so far.
    #[verin(wire = "in_progress")]
    InProgress,
    /// Terminal `end_commit` equals `start_commit`.
    #[verin(wire = "unchanged")]
    Unchanged,
    /// Terminal `end_commit` differs from `start_commit`.
    #[verin(wire = "changed")]
    Changed,
}

verin::verus! {
    /// Recorded Git worktree commit OIDs before dispatch and upon terminal job outcome.
    #[derive(Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
    pub struct WorktreeCommitSpan {
        /// Git `HEAD` commit OID observed in the task worktree before job dispatch.
        pub start_commit: GitCommitOid,
        /// Git `HEAD` commit OID observed in the task worktree upon terminal job outcome.
        pub end_commit: Option<GitCommitOid>,
    }

    impl WorktreeCommitSpan {
        /// Construct an in-progress [`WorktreeCommitSpan`] capturing only `start_commit`.
        #[inline]
        #[must_use]
        pub const fn started(start_commit: GitCommitOid) -> (out: Self)
            ensures
                out.start_commit == start_commit,
                out.end_commit.is_none(),
        {
            Self { start_commit, end_commit: None }
        }

        /// Construct a completed [`WorktreeCommitSpan`] pairing `start_commit` and `end_commit`.
        #[inline]
        #[must_use]
        pub const fn completed(start_commit: GitCommitOid, end_commit: GitCommitOid) -> (out: Self)
            ensures
                out.start_commit == start_commit,
                out.end_commit == Some(end_commit),
        {
            Self { start_commit, end_commit: Some(end_commit) }
        }

        /// Return `true` when a terminal `end_commit` has been recorded.
        #[inline]
        #[must_use]
        pub const fn is_complete(&self) -> (out: bool)
            ensures
                out <==> self.end_commit.is_some(),
        {
            self.end_commit.is_some()
        }
    }
}

impl Clone for WorktreeCommitSpan {
    #[inline]
    fn clone(&self) -> Self {
        Self { start_commit: self.start_commit.clone(), end_commit: self.end_commit.clone() }
    }
}

impl WorktreeCommitSpan {
    /// Classify whether the worktree `HEAD` advanced between `start_commit` and `end_commit`.
    #[inline]
    #[must_use]
    pub fn change(&self) -> WorktreeCommitChange {
        match &self.end_commit {
            None => WorktreeCommitChange::InProgress,
            Some(end) if *end == self.start_commit => WorktreeCommitChange::Unchanged,
            Some(_) => WorktreeCommitChange::Changed,
        }
    }
}

/// Read-only resolution state of a `Job`'s durable Git worktree commit span.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub enum WorktreeCommitProvenance {
    /// No Git worktree commit span was recorded for this `Job`.
    #[default]
    Unrecorded,
    /// Worktree commit span resolved and integrity-verified through `ArtifactStore`.
    Resolved {
        /// Content-addressed [`ArtifactDigest`] of the persisted worktree commit span artifact.
        artifact_digest: ArtifactDigest,
        /// Decoded and integrity-verified [`WorktreeCommitSpan`].
        span: WorktreeCommitSpan,
    },
    /// Recorded worktree commit artifact could not be resolved cleanly through `ArtifactStore`.
    Unavailable {
        /// Content-addressed [`ArtifactDigest`] recorded in `provenance.jsonl`.
        artifact_digest: ArtifactDigest,
        /// Closed [`ArtifactStatus`] classifying why resolution failed.
        status: ArtifactStatus,
        /// Optional bounded diagnostic detail.
        diagnostic: Option<StatusDiagnostic>,
    },
}

/// Read-only resolution state of one durable operator reconciliation rationale record.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ReconcileRationaleProvenance {
    /// Reconciliation rationale artifact resolved and integrity-verified through `ArtifactStore`.
    Resolved {
        /// Optional 63-bit [`RetryWitnessId`] linking this rationale to `Fact::RetryEvidenceRecorded`
        /// (`None` when the reconciliation resolved a cancel-requested `Job` to `Cancelled`).
        witness_id: Option<RetryWitnessId>,
        /// Content-addressed [`ArtifactDigest`] of the persisted rationale artifact.
        artifact_digest: ArtifactDigest,
        /// Validated operator-supplied reconciliation rationale text.
        rationale: ReconcileEvidence,
    },
    /// Recorded reconciliation rationale artifact could not be resolved cleanly through `ArtifactStore`.
    Unavailable {
        /// Optional 63-bit [`RetryWitnessId`] recorded in `provenance.jsonl`.
        witness_id: Option<RetryWitnessId>,
        /// Content-addressed [`ArtifactDigest`] recorded in `provenance.jsonl`.
        artifact_digest: ArtifactDigest,
        /// Closed [`ArtifactStatus`] classifying why resolution failed.
        status: ArtifactStatus,
        /// Optional bounded diagnostic detail.
        diagnostic: Option<StatusDiagnostic>,
    },
}

/// Bounded collection of [`ReconcileRationaleProvenance`] records for one `Job`
/// (`0..=MAX_RECONCILE_PROVENANCE_PER_JOB`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct ReconcileProvenanceList {
    inner: BoundedList<ReconcileRationaleProvenance, MAX_RECONCILE_PROVENANCE_PER_JOB>,
}

impl ReconcileProvenanceList {
    /// Validate and wrap per-job reconciliation provenance entries.
    ///
    /// # Errors
    ///
    /// Returns [`BoundedListError`] if `items.len() > MAX_RECONCILE_PROVENANCE_PER_JOB`.
    pub fn try_new(items: Vec<ReconcileRationaleProvenance>) -> Result<Self, BoundedListError> {
        BoundedList::try_new(items).map(|inner| Self { inner })
    }

    /// Borrow the validated [`ReconcileRationaleProvenance`] slice.
    #[inline]
    #[must_use]
    pub fn as_slice(&self) -> &[ReconcileRationaleProvenance] {
        self.inner.as_slice()
    }
}

impl Deref for ReconcileProvenanceList {
    type Target = [ReconcileRationaleProvenance];

    #[inline]
    fn deref(&self) -> &Self::Target {
        self.as_slice()
    }
}

fn read_bounded_reader_utf8(reader: &mut dyn std::io::Read, max_bytes: usize) -> Option<String> {
    let cap = u64::try_from(max_bytes).unwrap_or(u64::MAX).saturating_add(1);
    let mut buf = Vec::new();
    let _ = reader.take(cap).read_to_end(&mut buf).ok()?;
    if buf.len() > max_bytes {
        return None;
    }
    String::from_utf8(buf).ok()
}

fn read_bounded_regular_utf8(path: &Path, max_bytes: usize) -> Option<String> {
    let mut file = open_readonly_regular_file(path).ok()?;
    read_bounded_reader_utf8(&mut file, max_bytes)
}

fn is_safe_git_ref_name(ref_name: &str) -> bool {
    if ref_name.is_empty()
        || ref_name.starts_with('/')
        || ref_name.contains('\0')
        || ref_name.contains('\\')
    {
        return false;
    }
    ref_name.split('/').all(|seg| !seg.is_empty() && seg != "." && seg != "..")
}

fn resolve_relative_git_path(base: &Path, raw: &str) -> PathBuf {
    let candidate = Path::new(raw);
    if candidate.is_absolute() { candidate.to_path_buf() } else { base.join(candidate) }
}

fn resolve_git_dirs(dir: &Path) -> Option<(PathBuf, PathBuf)> {
    for ancestor in dir.ancestors() {
        let dot_git = ancestor.join(".git");
        let Ok(meta) = fs::metadata(&dot_git) else {
            continue;
        };
        if meta.is_dir() {
            return Some((dot_git.clone(), dot_git));
        }
        if meta.is_file() {
            let content = read_bounded_regular_utf8(&dot_git, MAX_GIT_META_FILE_BYTES)?;
            let raw_gitdir = content.trim().strip_prefix("gitdir:")?.trim();
            if raw_gitdir.is_empty() {
                return None;
            }
            let git_dir = resolve_relative_git_path(ancestor, raw_gitdir);
            if !git_dir.is_dir() {
                return None;
            }
            let common_dir =
                read_bounded_regular_utf8(&git_dir.join("commondir"), MAX_GIT_META_FILE_BYTES)
                    .map(|raw| raw.trim().to_owned())
                    .filter(|trimmed| !trimmed.is_empty())
                    .map_or_else(
                        || git_dir.clone(),
                        |rel| resolve_relative_git_path(&git_dir, &rel),
                    );
            return Some((git_dir, common_dir));
        }
    }
    None
}

fn lookup_packed_ref(packed_refs_path: &Path, target_ref: &str) -> Option<GitCommitOid> {
    let content = read_bounded_regular_utf8(packed_refs_path, MAX_GIT_PACKED_REFS_BYTES)?;
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with('^') {
            continue;
        }
        if let Some((oid_part, ref_part)) = trimmed.split_once(' ')
            && ref_part.trim() == target_ref
        {
            return GitCommitOid::try_new(oid_part.to_owned()).ok();
        }
    }
    None
}

fn resolve_ref_target(
    git_dir: &Path,
    common_dir: &Path,
    initial_content: &str,
) -> Option<GitCommitOid> {
    let mut current = initial_content.to_owned();
    for _ in 0..MAX_GIT_SYMREF_DEPTH {
        let trimmed = current.trim();
        let Some(rest) = trimmed.strip_prefix("ref:") else {
            return GitCommitOid::try_new(trimmed.to_owned()).ok();
        };
        let ref_name = rest.trim();
        if !is_safe_git_ref_name(ref_name) {
            return None;
        }
        if let Some(loose) =
            read_bounded_regular_utf8(&git_dir.join(ref_name), MAX_GIT_META_FILE_BYTES)
        {
            current = loose;
            continue;
        }
        if common_dir != git_dir
            && let Some(loose) =
                read_bounded_regular_utf8(&common_dir.join(ref_name), MAX_GIT_META_FILE_BYTES)
        {
            current = loose;
            continue;
        }
        if let Some(oid) = lookup_packed_ref(&common_dir.join("packed-refs"), ref_name) {
            return Some(oid);
        }
        if common_dir != git_dir {
            return lookup_packed_ref(&git_dir.join("packed-refs"), ref_name);
        }
        return None;
    }
    None
}

/// Probe the current Git `HEAD` commit OID for `dir` read-only without spawning subprocesses.
///
/// Walks ancestors of `dir` to locate a standard `.git` directory or linked
/// worktree `.git` pointer file (`gitdir:` + `commondir`), then resolves
/// detached `HEAD`, loose refs, symbolic ref chains, and `packed-refs` using
/// non-blocking regular-file reads. Returns `None` when `dir` is not inside a
/// Git repository, `HEAD` points to an unborn branch, or metadata is unreadable.
#[must_use]
pub fn probe_git_head_oid(dir: &Path) -> Option<GitCommitOid> {
    let (git_dir, common_dir) = resolve_git_dirs(dir)?;
    let head = read_bounded_regular_utf8(&git_dir.join("HEAD"), MAX_GIT_META_FILE_BYTES)?;
    resolve_ref_target(&git_dir, &common_dir, &head)
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct WorktreeCommitArtifactWire {
    format_version: u8,
    kind: String,
    start_commit: String,
    end_commit: Option<String>,
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ReconcileRationaleArtifactWire {
    format_version: u8,
    kind: String,
    rationale: String,
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum ProvenanceIndexLineWire {
    WorktreeCommits {
        format_version: u8,
        job_id: u64,
        artifact_digest: String,
    },
    ReconcileRationale {
        format_version: u8,
        job_id: u64,
        witness_id: Option<u64>,
        artifact_digest: String,
    },
}

fn encode_json_bytes<T: serde::Serialize>(
    value: &T,
    field: &'static str,
) -> Result<Vec<u8>, AppError> {
    serde_json::to_vec(value)
        .map_err(|err| AppError::InvalidConfig { field, detail: err.to_string() })
}

fn put_json_artifact_bytes(
    artifacts: &mut dyn ArtifactStore,
    encoded: Result<Vec<u8>, AppError>,
) -> Result<ArtifactDigest, AppError> {
    encoded.and_then(|bytes| {
        artifacts.put(&bytes).map_err(|err| AppError::Runtime(RuntimeError::Artifact(err)))
    })
}

/// Persist a [`WorktreeCommitSpan`] as a content-addressed JSON blob in `artifacts`.
///
/// # Errors
///
/// Returns [`AppError`] if serialization or `ArtifactStore::put` fails.
pub(crate) fn store_worktree_commit_span(
    artifacts: &mut dyn ArtifactStore,
    span: &WorktreeCommitSpan,
) -> Result<ArtifactDigest, AppError> {
    let wire = WorktreeCommitArtifactWire {
        format_version: ProvenanceFormatVersion::CURRENT.as_u8(),
        kind: WORKTREE_ARTIFACT_KIND.to_owned(),
        start_commit: span.start_commit.as_str().to_owned(),
        end_commit: span.end_commit.as_ref().map(|oid| oid.as_str().to_owned()),
    };
    put_json_artifact_bytes(artifacts, encode_json_bytes(&wire, "worktree_commits"))
}

fn decode_worktree_commit_span_bytes(
    digest: &ArtifactDigest,
    bytes: &[u8],
) -> Result<WorktreeCommitSpan, String> {
    if ArtifactDigest::from_bytes(bytes).ok().as_ref() != Some(digest) {
        return Err(format!("worktree commit artifact {digest} digest mismatch"));
    }
    if bytes.len() > MAX_PROVENANCE_ARTIFACT_BYTES {
        return Err(format!(
            "worktree commit artifact {digest} exceeds maximum {MAX_PROVENANCE_ARTIFACT_BYTES} bytes"
        ));
    }
    let wire: WorktreeCommitArtifactWire = serde_json::from_slice(bytes)
        .map_err(|err| format!("worktree commit artifact {digest} is invalid JSON: {err}"))?;
    if wire.format_version != ProvenanceFormatVersion::CURRENT.as_u8() {
        return Err(format!(
            "worktree commit artifact {digest} has unsupported format_version {}",
            wire.format_version
        ));
    }
    if wire.kind != WORKTREE_ARTIFACT_KIND {
        return Err(format!(
            "worktree commit artifact {digest} has unexpected kind `{}`",
            wire.kind
        ));
    }
    let start_commit = GitCommitOid::try_new(wire.start_commit).map_err(|err| {
        format!("worktree commit artifact {digest} has invalid start_commit: {err}")
    })?;
    let end_commit = match wire.end_commit {
        Some(raw) => Some(GitCommitOid::try_new(raw).map_err(|err| {
            format!("worktree commit artifact {digest} has invalid end_commit: {err}")
        })?),
        None => None,
    };
    Ok(WorktreeCommitSpan { start_commit, end_commit })
}

/// Resolve and integrity-verify a [`WorktreeCommitSpan`] artifact from `artifacts`.
#[must_use]
pub(crate) fn load_worktree_commit_span<A: ArtifactStore + ?Sized>(
    artifacts: &A,
    digest: &ArtifactDigest,
) -> WorktreeCommitProvenance {
    match artifacts.get(digest) {
        ArtifactLookup::Unavailable(status) => WorktreeCommitProvenance::Unavailable {
            artifact_digest: digest.clone(),
            status,
            diagnostic: bound_diagnostic(&format!("worktree commit artifact {digest} is {status}")),
        },
        ArtifactLookup::Available(bytes) => match decode_worktree_commit_span_bytes(digest, &bytes)
        {
            Ok(span) => {
                WorktreeCommitProvenance::Resolved { artifact_digest: digest.clone(), span }
            }
            Err(detail) => WorktreeCommitProvenance::Unavailable {
                artifact_digest: digest.clone(),
                status: ArtifactStatus::Invalid,
                diagnostic: bound_diagnostic(&detail),
            },
        },
    }
}

/// Persist an operator-supplied [`ReconcileEvidence`] rationale as a content-addressed JSON blob.
///
/// # Errors
///
/// Returns [`AppError`] if serialization or `ArtifactStore::put` fails.
pub(crate) fn store_reconcile_rationale_artifact<A: ArtifactStore>(
    artifacts: &mut A,
    evidence: &ReconcileEvidence,
) -> Result<ArtifactDigest, AppError> {
    let wire = ReconcileRationaleArtifactWire {
        format_version: ProvenanceFormatVersion::CURRENT.as_u8(),
        kind: RECONCILE_ARTIFACT_KIND.to_owned(),
        rationale: evidence.as_str().to_owned(),
    };
    put_json_artifact_bytes(artifacts, encode_json_bytes(&wire, "reconcile_rationale"))
}

fn decode_reconcile_rationale_bytes(
    session_id: Option<SessionId>,
    job_id: JobId,
    witness_id: Option<RetryWitnessId>,
    digest: &ArtifactDigest,
    bytes: &[u8],
) -> Result<ReconcileEvidence, String> {
    if ArtifactDigest::from_bytes(bytes).ok().as_ref() != Some(digest) {
        return Err(format!("reconciliation rationale artifact {digest} digest mismatch"));
    }
    if bytes.len() > MAX_PROVENANCE_ARTIFACT_BYTES {
        return Err(format!(
            "reconciliation rationale artifact {digest} exceeds maximum {MAX_PROVENANCE_ARTIFACT_BYTES} bytes"
        ));
    }
    let wire: ReconcileRationaleArtifactWire = serde_json::from_slice(bytes).map_err(|err| {
        format!("reconciliation rationale artifact {digest} is invalid JSON: {err}")
    })?;
    if wire.format_version != ProvenanceFormatVersion::CURRENT.as_u8() {
        return Err(format!(
            "reconciliation rationale artifact {digest} has unsupported format_version {}",
            wire.format_version
        ));
    }
    if wire.kind != RECONCILE_ARTIFACT_KIND {
        return Err(format!(
            "reconciliation rationale artifact {digest} has unexpected kind `{}`",
            wire.kind
        ));
    }
    let rationale = ReconcileEvidence::try_new(wire.rationale).map_err(|err| {
        format!("reconciliation rationale artifact {digest} has invalid rationale: {err}")
    })?;
    if let (Some(sid), Some(expected_witness)) = (session_id, witness_id) {
        let computed = derive_retry_witness_id(sid, job_id, &rationale);
        if computed != expected_witness {
            return Err(format!(
                "reconciliation rationale artifact {digest} does not match witness {}",
                expected_witness.as_u64()
            ));
        }
    }
    Ok(rationale)
}

/// Resolve and integrity-verify a reconciliation rationale artifact from `artifacts`.
#[must_use]
pub(crate) fn load_reconcile_rationale_artifact<A: ArtifactStore>(
    artifacts: &A,
    session_id: Option<SessionId>,
    job_id: JobId,
    witness_id: Option<RetryWitnessId>,
    digest: &ArtifactDigest,
) -> ReconcileRationaleProvenance {
    match artifacts.get(digest) {
        ArtifactLookup::Unavailable(status) => ReconcileRationaleProvenance::Unavailable {
            witness_id,
            artifact_digest: digest.clone(),
            status,
            diagnostic: bound_diagnostic(&format!(
                "reconciliation rationale artifact {digest} is {status}"
            )),
        },
        ArtifactLookup::Available(bytes) => {
            match decode_reconcile_rationale_bytes(session_id, job_id, witness_id, digest, &bytes) {
                Ok(rationale) => ReconcileRationaleProvenance::Resolved {
                    witness_id,
                    artifact_digest: digest.clone(),
                    rationale,
                },
                Err(detail) => ReconcileRationaleProvenance::Unavailable {
                    witness_id,
                    artifact_digest: digest.clone(),
                    status: ArtifactStatus::Invalid,
                    diagnostic: bound_diagnostic(&detail),
                },
            }
        }
    }
}

/// In-memory index replayed from `<state_dir>/provenance.jsonl`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ProvenanceIndex {
    worktree_commits: BTreeMap<JobId, ArtifactDigest>,
    reconciliations: BTreeMap<JobId, Vec<(Option<RetryWitnessId>, ArtifactDigest)>>,
}

impl ProvenanceIndex {
    /// Look up the latest worktree commit artifact digest recorded for `job_id`.
    #[inline]
    #[must_use]
    pub(crate) fn worktree_digest(&self, job_id: JobId) -> Option<&ArtifactDigest> {
        self.worktree_commits.get(&job_id)
    }

    /// Borrow all worktree commit digests keyed by `JobId`.
    #[inline]
    #[must_use]
    pub(crate) const fn worktree_commits(&self) -> &BTreeMap<JobId, ArtifactDigest> {
        &self.worktree_commits
    }

    /// Borrow recorded `(Option<RetryWitnessId>, ArtifactDigest)` reconciliation entries for `job_id`.
    #[inline]
    #[must_use]
    pub(crate) fn reconcile_entries(
        &self,
        job_id: JobId,
    ) -> &[(Option<RetryWitnessId>, ArtifactDigest)] {
        self.reconciliations.get(&job_id).map_or(&[], Vec::as_slice)
    }

    fn apply_line(
        &mut self,
        line: ProvenanceIndexLineWire,
        line_no: usize,
    ) -> Result<(), AppError> {
        match line {
            ProvenanceIndexLineWire::WorktreeCommits {
                format_version,
                job_id,
                artifact_digest,
            } => {
                if format_version != ProvenanceFormatVersion::CURRENT.as_u8() {
                    return Err(AppError::InvalidConfig {
                        field: "provenance",
                        detail: format!(
                            "provenance log line {line_no} has unsupported format_version {format_version}"
                        ),
                    });
                }
                let job = JobId::try_from_u64(job_id).ok_or_else(|| AppError::InvalidConfig {
                    field: "provenance",
                    detail: format!("provenance log line {line_no} has invalid job_id: {job_id}"),
                })?;
                let digest = ArtifactDigest::try_new(artifact_digest).map_err(|err| {
                    AppError::InvalidConfig {
                        field: "provenance",
                        detail: format!(
                            "provenance log line {line_no} has invalid artifact_digest: {err}"
                        ),
                    }
                })?;
                drop(self.worktree_commits.insert(job, digest));
                Ok(())
            }
            ProvenanceIndexLineWire::ReconcileRationale {
                format_version,
                job_id,
                witness_id,
                artifact_digest,
            } => {
                if format_version != ProvenanceFormatVersion::CURRENT.as_u8() {
                    return Err(AppError::InvalidConfig {
                        field: "provenance",
                        detail: format!(
                            "provenance log line {line_no} has unsupported format_version {format_version}"
                        ),
                    });
                }
                let job = JobId::try_from_u64(job_id).ok_or_else(|| AppError::InvalidConfig {
                    field: "provenance",
                    detail: format!("provenance log line {line_no} has invalid job_id: {job_id}"),
                })?;
                let witness = match witness_id {
                    Some(raw) => Some(RetryWitnessId::try_from_u64(raw).ok_or_else(|| {
                        AppError::InvalidConfig {
                            field: "provenance",
                            detail: format!(
                                "provenance log line {line_no} has invalid witness_id: {raw}"
                            ),
                        }
                    })?),
                    None => None,
                };
                let digest = ArtifactDigest::try_new(artifact_digest).map_err(|err| {
                    AppError::InvalidConfig {
                        field: "provenance",
                        detail: format!(
                            "provenance log line {line_no} has invalid artifact_digest: {err}"
                        ),
                    }
                })?;
                let entries = self.reconciliations.entry(job).or_default();
                let entry = (witness, digest);
                if !entries.contains(&entry) {
                    if entries.len() >= MAX_RECONCILE_PROVENANCE_PER_JOB {
                        return Err(AppError::InvalidConfig {
                            field: "provenance",
                            detail: format!(
                                "provenance log line {line_no} exceeds maximum {MAX_RECONCILE_PROVENANCE_PER_JOB} reconciliation records for job {}",
                                job.as_u64()
                            ),
                        });
                    }
                    entries.push(entry);
                }
                Ok(())
            }
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ReplayedProvenanceLog {
    pub(crate) index: ProvenanceIndex,
    pub(crate) committed_len: u64,
    pub(crate) tail_health: LogTailHealth,
}

fn parse_provenance_index_bytes_with_max_lines(
    bytes: &[u8],
    max_lines: usize,
) -> Result<ReplayedProvenanceLog, AppError> {
    if bytes.is_empty() {
        return Ok(ReplayedProvenanceLog {
            index: ProvenanceIndex::default(),
            committed_len: 0,
            tail_health: LogTailHealth::Clean,
        });
    }
    let complete_len = bytes.iter().rposition(|&b| b == b'\n').map_or(0, |idx| idx + 1);
    let tail_health = if complete_len == bytes.len() {
        LogTailHealth::Clean
    } else {
        LogTailHealth::TornTrailingLine
    };
    let complete_bytes = &bytes[..complete_len];
    let text = core::str::from_utf8(complete_bytes).map_err(|err| AppError::InvalidConfig {
        field: "provenance",
        detail: format!("provenance log is not valid UTF-8: {err}"),
    })?;
    let mut index = ProvenanceIndex::default();
    for (idx, raw_line) in text.lines().enumerate() {
        let line_no = idx + 1;
        if line_no > max_lines {
            return Err(AppError::InvalidConfig {
                field: "provenance",
                detail: format!("provenance log exceeds maximum {max_lines} records"),
            });
        }
        let parsed: ProvenanceIndexLineWire =
            serde_json::from_str(raw_line).map_err(|err| AppError::InvalidConfig {
                field: "provenance",
                detail: format!("provenance log line {line_no} is invalid JSON: {err}"),
            })?;
        index.apply_line(parsed, line_no)?;
    }
    Ok(ReplayedProvenanceLog {
        index,
        committed_len: u64::try_from(complete_len).unwrap_or(u64::MAX),
        tail_health,
    })
}

fn read_provenance_index_from_reader(
    path: &Path,
    reader: &mut dyn std::io::Read,
    max_bytes: usize,
    max_lines: usize,
) -> Result<ReplayedProvenanceLog, AppError> {
    let cap = u64::try_from(max_bytes).unwrap_or(u64::MAX).saturating_add(1);
    let mut bytes = Vec::new();
    let _ = reader.take(cap).read_to_end(&mut bytes).map_err(|err| AppError::Io {
        operation: "read provenance log",
        detail: format!("`{}`: {err}", path.display()),
    })?;
    if bytes.len() > max_bytes {
        return Err(AppError::InvalidConfig {
            field: "provenance",
            detail: format!("provenance log exceeds maximum {max_bytes} bytes"),
        });
    }
    parse_provenance_index_bytes_with_max_lines(&bytes, max_lines)
}

/// Load `<state_dir>/provenance.jsonl` strictly read-only without blocking on FIFOs,
/// returning both the replayed [`ProvenanceIndex`] and its [`ProvenanceLogTailHealth`].
///
/// An incomplete trailing line without `\n` is ignored and reported as
/// [`ProvenanceLogTailHealth::TornTrailingLine`] without modifying disk state,
/// matching `event_log.jsonl` and `contexts.jsonl`. Any corrupt complete
/// newline-terminated line still fails closed.
///
/// # Errors
///
/// Returns [`AppError`] when `provenance.jsonl` is a non-regular file (such as a
/// POSIX FIFO or directory), unreadable, oversized, malformed JSON on a complete
/// line, or violates bounded provenance invariants.
pub(crate) fn load_provenance_index_readonly_with_health(
    state_dir: &Path,
) -> Result<(ProvenanceIndex, ProvenanceLogTailHealth), AppError> {
    let Some((replayed, _file)) =
        load_provenance_log_with(state_dir, &mut open_readonly_regular_file, &mut |_| Ok(()))?
    else {
        return Ok((ProvenanceIndex::default(), ProvenanceLogTailHealth::Missing));
    };
    Ok((replayed.index, ProvenanceLogTailHealth::from(replayed.tail_health)))
}

/// Load `<state_dir>/provenance.jsonl` strictly read-only without blocking on FIFOs.
///
/// Returns an empty [`ProvenanceIndex`] when `provenance.jsonl` is absent.
///
/// # Errors
///
/// Returns [`AppError`] when `provenance.jsonl` is a non-regular file (such as a
/// POSIX FIFO or directory), unreadable, oversized, malformed JSON on a complete
/// line, or violates bounded provenance invariants.
pub(crate) fn load_provenance_index_readonly(
    state_dir: &Path,
) -> Result<ProvenanceIndex, AppError> {
    load_provenance_index_readonly_with_health(state_dir).map(|(index, _)| index)
}

/// A [`ProvenanceIndex`] whose backing log file was synced before its lines were trusted
/// and whose torn trailing line (if any) was truncated and synced.
///
/// A killed writer may have left lines only in the OS page cache or an unterminated
/// trailing fragment at EOF. Writable resume and reconciliation flows require this type
/// so they cannot act on unsynced state or append onto a torn trailing line.
#[derive(Debug)]
pub(crate) struct DurableProvenanceIndex(ProvenanceIndex);

impl DurableProvenanceIndex {
    /// Open `<state_dir>/provenance.jsonl` read/write when present, sync it via
    /// [`symbiote_runtime::sync_probe::sync_data`], validate all complete lines from
    /// that handle, and truncate and sync any unterminated trailing line.
    ///
    /// Returns an empty index when `provenance.jsonl` is absent.
    ///
    /// # Errors
    ///
    /// Returns [`AppError`] when opening, syncing, reading, validating complete lines,
    /// or truncating and syncing a torn trailing line fails.
    pub(crate) fn load(state_dir: &Path) -> Result<Self, AppError> {
        let Some((replayed, mut file)) =
            load_provenance_log_with(state_dir, &mut open_readwrite_regular_file, &mut sync_data)?
        else {
            return Ok(Self(ProvenanceIndex::default()));
        };
        if replayed.tail_health.is_torn() {
            let path = state_dir.join(PROVENANCE_LOG_FILE_NAME);
            let Synced { .. } =
                truncate_and_sync_file(&mut file, replayed.committed_len).map_err(|err| {
                    AppError::Io {
                        operation: "truncate provenance log",
                        detail: format!("`{}`: {err}", path.display()),
                    }
                })?;
        }
        Ok(Self(replayed.index))
    }

    /// Borrow the durably synced [`ProvenanceIndex`].
    #[inline]
    #[must_use]
    pub(crate) const fn index(&self) -> &ProvenanceIndex {
        &self.0
    }
}

fn load_provenance_log_with(
    state_dir: &Path,
    open_file: &mut dyn FnMut(&Path) -> Result<File, OpenReadOnlyRegularError>,
    before_read: &mut dyn FnMut(&File) -> std::io::Result<()>,
) -> Result<Option<(ReplayedProvenanceLog, File)>, AppError> {
    let path = state_dir.join(PROVENANCE_LOG_FILE_NAME);
    let mut file = match open_file(&path) {
        Ok(file) => file,
        Err(OpenReadOnlyRegularError::NotFound) => return Ok(None),
        Err(OpenReadOnlyRegularError::NonRegular) => {
            return Err(AppError::Io {
                operation: "open provenance log",
                detail: format!("`{}`: path is not a regular file", path.display()),
            });
        }
        Err(OpenReadOnlyRegularError::DanglingSymlink(err) | OpenReadOnlyRegularError::Io(err)) => {
            return Err(AppError::Io {
                operation: "open provenance log",
                detail: format!("`{}`: {err}", path.display()),
            });
        }
    };
    before_read(&file).map_err(|err| AppError::Io {
        operation: "sync provenance log",
        detail: format!("`{}`: {err}", path.display()),
    })?;
    let replayed = read_provenance_index_from_reader(
        &path,
        &mut file,
        MAX_PROVENANCE_LOG_BYTES,
        MAX_PROVENANCE_LOG_LINES,
    )?;
    Ok(Some((replayed, file)))
}

#[cfg(unix)]
fn sync_provenance_dir_with(
    state_dir: &Path,
    open_fn: &mut dyn FnMut(&Path) -> std::io::Result<File>,
    sync_fn: &mut dyn FnMut(&File) -> std::io::Result<()>,
) -> Result<(), AppError> {
    let dir_file = open_fn(state_dir).map_err(|err| AppError::Io {
        operation: "open provenance state directory",
        detail: format!("`{}`: {err}", state_dir.display()),
    })?;
    sync_fn(&dir_file).map_err(|err| AppError::Io {
        operation: "sync provenance state directory",
        detail: format!("`{}`: {err}", state_dir.display()),
    })
}

#[cfg(unix)]
fn sync_provenance_dir(state_dir: &Path) -> Result<(), AppError> {
    sync_provenance_dir_with(
        state_dir,
        &mut |p| File::open(p),
        &mut symbiote_runtime::sync_probe::sync_all,
    )
}

#[cfg(not(unix))]
const fn sync_provenance_dir(_state_dir: &Path) -> Result<(), AppError> {
    Ok(())
}

struct ProvenanceAppendOps<'a> {
    open: &'a mut dyn FnMut(&Path) -> std::io::Result<File>,
    meta: &'a mut dyn FnMut(&File) -> std::io::Result<fs::Metadata>,
    write: &'a mut dyn FnMut(&mut File, &[u8]) -> std::io::Result<()>,
    sync_file: &'a mut dyn FnMut(&File) -> std::io::Result<()>,
    sync_dir: &'a mut dyn FnMut(&Path) -> Result<(), AppError>,
}

fn append_provenance_bytes_with(
    state_dir: &Path,
    path: &Path,
    encoded: &[u8],
    existed: bool,
    ops: &mut ProvenanceAppendOps<'_>,
) -> Result<(), AppError> {
    let mut file = (ops.open)(path).map_err(|err| AppError::Io {
        operation: "open provenance log for append",
        detail: format!("`{}`: {err}", path.display()),
    })?;
    let meta = (ops.meta)(&file).map_err(|err| AppError::Io {
        operation: "inspect provenance log",
        detail: format!("`{}`: {err}", path.display()),
    })?;
    if !meta.is_file() {
        return Err(AppError::Io {
            operation: "open provenance log for append",
            detail: format!("`{}`: path is not a regular file", path.display()),
        });
    }
    (ops.write)(&mut file, encoded).map_err(|err| AppError::Io {
        operation: "append provenance log",
        detail: format!("`{}`: {err}", path.display()),
    })?;
    (ops.sync_file)(&file).map_err(|err| AppError::Io {
        operation: "sync provenance log",
        detail: format!("`{}`: {err}", path.display()),
    })?;
    if !existed {
        (ops.sync_dir)(state_dir)?;
    }
    Ok(())
}

fn append_provenance_line(
    state_dir: &Path,
    line: &ProvenanceIndexLineWire,
) -> Result<(), AppError> {
    let path = state_dir.join(PROVENANCE_LOG_FILE_NAME);
    let existed = fs::symlink_metadata(&path).is_ok();
    encode_json_bytes(line, "provenance").and_then(|mut encoded| {
        encoded.push(b'\n');
        let mut open = |p: &Path| OpenOptions::new().create(true).append(true).open(p);
        let mut meta = File::metadata;
        let mut write = |f: &mut File, data: &[u8]| f.write_all(data);
        let mut sync_file = symbiote_runtime::sync_probe::sync_data;
        let mut sync_dir = sync_provenance_dir;
        let mut ops = ProvenanceAppendOps {
            open: &mut open,
            meta: &mut meta,
            write: &mut write,
            sync_file: &mut sync_file,
            sync_dir: &mut sync_dir,
        };
        append_provenance_bytes_with(state_dir, &path, &encoded, existed, &mut ops)
    })
}

/// Durably store `span` in `artifacts` and append a `worktree_commits` entry to `<state_dir>/provenance.jsonl`.
///
/// # Errors
///
/// Returns [`AppError`] if storing the artifact blob or appending and syncing `provenance.jsonl` fails.
pub(crate) fn record_worktree_commit_provenance(
    state_dir: &Path,
    artifacts: &mut dyn ArtifactStore,
    job_id: JobId,
    span: &WorktreeCommitSpan,
) -> Result<ArtifactDigest, AppError> {
    let digest = store_worktree_commit_span(artifacts, span)?;
    let line = ProvenanceIndexLineWire::WorktreeCommits {
        format_version: ProvenanceFormatVersion::CURRENT.as_u8(),
        job_id: job_id.as_u64(),
        artifact_digest: digest.as_str().to_owned(),
    };
    append_provenance_line(state_dir, &line)?;
    Ok(digest)
}

/// Append a `reconcile_rationale` entry referencing an already-persisted rationale artifact to `<state_dir>/provenance.jsonl`.
///
/// # Errors
///
/// Returns [`AppError`] if appending or syncing `provenance.jsonl` fails.
pub(crate) fn record_reconcile_rationale_provenance(
    state_dir: &Path,
    job_id: JobId,
    witness_id: Option<RetryWitnessId>,
    artifact_digest: &ArtifactDigest,
) -> Result<(), AppError> {
    let line = ProvenanceIndexLineWire::ReconcileRationale {
        format_version: ProvenanceFormatVersion::CURRENT.as_u8(),
        job_id: job_id.as_u64(),
        witness_id: witness_id.map(RetryWitnessId::as_u64),
        artifact_digest: artifact_digest.as_str().to_owned(),
    };
    append_provenance_line(state_dir, &line)
}

#[cfg(test)]
#[path = "../tests/unit/provenance.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/provenance.rs"]
mod proptests;
