//! Read-only `sym review --pack` cross-review runner for pluggable `babl-f` packs.
//!
//! Validates `babl-f.pack.yaml` manifests fail-closed, loads only the active
//! [`WorkStratum`]'s rubrics plus compact hard constraints, inspects a pinned
//! Git revision range strictly read-only through an injectable [`ProcessRunner`],
//! emits `FormatVersion::V1` [`SignalEvent`] values with `source_pack`
//! provenance into an append-only JSONL signal log, and surfaces conflicts
//! against local preferences as first-class `ClaimStatus::Contested`
//! [`PreferenceTension`] signals without mutating local policy.

use core::fmt;
use core::num::NonZeroU8;
use core::sync::atomic::{AtomicBool, Ordering};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::{Read as _, Write as _};
use std::path::{Component, Path, PathBuf};

use symbiote_adapter_cli::{
    CommandArg, CommandArgs, CommandSpec, CommandStdin, MAX_PROCESS_OUTPUT_BYTES, ProcessError,
    ProcessRunner, ProgramName, ShortCommandArg, short_command_arg, static_command_arg,
};
use symbiote_babl::{
    AffectedCrates, CausalParents, ClaimStatus, CrateName, FormatVersion, GitOid,
    LeadingLowercaseAscii, LinkedTags, MAX_AFFECTED_CRATES, MAX_LINKED_TAGS, ObservationPayload,
    PreferenceTension, PreventionLayer, RationaleText, ReproWitness, RequirementTag, RuleId,
    SignalBody, SignalEvent, SignalEventParams, SignalSource, SignalSummary, WorkStratum,
};
use symbiote_event_log::EventId;
use symbiote_kernel::{ArtifactDigest, ArtifactDigestError, PathText};
use symbiote_runtime::SignalLogStore;
use symbiote_runtime::sync_probe::sync_data;
use thiserror::Error;
#[cfg(verus_keep_ghost)]
use vstd::prelude::{Seq, int};
use yaml_rust2::{Yaml, YamlLoader};

use crate::babl_f::BABLF_CROSS_REVIEW_IMPORT_PRODUCER_ID;
use crate::error::{RunnerError, check_optional_interrupt};
use crate::types::{
    LockedAppendOps, LockedAppendResult, LockedTailRepairOps, OutputFormat, append_locked_file,
    lock_signal_log_file, read_and_repair_locked_jsonl,
};

fn open_readonly_regular_file(path: &Path) -> std::io::Result<fs::File> {
    let meta = fs::metadata(path)?;
    if !meta.is_file() {
        return Err(std::io::Error::other("path is not a regular file"));
    }
    fs::File::open(path)
}

/// Default manifest file name inside a pack directory (`babl-f.pack.yaml`).
pub const PACK_MANIFEST_FILE_NAME: &str = "babl-f.pack.yaml";

/// Default repository-relative path to residual local engineering preferences.
pub const DEFAULT_PREFERENCES_REL_PATH: &str = "spec/PREFERENCES.md";

/// Maximum permitted byte size of a `babl-f.pack.yaml` manifest (`256 KiB`).
pub const MAX_PACK_MANIFEST_BYTES: usize = 256 * 1024;

/// Maximum permitted byte size of one loaded rubric file (`512 KiB`).
pub const MAX_RUBRIC_FILE_BYTES: usize = 512 * 1024;

/// Maximum permitted byte size of a local preferences Markdown file (`512 KiB`).
pub const MAX_PREFERENCES_BYTES: usize = 512 * 1024;

/// Maximum number of `authority_order` entries declared in one pack manifest.
pub const MAX_AUTHORITY_ORDER_ENTRIES: usize = 16;

/// Maximum number of compact `hard_constraints` declared in one pack manifest.
pub const MAX_PACK_HARD_CONSTRAINTS: usize = 64;

/// Maximum number of rubric file entries declared in one Work Stratum.
pub const MAX_PACK_RUBRIC_FILES: usize = 64;

/// Maximum number of `detectors` declared in one pack manifest.
pub const MAX_PACK_DETECTORS: usize = 64;

/// Maximum number of `cross_review.reviewers` declared in one pack manifest.
pub const MAX_PACK_REVIEWERS: usize = 32;

const ALLOWED_TOP_LEVEL_KEYS: &[&str] = &[
    "authority_order",
    "cross_review",
    "detectors",
    "exploration_amplifiers",
    "hard_constraints",
    "pack_id",
    "principles",
    "schema_version",
    "stratified_rubrics",
    "version",
];

/// Bounded `babl-f.pack.yaml` schema discriminator (`1..=1`).
///
/// Backed by [`NonZeroU8`] so `0` is unrepresentable in layout and
/// `Option<PackSchemaVersion>` carries zero size overhead.
#[verin::domain(1..=1)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PackSchemaVersion(NonZeroU8);

const _: () = assert!(
    core::mem::size_of::<Option<PackSchemaVersion>>() == core::mem::size_of::<PackSchemaVersion>()
);
const _: () = assert!(core::mem::size_of::<PackSchemaVersion>() == core::mem::size_of::<u8>());

impl PackSchemaVersion {
    /// Current supported `babl-f.pack.yaml` manifest schema (`1`).
    pub const V1: Self = Self::const_new::<1>();
}

/// Validated pack identifier (`1..=64` lowercase ASCII identifier starting with `a..=z`).
#[verin::domain(
    normalize(trim_ascii),
    bytes(1..=64),
    each_char(ascii_lowercase | ascii_digit | '-' | '_'),
    predicate(LeadingLowercaseAscii),
    error_copy
)]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PackId(String);

/// Typed error returned when a [`PackVersion`] violates pack release-tag shape rules.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Error)]
#[error(
    "pack release tag must start with an ASCII alphanumeric character and contain at least one ASCII digit"
)]
pub struct PackVersionShapeError;

/// Pure `verin` predicate requiring a [`PackVersion`] to start with ASCII alphanumeric
/// and include at least one ASCII digit (rejecting floating tags like `latest`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PackVersionShape;

impl verin::Predicate<str> for PackVersionShape {
    type Error = PackVersionShapeError;

    fn check(value: &str) -> Result<(), Self::Error> {
        let bytes = value.as_bytes();
        if bytes.first().is_some_and(u8::is_ascii_alphanumeric)
            && bytes.iter().any(u8::is_ascii_digit)
        {
            Ok(())
        } else {
            Err(PackVersionShapeError)
        }
    }
}

/// Validated pinned pack release identifier (`1..=64` ASCII bytes, e.g. `2026-12-v4` or `1.0.0`).
#[verin::domain(
    normalize(trim_ascii),
    bytes(1..=64),
    each_char(ascii_alphanumeric | '.' | '-' | '_'),
    predicate(PackVersionShape),
    error_copy
)]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PackVersion(String);

/// Typed error returned when a [`GitRefSpec`] violates safe Git reference syntax.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Error)]
#[error("Git ref must not start with `-`, `/`, or `.`, end with `/` or `.`, or contain `..`")]
pub struct GitRefSpecShapeError;

/// Pure `verin` predicate blocking Git option injection (`-`), empty path segments,
/// and nested range dots (`..`) inside one endpoint of a [`RevisionRange`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SafeGitRefSpec;

impl verin::Predicate<str> for SafeGitRefSpec {
    type Error = GitRefSpecShapeError;

    fn check(value: &str) -> Result<(), Self::Error> {
        let bytes = value.as_bytes();
        let bad_edge = bytes.first().is_none_or(|b| matches!(b, b'-' | b'/' | b'.'))
            || bytes.last().is_none_or(|b| matches!(b, b'/' | b'.'));
        if bad_edge || value.contains("..") { Err(GitRefSpecShapeError) } else { Ok(()) }
    }
}

/// Validated single Git revision endpoint (`1..=128` safe ASCII ref bytes).
#[verin::domain(
    normalize(trim_ascii),
    bytes(1..=128),
    each_char(ascii_alphanumeric | '.' | '_' | '/' | '-' | '~' | '^'),
    predicate(SafeGitRefSpec),
    error_copy
)]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GitRefSpec(String);

/// Fail-closed validation error returned when parsing a pinned [`RevisionRange`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum RevisionRangeError {
    /// Input omitted the required `..` two-dot range separator.
    #[error("revision range must use `BASE..HEAD` two-dot syntax")]
    MissingSeparator,
    /// Input used unsupported three-dot `...` symmetric-diff syntax.
    #[error("revision range must use two-dot `BASE..HEAD` syntax, not `...`")]
    TripleDotUnsupported,
    /// Base endpoint violated [`GitRefSpec`] invariants.
    #[error("invalid base ref in revision range")]
    InvalidBase,
    /// Head endpoint violated [`GitRefSpec`] invariants.
    #[error("invalid head ref in revision range")]
    InvalidHead,
}

/// Validated two-dot pinned Git revision range (`BASE..HEAD`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RevisionRange {
    base: GitRefSpec,
    head: GitRefSpec,
}

impl RevisionRange {
    /// Parse a two-dot `BASE..HEAD` revision range fail-closed.
    ///
    /// # Errors
    ///
    /// Returns [`RevisionRangeError`] if the separator is absent, three-dot
    /// syntax is supplied, or either endpoint violates [`GitRefSpec`].
    pub fn parse(raw: &str) -> Result<Self, RevisionRangeError> {
        let trimmed = raw.trim_ascii();
        if trimmed.contains("...") {
            return Err(RevisionRangeError::TripleDotUnsupported);
        }
        let (raw_base, raw_head) =
            trimmed.split_once("..").ok_or(RevisionRangeError::MissingSeparator)?;
        let base = GitRefSpec::try_new(raw_base.to_owned())
            .map_err(|_| RevisionRangeError::InvalidBase)?;
        let head = GitRefSpec::try_new(raw_head.to_owned())
            .map_err(|_| RevisionRangeError::InvalidHead)?;
        Ok(Self { base, head })
    }

    /// Borrow the validated base [`GitRefSpec`].
    #[inline]
    #[must_use]
    pub const fn base(&self) -> &GitRefSpec {
        &self.base
    }

    /// Borrow the validated head [`GitRefSpec`].
    #[inline]
    #[must_use]
    pub const fn head(&self) -> &GitRefSpec {
        &self.head
    }
}

impl fmt::Display for RevisionRange {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}..{}", self.base.as_str(), self.head.as_str())
    }
}

/// Role for [`PackManifestPath`].
pub enum PackManifestFile {}

/// Validated path to a `babl-f.pack.yaml` manifest or pack directory (`1..=4096` safe single-line UTF-8 bytes).
pub type PackManifestPath = PathText<PackManifestFile, 4096>;

pub use crate::watch::SignalLogPath;

/// Role for [`PreferencesPath`].
pub enum PreferencesFile {}

/// Validated path to a local preferences Markdown file (`1..=4096` safe single-line UTF-8 bytes).
pub type PreferencesPath = PathText<PreferencesFile, 4096>;

/// Closed four-tier detector execution cadence defined by `babl-f.pack.yaml`.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum DetectorTier {
    /// Fast regular dev check.
    #[verin(wire = "fast")]
    Fast,
    /// Per-commit publishable check.
    #[verin(wire = "publishable-commit")]
    PublishableCommit,
    /// Pull-request or milestone CI gate.
    #[verin(wire = "pr")]
    Pr,
    /// Deep opt-in or scheduled check.
    #[verin(wire = "deep-opt-in")]
    DeepOptIn,
}

/// Closed detector exit-semantics classification defined by `babl-f.pack.yaml`.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ExitSemantics {
    /// Any finding or error blocks the check fail-closed.
    #[verin(wire = "fail-closed")]
    FailClosed,
    /// Advisory by default unless escalated to strict mode.
    #[verin(wire = "advisory-or-strict")]
    AdvisoryOrStrict,
}

/// Closed cross-review execution posture (strictly read-only).
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ReviewMode {
    /// Strictly read-only inspection without mutating repository files.
    #[verin(wire = "read-only")]
    ReadOnly,
}

/// Closed cross-review isolation guarantee (strictly pinned revision range).
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ReviewIsolation {
    /// Inspection is pinned to an immutable `BASE..HEAD` Git revision range.
    #[verin(wire = "revision-pinned-range")]
    RevisionPinnedRange,
}

/// Closed three-state claim disposition permitted for automated cross-review signals.
///
/// Makes human-ruling-only states (`Accepted`, `Superseded`, `Rejected`)
/// unrepresentable for `sym review` by construction.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum FindingDisposition {
    /// Direct machine-observed finding backed by pinned diff evidence.
    #[verin(wire = "observed")]
    Observed,
    /// Synthesized structural pattern inferred across changed paths.
    #[verin(wire = "inferred")]
    Inferred,
    /// Active tension between a foreign pack rule and a local preference.
    #[verin(wire = "contested")]
    Contested,
}

/// Closed Git `diff --name-status` file-change status classification.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum DiffFileStatus {
    /// File was added (`A`).
    #[verin(wire = "A")]
    Added,
    /// File content or mode was modified (`M`).
    #[verin(wire = "M")]
    Modified,
    /// File was deleted (`D`).
    #[verin(wire = "D")]
    Deleted,
    /// File was renamed from a source path to a destination path (`R<score>`).
    #[verin(wire = "R")]
    Renamed,
    /// File was copied from a source path to a destination path (`C<score>`).
    #[verin(wire = "C")]
    Copied,
    /// File type changed, such as regular file to symlink (`T`).
    #[verin(wire = "T")]
    TypeChanged,
    /// File is unmerged (`U`).
    #[verin(wire = "U")]
    Unmerged,
    /// Git reported an unknown change status (`X`).
    #[verin(wire = "X")]
    Unknown,
    /// Pairing between source and destination broke (`B`).
    #[verin(wire = "B")]
    Broken,
}

verin::verus! {
    /// Immutable two-dot Git commit range pinned exclusively to resolved
    /// [`GitOid`] endpoints (`base..head`).
    ///
    /// Has no constructor from symbolic ref names, making it unrepresentable to
    /// build a `git diff` command from mutable branch, tag, or `HEAD` names.
    #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
    pub struct PinnedRange {
        base: GitOid,
        head: GitOid,
    }

    impl PinnedRange {
        /// Spec accessor for the pinned base commit [`GitOid`].
        pub closed spec fn spec_base(self) -> GitOid {
            self.base
        }

        /// Spec accessor for the pinned head commit [`GitOid`].
        pub closed spec fn spec_head(self) -> GitOid {
            self.head
        }

        /// Construct a [`PinnedRange`] strictly from resolved base and head
        /// commit [`GitOid`] values.
        #[inline]
        #[must_use]
        pub const fn new(base: GitOid, head: GitOid) -> (out: Self)
            ensures
                out.spec_base() == base,
                out.spec_head() == head,
        {
            Self { base, head }
        }

        /// Borrow the resolved base commit [`GitOid`].
        #[inline]
        #[must_use]
        pub const fn base(&self) -> (out: &GitOid)
            ensures
                *out == self.spec_base(),
        {
            &self.base
        }

        /// Borrow the resolved head commit [`GitOid`].
        #[inline]
        #[must_use]
        pub const fn head(&self) -> (out: &GitOid)
            ensures
                *out == self.spec_head(),
        {
            &self.head
        }
    }

    /// Formal proof that every [`PinnedRange`] holds valid resolved [`GitOid`]
    /// endpoints (40-hex SHA-1 or 64-hex SHA-256) and never raw symbolic names.
    #[cfg(verus_keep_ghost)]
    pub(crate) proof fn lemma_pinned_range_preserves_resolved_endpoints(pinned: PinnedRange)
        ensures
            pinned.spec_base() is Sha1 || pinned.spec_base() is Sha256,
            pinned.spec_head() is Sha1 || pinned.spec_head() is Sha256,
    {
    }

    /// Closed lexicographical comparison result for two byte slices.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum ByteOrder {
        Less,
        Equal,
        Greater,
    }

    /// Closed result of checking bidirectional parity between the changed-file
    /// paths reported by `--name-status -z` and the paths present in the unified
    /// diff patch.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum PatchFileParity {
        /// Both file sets match exactly (neither missing nor unexpected files).
        ExactMatch,
        /// The changed file at `index` in `expected` is absent from `actual`.
        MissingFromPatch {
            /// Zero-based index into the sorted expected path list.
            index: usize,
        },
        /// The patch file at `index` in `actual` is absent from `expected`.
        UnexpectedInPatch {
            /// Zero-based index into the sorted actual patch path list.
            index: usize,
        },
    }

    /// Recursive spec predicate: byte sequence `a` is strictly less than `b`
    /// lexicographically starting at `idx`.
    pub(crate) open spec fn spec_bytes_lt_from(a: Seq<u8>, b: Seq<u8>, idx: int) -> bool
        decreases a.len() - idx,
    {
        if idx < 0 {
            false
        } else if idx >= a.len() {
            idx < b.len()
        } else if idx >= b.len() {
            false
        } else if a[idx] < b[idx] {
            true
        } else if a[idx] > b[idx] {
            false
        } else {
            spec_bytes_lt_from(a, b, idx + 1)
        }
    }

    /// Spec strict lexicographical ordering on byte sequences (`a < b`).
    pub(crate) open spec fn spec_bytes_lt(a: Seq<u8>, b: Seq<u8>) -> bool {
        spec_bytes_lt_from(a, b, 0)
    }

    #[cfg(verus_keep_ghost)]
    proof fn lemma_bytes_lt_from_irreflexive(a: Seq<u8>, idx: int)
        requires
            0 <= idx,
        ensures
            !spec_bytes_lt_from(a, a, idx),
        decreases a.len() - idx,
    {
        if idx < a.len() {
            lemma_bytes_lt_from_irreflexive(a, idx + 1);
        }
    }

    #[cfg(verus_keep_ghost)]
    proof fn lemma_bytes_lt_from_transitive(a: Seq<u8>, b: Seq<u8>, c: Seq<u8>, idx: int)
        requires
            0 <= idx,
            spec_bytes_lt_from(a, b, idx),
            spec_bytes_lt_from(b, c, idx),
        ensures
            spec_bytes_lt_from(a, c, idx),
        decreases a.len() - idx,
    {
        if idx < a.len() && idx < b.len() && idx < c.len() && a[idx] == b[idx] && b[idx] == c[idx] {
            lemma_bytes_lt_from_transitive(a, b, c, idx + 1);
        }
    }

    /// Compare two byte slices lexicographically with exact biconditional spec.
    fn compare_bytes(a: &[u8], b: &[u8]) -> (out: ByteOrder)
        ensures
            (out == ByteOrder::Less) <==> spec_bytes_lt(a@, b@),
            (out == ByteOrder::Equal) <==> (a@ == b@),
            (out == ByteOrder::Greater) <==> spec_bytes_lt(b@, a@),
    {
        let mut i: usize = 0;
        while i < a.len() && i < b.len()
            invariant
                i <= a@.len(),
                i <= b@.len(),
                forall|k: int| 0 <= k < i ==> #[trigger] a@[k] == b@[k],
                spec_bytes_lt(a@, b@) == spec_bytes_lt_from(a@, b@, i as int),
                spec_bytes_lt(b@, a@) == spec_bytes_lt_from(b@, a@, i as int),
            decreases a@.len() - i,
        {
            if a[i] < b[i] {
                return ByteOrder::Less;
            }
            if a[i] > b[i] {
                return ByteOrder::Greater;
            }
            i += 1;
        }
        if a.len() < b.len() {
            ByteOrder::Less
        } else if a.len() > b.len() {
            ByteOrder::Greater
        } else {
            proof {
                assert(a@ =~= b@);
                lemma_bytes_lt_from_irreflexive(a@, 0);
            }
            ByteOrder::Equal
        }
    }

    /// Spec predicate: `list` is strictly increasing in lexicographical byte order.
    pub(crate) open spec fn spec_strictly_sorted_bytes(list: Seq<&[u8]>) -> bool {
        forall|i: int, j: int|
            0 <= i < j < list.len() ==> spec_bytes_lt((#[trigger] list[i])@, (#[trigger] list[j])@)
    }

    /// Spec predicate: byte sequence `target` appears in `list`.
    pub(crate) open spec fn spec_bytes_in_list(list: Seq<&[u8]>, target: Seq<u8>) -> bool {
        exists|j: int| 0 <= j < list.len() && (#[trigger] list[j])@ == target
    }

    /// Spec predicate: `expected` and `actual` contain the exact same set of
    /// byte-slice paths (bidirectional set equality).
    pub(crate) open spec fn spec_path_sets_equal(
        expected: Seq<&[u8]>,
        actual: Seq<&[u8]>,
    ) -> bool {
        (forall|i: int|
            0 <= i < expected.len() ==> spec_bytes_in_list(actual, (#[trigger] expected[i])@))
            && (forall|j: int|
                0 <= j < actual.len() ==> spec_bytes_in_list(expected, (#[trigger] actual[j])@))
    }

    #[cfg(verus_keep_ghost)]
    proof fn lemma_sorted_mismatch_not_in_other(a: Seq<&[u8]>, b: Seq<&[u8]>, i: int)
        requires
            0 <= i < a.len(),
            i <= b.len(),
            spec_strictly_sorted_bytes(a),
            spec_strictly_sorted_bytes(b),
            forall|k: int| 0 <= k < i ==> (#[trigger] a[k])@ == (#[trigger] b[k])@,
            i < b.len() ==> spec_bytes_lt(a[i]@, b[i]@),
        ensures
            !spec_bytes_in_list(b, a[i]@),
    {
        assert forall|j: int| 0 <= j < b.len() implies (#[trigger] b[j])@ != a[i]@ by {
            if j < i {
                assert(b[j]@ == a[j]@);
                assert(spec_bytes_lt(a[j]@, a[i]@));
                lemma_bytes_lt_from_irreflexive(a[i]@, 0);
            } else if j == i {
                lemma_bytes_lt_from_irreflexive(a[i]@, 0);
            } else {
                assert(spec_bytes_lt(b[i]@, b[j]@));
                lemma_bytes_lt_from_transitive(a[i]@, b[i]@, b[j]@, 0);
                lemma_bytes_lt_from_irreflexive(a[i]@, 0);
            }
        };
    }

    /// Check bidirectional set parity between two strictly sorted byte-slice
    /// path lists in linear time, returning either [`PatchFileParity::ExactMatch`]
    /// or the first missing/unexpected path index.
    fn find_sorted_path_set_parity(expected: &[&[u8]], actual: &[&[u8]]) -> (out: PatchFileParity)
        requires
            spec_strictly_sorted_bytes(expected@),
            spec_strictly_sorted_bytes(actual@),
        ensures
            (out == PatchFileParity::ExactMatch) <==> spec_path_sets_equal(expected@, actual@),
            match out {
                PatchFileParity::ExactMatch => spec_path_sets_equal(expected@, actual@),
                PatchFileParity::MissingFromPatch { index } => {
                    index < expected@.len()
                        && !spec_bytes_in_list(actual@, expected@[index as int]@)
                        && !spec_path_sets_equal(expected@, actual@)
                }
                PatchFileParity::UnexpectedInPatch { index } => {
                    index < actual@.len()
                        && !spec_bytes_in_list(expected@, actual@[index as int]@)
                        && !spec_path_sets_equal(expected@, actual@)
                }
            },
    {
        let mut i: usize = 0;
        while i < expected.len() && i < actual.len()
            invariant
                i <= expected@.len(),
                i <= actual@.len(),
                spec_strictly_sorted_bytes(expected@),
                spec_strictly_sorted_bytes(actual@),
                forall|k: int|
                    0 <= k < i ==> (#[trigger] expected@[k])@ == (#[trigger] actual@[k])@,
            decreases expected@.len() - i,
        {
            match compare_bytes(expected[i], actual[i]) {
                ByteOrder::Equal => {
                    i += 1;
                }
                ByteOrder::Less => {
                    proof {
                        lemma_sorted_mismatch_not_in_other(expected@, actual@, i as int);
                    }
                    return PatchFileParity::MissingFromPatch { index: i };
                }
                ByteOrder::Greater => {
                    proof {
                        lemma_sorted_mismatch_not_in_other(actual@, expected@, i as int);
                    }
                    return PatchFileParity::UnexpectedInPatch { index: i };
                }
            }
        }
        if i < expected.len() {
            proof {
                lemma_sorted_mismatch_not_in_other(expected@, actual@, i as int);
            }
            PatchFileParity::MissingFromPatch { index: i }
        } else if i < actual.len() {
            proof {
                lemma_sorted_mismatch_not_in_other(actual@, expected@, i as int);
            }
            PatchFileParity::UnexpectedInPatch { index: i }
        } else {
            proof {
                assert forall|k: int| 0 <= k < expected@.len() implies spec_bytes_in_list(
                    actual@,
                    (#[trigger] expected@[k])@,
                ) by {
                    assert(actual@[k]@ == expected@[k]@);
                };
                assert forall|k: int| 0 <= k < actual@.len() implies spec_bytes_in_list(
                    expected@,
                    (#[trigger] actual@[k])@,
                ) by {
                    assert(expected@[k]@ == actual@[k]@);
                };
            }
            PatchFileParity::ExactMatch
        }
    }

    /// Formal proof that bidirectional parity rejects any patch containing an
    /// unexpected file absent from the `--name-status -z` changed-file list,
    /// even when every changed file is present in the patch.
    #[cfg(verus_keep_ghost)]
    pub(crate) proof fn lemma_bidirectional_parity_rejects_extra_patch_files(
        expected: Seq<&[u8]>,
        actual: Seq<&[u8]>,
        extra_idx: int,
    )
        requires
            0 <= extra_idx < actual.len(),
            !spec_bytes_in_list(expected, actual[extra_idx]@),
        ensures
            !spec_path_sets_equal(expected, actual),
    {
    }

    impl PackSchemaVersion {
        /// Return the underlying positive manifest schema discriminator (`1`).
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

    impl FindingDisposition {
        /// Spec mapping from [`FindingDisposition`] to its [`ClaimStatus`].
        pub open spec fn spec_claim_status(self) -> ClaimStatus {
            match self {
                Self::Observed => ClaimStatus::Observed,
                Self::Inferred => ClaimStatus::Inferred,
                Self::Contested => ClaimStatus::Contested,
            }
        }

        /// Convert this cross-review disposition into its authorized [`ClaimStatus`].
        #[inline]
        #[must_use]
        pub const fn to_claim_status(self) -> (out: ClaimStatus)
            ensures
                out == self.spec_claim_status(),
                (self == Self::Observed) <==> (out == ClaimStatus::Observed),
                (self == Self::Inferred) <==> (out == ClaimStatus::Inferred),
                (self == Self::Contested) <==> (out == ClaimStatus::Contested),
                !out.spec_requires_human_ruling(),
        {
            match self {
                Self::Observed => ClaimStatus::Observed,
                Self::Inferred => ClaimStatus::Inferred,
                Self::Contested => ClaimStatus::Contested,
            }
        }
    }

    /// Formal proof that every [`FindingDisposition`] maps to a [`ClaimStatus`]
    /// authorized for automated [`SignalSource::CrossReview`] emission without
    /// ever minting a human-ruling state.
    #[cfg(verus_keep_ghost)]
    pub(crate) proof fn lemma_cross_review_disposition_always_authorized(
        disposition: FindingDisposition,
    )
        ensures
            SignalSource::CrossReview.spec_is_automated(),
            !disposition.spec_claim_status().spec_requires_human_ruling(),
    {
    }

    impl DiffFileStatus {
        /// Spec predicate: `true` iff `git diff --name-status -z` emits a source
        /// path before the destination path (`Renamed` or `Copied`).
        pub open spec fn spec_has_source_path(self) -> bool {
            matches!(self, Self::Renamed | Self::Copied)
        }

        /// Spec predicate: `true` iff this change also alters or removes the
        /// source path (`Renamed`), so both source and destination paths count
        /// as affected.
        pub open spec fn spec_source_path_is_affected(self) -> bool {
            matches!(self, Self::Renamed)
        }

        /// Spec predicate: `true` iff this change removes the file (`Deleted`).
        pub open spec fn spec_is_deleted(self) -> bool {
            matches!(self, Self::Deleted)
        }

        /// Spec predicate: `true` iff a `.py` destination path under this status
        /// triggers the `no-python` hard constraint (every status except `Deleted`).
        pub open spec fn spec_triggers_no_python_constraint(self) -> bool {
            !self.spec_is_deleted()
        }

        /// Return `true` iff `git diff --name-status -z` emits a source path
        /// before the destination path (`Renamed` or `Copied`).
        #[inline]
        #[must_use]
        pub const fn has_source_path(self) -> (out: bool)
            ensures
                out == self.spec_has_source_path(),
                out <==> (self == Self::Renamed || self == Self::Copied),
        {
            matches!(self, Self::Renamed | Self::Copied)
        }

        /// Return `true` iff this change also alters or removes its source path
        /// (`Renamed`).
        #[inline]
        #[must_use]
        pub const fn source_path_is_affected(self) -> (out: bool)
            ensures
                out == self.spec_source_path_is_affected(),
                out <==> (self == Self::Renamed),
                out ==> self.spec_has_source_path(),
        {
            matches!(self, Self::Renamed)
        }

        /// Return `true` iff this change deletes the file (`Deleted`).
        #[inline]
        #[must_use]
        pub const fn is_deleted(self) -> (out: bool)
            ensures
                out == self.spec_is_deleted(),
                out <==> (self == Self::Deleted),
        {
            matches!(self, Self::Deleted)
        }

        /// Return `true` iff a `.py` destination path under this status triggers
        /// the `no-python` hard constraint (every status except [`Self::Deleted`]).
        #[inline]
        #[must_use]
        pub const fn triggers_no_python_constraint(self) -> (out: bool)
            ensures
                out == self.spec_triggers_no_python_constraint(),
                out <==> (self != Self::Deleted),
        {
            !self.is_deleted()
        }
    }

    /// Formal proof that [`DiffFileStatus::Deleted`] is the sole status excluded
    /// from the `no-python` constraint, never carries a source path, and cleanly
    /// partitions the closed status set against `spec_triggers_no_python_constraint`.
    #[cfg(verus_keep_ghost)]
    pub(crate) proof fn lemma_diff_file_status_no_python_partition(status: DiffFileStatus)
        ensures
            status.spec_is_deleted() <==> !status.spec_triggers_no_python_constraint(),
            status.spec_source_path_is_affected() ==> status.spec_has_source_path(),
            status.spec_is_deleted() ==> !status.spec_has_source_path(),
    {
    }

    /// Remaining old-file and new-file lines expected in an active unified-diff hunk.
    ///
    /// While `old_remaining > 0 || new_remaining > 0`, the parser stays strictly
    /// in hunk-body mode (`is_active() == true`) and never interprets any line
    /// (such as `+++ b/...` or `diff --git ...`) as a diff header.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct HunkRemaining {
        /// Remaining old-file (`-` or ` `) lines in the current hunk.
        pub old_remaining: usize,
        /// Remaining new-file (`+` or ` `) lines in the current hunk.
        pub new_remaining: usize,
    }

    /// Closed classification of a single line inside an active unified-diff hunk.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum HunkBodyLineKind {
        /// Added line (`+...`): consumes one new-file line.
        Added,
        /// Removed line (`-...`): consumes one old-file line.
        Removed,
        /// Context line (` ...`): consumes one old-file line and one new-file line.
        Context,
        /// No-newline marker (`\ ...`): consumes zero lines.
        NoNewline,
    }

    /// Closed result of advancing a [`HunkRemaining`] state by one hunk-body line.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum HunkStepOutcome {
        /// Line satisfied the remaining counts; carries the updated counts and
        /// whether the line is an added line (`record_added == true`).
        Consumed {
            /// Updated remaining counts after consuming this line.
            next: HunkRemaining,
            /// `true` iff this line is a `+` added line to record.
            record_added: bool,
        },
        /// Line exceeded the hunk's remaining old or new count (malformed diff).
        CountUnderflow,
    }

    impl HunkRemaining {
        /// Spec predicate: `true` iff at least one old or new hunk line remains.
        pub open spec fn spec_is_active(self) -> bool {
            self.old_remaining > 0 || self.new_remaining > 0
        }

        /// Spec sum of remaining old and new lines (progress measure for `+`/`-`/` `).
        pub open spec fn spec_total_remaining(self) -> int {
            self.old_remaining as int + self.new_remaining as int
        }

        /// Return `true` iff the parser must remain in hunk-body mode instead of reading headers.
        #[inline]
        #[must_use]
        pub const fn is_active(self) -> (out: bool)
            ensures
                out == self.spec_is_active(),
                out <==> (self.old_remaining > 0 || self.new_remaining > 0),
        {
            self.old_remaining > 0 || self.new_remaining > 0
        }

        /// Advance this active hunk state by one classified hunk-body line.
        #[must_use]
        pub const fn step(self, kind: HunkBodyLineKind) -> (out: HunkStepOutcome)
            ensures
                match (kind, out) {
                    (HunkBodyLineKind::Added, HunkStepOutcome::Consumed { next, record_added }) =>
                        self.new_remaining > 0
                            && next.old_remaining == self.old_remaining
                            && next.new_remaining == self.new_remaining - 1
                            && next.spec_total_remaining() == self.spec_total_remaining() - 1
                            && record_added,
                    (HunkBodyLineKind::Added, HunkStepOutcome::CountUnderflow) =>
                        self.new_remaining == 0,
                    (HunkBodyLineKind::Removed, HunkStepOutcome::Consumed { next, record_added }) =>
                        self.old_remaining > 0
                            && next.old_remaining == self.old_remaining - 1
                            && next.new_remaining == self.new_remaining
                            && next.spec_total_remaining() == self.spec_total_remaining() - 1
                            && !record_added,
                    (HunkBodyLineKind::Removed, HunkStepOutcome::CountUnderflow) =>
                        self.old_remaining == 0,
                    (HunkBodyLineKind::Context, HunkStepOutcome::Consumed { next, record_added }) =>
                        self.old_remaining > 0
                            && self.new_remaining > 0
                            && next.old_remaining == self.old_remaining - 1
                            && next.new_remaining == self.new_remaining - 1
                            && next.spec_total_remaining() == self.spec_total_remaining() - 2
                            && !record_added,
                    (HunkBodyLineKind::Context, HunkStepOutcome::CountUnderflow) =>
                        self.old_remaining == 0 || self.new_remaining == 0,
                    (HunkBodyLineKind::NoNewline, HunkStepOutcome::Consumed { next, record_added }) =>
                        next == self && !record_added,
                    (HunkBodyLineKind::NoNewline, HunkStepOutcome::CountUnderflow) => false,
                },
        {
            match kind {
                HunkBodyLineKind::Added => {
                    if self.new_remaining == 0 {
                        HunkStepOutcome::CountUnderflow
                    } else {
                        HunkStepOutcome::Consumed {
                            next: Self {
                                old_remaining: self.old_remaining,
                                new_remaining: self.new_remaining - 1,
                            },
                            record_added: true,
                        }
                    }
                }
                HunkBodyLineKind::Removed => {
                    if self.old_remaining == 0 {
                        HunkStepOutcome::CountUnderflow
                    } else {
                        HunkStepOutcome::Consumed {
                            next: Self {
                                old_remaining: self.old_remaining - 1,
                                new_remaining: self.new_remaining,
                            },
                            record_added: false,
                        }
                    }
                }
                HunkBodyLineKind::Context => {
                    if self.old_remaining == 0 || self.new_remaining == 0 {
                        HunkStepOutcome::CountUnderflow
                    } else {
                        HunkStepOutcome::Consumed {
                            next: Self {
                                old_remaining: self.old_remaining - 1,
                                new_remaining: self.new_remaining - 1,
                            },
                            record_added: false,
                        }
                    }
                }
                HunkBodyLineKind::NoNewline => {
                    HunkStepOutcome::Consumed { next: self, record_added: false }
                }
            }
        }
    }

    /// Formal proof that any `+` line (including one starting with `++ b/` or
    /// `+++ b/`) encountered while `new_remaining > 0` stays inside hunk-body
    /// mode and never leaves an unfinished hunk prematurely.
    #[cfg(verus_keep_ghost)]
    pub(crate) proof fn lemma_added_line_in_active_hunk_never_hijacks_header(
        state: HunkRemaining,
    )
        requires
            state.new_remaining > 0,
        ensures
            state.spec_is_active(),
            state.new_remaining > 1 ==> (HunkRemaining {
                old_remaining: state.old_remaining,
                new_remaining: (state.new_remaining - 1) as usize,
            }).spec_is_active(),
    {
    }

    /// Closed classification of valid non-empty `" b/"` boundaries inside the
    /// slice following `"a/"` in an unquoted `diff --git a/<A> b/<B>` header.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum UnquotedDiffGitSplit {
        /// No `" b/"` boundary leaves both `<A>` and `<B>` non-empty.
        NoValidSplit,
        /// Exactly one `" b/"` boundary at `sep_idx` leaves both `<A>` and `<B>` non-empty.
        Unique {
            /// Byte offset of `' '` in `" b/"` within `after_a`.
            sep_idx: usize,
        },
        /// Two or more `" b/"` boundaries leave both `<A>` and `<B>` non-empty.
        Ambiguous,
    }

    /// Spec predicate: byte index `sep_idx` inside `after_a` is a valid `" b/"`
    /// boundary separating a non-empty source path (`after_a[..sep_idx]`, not
    /// ending with `'/'`) from a non-empty destination path
    /// (`after_a[sep_idx + 3..]`).
    pub(crate) open spec fn spec_is_valid_b_sep(after_a: Seq<u8>, sep_idx: int) -> bool {
        1 <= sep_idx
            && sep_idx + 3 < after_a.len()
            && after_a[sep_idx - 1] != b'/'
            && after_a[sep_idx] == b' '
            && after_a[sep_idx + 1] == b'b'
            && after_a[sep_idx + 2] == b'/'
    }

    /// Scan `after_a` (the bytes following `"a/"` in an unquoted `diff --git`
    /// header) for valid non-empty `" b/"` split boundaries.
    fn find_unquoted_diff_git_split(after_a: &[u8]) -> (out: UnquotedDiffGitSplit)
        ensures
            match out {
                UnquotedDiffGitSplit::NoValidSplit => {
                    forall|i: int| !#[trigger] spec_is_valid_b_sep(after_a@, i)
                }
                UnquotedDiffGitSplit::Unique { sep_idx } => {
                    spec_is_valid_b_sep(after_a@, sep_idx as int)
                        && forall|i: int|
                            #[trigger] spec_is_valid_b_sep(after_a@, i) ==> i == sep_idx as int
                }
                UnquotedDiffGitSplit::Ambiguous => {
                    exists|i: int, j: int|
                        #![trigger spec_is_valid_b_sep(after_a@, i), spec_is_valid_b_sep(after_a@, j)]
                        i < j
                            && spec_is_valid_b_sep(after_a@, i)
                            && spec_is_valid_b_sep(after_a@, j)
                }
            },
    {
        if after_a.len() < 5 {
            return UnquotedDiffGitSplit::NoValidSplit;
        }
        let limit = after_a.len() - 4;
        let mut idx: usize = 1;
        let mut found: Option<usize> = None;
        while idx <= limit
            invariant
                limit == after_a@.len() - 4,
                1 <= idx <= limit + 1,
                match found {
                    None => {
                        forall|k: int|
                            0 <= k < idx ==> !#[trigger] spec_is_valid_b_sep(after_a@, k)
                    }
                    Some(first) => {
                        1 <= first < idx
                            && spec_is_valid_b_sep(after_a@, first as int)
                            && forall|k: int|
                                0 <= k < idx && #[trigger] spec_is_valid_b_sep(after_a@, k)
                                    ==> k == first as int
                    }
                },
            decreases (limit as int) + 1 - (idx as int),
        {
            if after_a[idx] == b' '
                && after_a[idx + 1] == b'b'
                && after_a[idx + 2] == b'/'
                && after_a[idx - 1] != b'/'
            {
                match found {
                    None => {
                        found = Some(idx);
                    }
                    Some(_first) => {
                        proof {
                            assert(_first < idx);
                            assert(spec_is_valid_b_sep(after_a@, _first as int));
                            assert(spec_is_valid_b_sep(after_a@, idx as int));
                        }
                        return UnquotedDiffGitSplit::Ambiguous;
                    }
                }
            }
            idx += 1;
        }
        match found {
            None => UnquotedDiffGitSplit::NoValidSplit,
            Some(sep_idx) => UnquotedDiffGitSplit::Unique { sep_idx },
        }
    }

    /// Formal proof that a leading `" b/"` at byte index `0` (such as a folder
    /// named `" b"` at the repository root in `diff --git a/ b/f b/g`) is never
    /// a valid separator between non-empty source and destination paths.
    #[cfg(verus_keep_ghost)]
    pub(crate) proof fn lemma_space_b_folder_prefix_not_valid_sep(after_a: Seq<u8>)
        ensures
            !spec_is_valid_b_sep(after_a, 0),
    {
    }

    /// Closed state of destination-path resolution for the active `diff --git`
    /// file block.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum DiffBlockPathPhase {
        /// Outside a file block or already resolved by `rename to`, `copy to`,
        /// or `+++ b/`.
        Resolved,
        /// Current `diff --git` header yielded an unambiguous fallback path.
        PendingFallback,
        /// Current unquoted `diff --git` header had multiple valid `" b/"`
        /// boundaries and must be resolved by an authoritative header before
        /// block end.
        PendingAmbiguous,
    }

    /// Closed action taken when closing a `diff --git` block at the next
    /// `diff --git` header or at EOF.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum DiffBlockCloseAction {
        /// Block was already resolved (or no block was open); nothing to record.
        AlreadyResolved,
        /// Block ended without an authoritative override; record the fallback path.
        RecordFallback,
        /// Block ended without resolving an ambiguous header; fail closed.
        FailUnresolvedAmbiguous,
    }

    /// Closed header event that updates [`DiffBlockPathPhase`] within an active
    /// `diff --git` file block.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum DiffBlockPathEvent {
        /// Authoritative destination path arrived (`rename to`, `copy to`, or `+++ b/`).
        AuthoritativePath,
        /// Deletion target marker (`+++ /dev/null`) arrived.
        DevNullPlus,
    }

    impl DiffBlockPathPhase {
        /// Spec state transition for one header event inside an active `diff --git` block.
        pub(crate) open spec fn spec_step(self, event: DiffBlockPathEvent) -> Self {
            match event {
                DiffBlockPathEvent::AuthoritativePath => Self::Resolved,
                DiffBlockPathEvent::DevNullPlus => self,
            }
        }

        /// Spec block-end close decision for this phase.
        pub(crate) open spec fn spec_close(self) -> DiffBlockCloseAction {
            match self {
                Self::Resolved => DiffBlockCloseAction::AlreadyResolved,
                Self::PendingFallback => DiffBlockCloseAction::RecordFallback,
                Self::PendingAmbiguous => DiffBlockCloseAction::FailUnresolvedAmbiguous,
            }
        }

        /// Advance this block path phase on an authoritative header (`rename to`,
        /// `copy to`, or `+++ b/`) or deletion marker (`+++ /dev/null`).
        #[inline]
        const fn step(self, event: DiffBlockPathEvent) -> (out: Self)
            ensures
                out == self.spec_step(event),
                (event == DiffBlockPathEvent::AuthoritativePath) ==> (out == Self::Resolved),
                (event == DiffBlockPathEvent::DevNullPlus) ==> (out == self),
        {
            match event {
                DiffBlockPathEvent::AuthoritativePath => Self::Resolved,
                DiffBlockPathEvent::DevNullPlus => self,
            }
        }

        /// Decide the block-end action when the next `diff --git` header or EOF
        /// terminates the active block.
        #[inline]
        const fn close(self) -> (out: DiffBlockCloseAction)
            ensures
                out == self.spec_close(),
                (self == Self::Resolved) <==> (out == DiffBlockCloseAction::AlreadyResolved),
                (self == Self::PendingFallback) <==> (out == DiffBlockCloseAction::RecordFallback),
                (self == Self::PendingAmbiguous) <==> (
                    out == DiffBlockCloseAction::FailUnresolvedAmbiguous
                ),
        {
            match self {
                Self::Resolved => DiffBlockCloseAction::AlreadyResolved,
                Self::PendingFallback => DiffBlockCloseAction::RecordFallback,
                Self::PendingAmbiguous => DiffBlockCloseAction::FailUnresolvedAmbiguous,
            }
        }
    }

    /// Formal proof that any authoritative destination header (`rename to`,
    /// `copy to`, or `+++ b/`) resolves any block phase (including an ambiguous
    /// unquoted `diff --git` header) so block close never fails or emits a stale
    /// fallback.
    #[cfg(verus_keep_ghost)]
    pub(crate) proof fn lemma_authoritative_header_clears_ambiguous_block(
        phase: DiffBlockPathPhase,
    )
        ensures
            phase.spec_step(DiffBlockPathEvent::AuthoritativePath) == DiffBlockPathPhase::Resolved,
            phase.spec_step(DiffBlockPathEvent::AuthoritativePath).spec_close()
                == DiffBlockCloseAction::AlreadyResolved,
    {
    }

    /// Formal proof that an ambiguous `diff --git` header without an
    /// authoritative path always fails closed at block end, even if `+++ /dev/null`
    /// appears inside the block.
    #[cfg(verus_keep_ghost)]
    pub(crate) proof fn lemma_unresolved_ambiguous_block_fails_closed()
        ensures
            DiffBlockPathPhase::PendingAmbiguous.spec_close()
                == DiffBlockCloseAction::FailUnresolvedAmbiguous,
            DiffBlockPathPhase::PendingAmbiguous
                .spec_step(DiffBlockPathEvent::DevNullPlus)
                .spec_close()
                == DiffBlockCloseAction::FailUnresolvedAmbiguous,
    {
    }

    /// Formal proof that the `DiffBlockPathPhase` state machine selects
    /// `DiffBlockCloseAction::RecordFallback` at block end after
    /// `DiffBlockPathEvent::DevNullPlus` in `DiffBlockPathPhase::PendingFallback`
    /// (payload preservation and `seen_files` insertion live in
    /// `DiffBlockPathState::finalize` and `parse_diff_patch`).
    #[cfg(verus_keep_ghost)]
    pub(crate) proof fn lemma_fallback_survives_dev_null_deletion()
        ensures
            DiffBlockPathPhase::PendingFallback
                .spec_step(DiffBlockPathEvent::DevNullPlus)
                .spec_close()
                == DiffBlockCloseAction::RecordFallback,
    {
    }

    /// Spec predicate: `true` iff `byte` is an ASCII Rust identifier character (`[A-Za-z0-9_]`).
    pub(crate) open spec fn spec_is_ascii_ident_byte(byte: u8) -> bool {
        (b'a' <= byte && byte <= b'z')
            || (b'A' <= byte && byte <= b'Z')
            || (b'0' <= byte && byte <= b'9')
            || byte == b'_'
    }

    /// Return `true` iff `byte` is an ASCII Rust identifier character (`[A-Za-z0-9_]`).
    #[inline]
    const fn is_ascii_ident_byte(byte: u8) -> (out: bool)
        ensures
            out == spec_is_ascii_ident_byte(byte),
    {
        matches!(byte, b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'_')
    }

    /// Spec byte offset where the first unquoted `//` Rust line comment starts,
    /// or `bytes.len()` when no unquoted `//` appears.
    pub(crate) open spec fn spec_rust_line_comment_start(
        bytes: Seq<u8>,
        idx: int,
        in_string: bool,
        escaped: bool,
    ) -> int
        decreases bytes.len() - idx,
    {
        if idx < 0 || idx >= bytes.len() {
            bytes.len() as int
        } else {
            let b = bytes[idx];
            if in_string {
                if escaped {
                    spec_rust_line_comment_start(bytes, idx + 1, true, false)
                } else if b == b'\\' {
                    spec_rust_line_comment_start(bytes, idx + 1, true, true)
                } else if b == b'"' {
                    spec_rust_line_comment_start(bytes, idx + 1, false, false)
                } else {
                    spec_rust_line_comment_start(bytes, idx + 1, true, false)
                }
            } else if b == b'/' && idx + 1 < bytes.len() && bytes[idx + 1] == b'/' {
                idx
            } else if b == b'"' {
                spec_rust_line_comment_start(bytes, idx + 1, true, false)
            } else {
                spec_rust_line_comment_start(bytes, idx + 1, false, false)
            }
        }
    }

    /// Return the byte offset where the first unquoted `//` Rust line comment
    /// starts in `bytes`, or `bytes.len()` when none is present.
    fn rust_line_comment_start(bytes: &[u8]) -> (out: usize)
        ensures
            out <= bytes@.len(),
            out as int == spec_rust_line_comment_start(bytes@, 0, false, false),
            out < bytes@.len() ==> (
                out + 1 < bytes@.len()
                    && bytes@[out as int] == b'/'
                    && bytes@[out as int + 1] == b'/'
            ),
    {
        let mut idx: usize = 0;
        let mut in_string = false;
        let mut escaped = false;
        while idx < bytes.len()
            invariant
                idx <= bytes@.len(),
                !in_string ==> !escaped,
                spec_rust_line_comment_start(bytes@, 0, false, false)
                    == spec_rust_line_comment_start(bytes@, idx as int, in_string, escaped),
            decreases bytes@.len() - idx,
        {
            let b = bytes[idx];
            if in_string {
                if escaped {
                    escaped = false;
                } else if b == b'\\' {
                    escaped = true;
                } else if b == b'"' {
                    in_string = false;
                }
            } else if b == b'/' && idx + 1 < bytes.len() && bytes[idx + 1] == b'/' {
                return idx;
            } else if b == b'"' {
                in_string = true;
            }
            idx += 1;
        }
        bytes.len()
    }

    /// Spec predicate: `needle` matches `haystack` verbatim starting at `start`.
    pub(crate) open spec fn spec_bytes_match_at(
        haystack: Seq<u8>,
        start: int,
        needle: Seq<u8>,
    ) -> bool {
        0 <= start
            && start + needle.len() <= haystack.len()
            && forall|k: int| 0 <= k < needle.len() ==> #[trigger] haystack[start + k] == needle[k]
    }

    /// Spec predicate: `word` matches `haystack` at `start` with an ASCII
    /// non-identifier left boundary and optional ASCII non-identifier right boundary.
    pub(crate) open spec fn spec_word_match_at(
        haystack: Seq<u8>,
        start: int,
        word: Seq<u8>,
        require_right_boundary: bool,
    ) -> bool {
        spec_bytes_match_at(haystack, start, word)
            && (start == 0 || !spec_is_ascii_ident_byte(haystack[start - 1]))
            && (!require_right_boundary
                || start + word.len() == haystack.len()
                || !spec_is_ascii_ident_byte(haystack[start + word.len()]))
    }

    /// Find the earliest byte offset `>= start_from` where `word` matches in
    /// `haystack` with an ASCII non-identifier left boundary and (when
    /// `require_right_boundary` is `true`) an ASCII non-identifier right boundary.
    fn find_ascii_word_from(
        haystack: &[u8],
        word: &[u8],
        start_from: usize,
        require_right_boundary: bool,
    ) -> (out: Option<usize>)
        requires
            word@.len() > 0,
            start_from <= haystack@.len(),
        ensures
            match out {
                Some(pos) => {
                    start_from <= pos
                        && pos + word@.len() <= haystack@.len()
                        && spec_word_match_at(haystack@, pos as int, word@, require_right_boundary)
                        && forall|i: int|
                            start_from <= i < pos ==> !#[trigger] spec_word_match_at(
                                haystack@,
                                i,
                                word@,
                                require_right_boundary,
                            )
                }
                None => {
                    forall|i: int|
                        start_from <= i < haystack@.len() ==> !#[trigger] spec_word_match_at(
                            haystack@,
                            i,
                            word@,
                            require_right_boundary,
                        )
                }
            },
    {
        let hay_len = haystack.len();
        let word_len = word.len();
        if word_len > hay_len {
            return None;
        }
        let limit = hay_len - word_len;
        let mut idx = start_from;
        while idx <= limit
            invariant
                hay_len == haystack@.len(),
                word_len == word@.len(),
                word_len > 0,
                limit == hay_len - word_len,
                start_from <= idx,
                forall|i: int|
                    start_from <= i < idx ==> !#[trigger] spec_word_match_at(
                        haystack@,
                        i,
                        word@,
                        require_right_boundary,
                    ),
            decreases (limit as int) + 1 - (idx as int),
        {
            let left_ok = idx == 0 || !is_ascii_ident_byte(haystack[idx - 1]);
            let right_ok = !require_right_boundary
                || idx + word_len == hay_len
                || !is_ascii_ident_byte(haystack[idx + word_len]);
            if left_ok && right_ok {
                let mut k: usize = 0;
                while k < word_len && haystack[idx + k] == word[k]
                    invariant
                        hay_len == haystack@.len(),
                        word_len == word@.len(),
                        k <= word_len,
                        idx <= limit,
                        limit == hay_len - word_len,
                        forall|j: int|
                            0 <= j < k ==> #[trigger] haystack@[idx as int + j] == word@[j],
                    decreases word_len - k,
                {
                    k += 1;
                }
                if k == word_len {
                    return Some(idx);
                }
            }
            idx += 1;
        }
        None
    }

    /// Formal proof that a line beginning with `//` produces an empty code prefix.
    #[cfg(verus_keep_ghost)]
    pub(crate) proof fn lemma_leading_line_comment_yields_empty_code(bytes: Seq<u8>)
        requires
            bytes.len() >= 2,
            bytes[0] == b'/',
            bytes[1] == b'/',
        ensures
            spec_rust_line_comment_start(bytes, 0, false, false) == 0,
    {
    }

    /// Formal proof that whole-word matching (`require_right_boundary == true`)
    /// rejects an identifier-attached suffix such as `unsafe_code`.
    #[cfg(verus_keep_ghost)]
    pub(crate) proof fn lemma_whole_word_rejects_ident_suffix(
        haystack: Seq<u8>,
        start: int,
        word: Seq<u8>,
    )
        requires
            0 <= start,
            start + word.len() < haystack.len(),
            spec_is_ascii_ident_byte(haystack[start + word.len()]),
        ensures
            !spec_word_match_at(haystack, start, word, true),
    {
    }

    /// Exact conservation accounting when capping a deduplicated collection
    /// to a signal's fixed maximum capacity (`MAX_AFFECTED_CRATES` or `MAX_LINKED_TAGS`).
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct CappedCount {
        /// Number of distinct items retained (`kept <= max`).
        pub kept: usize,
        /// Number of distinct items omitted beyond the cap (`kept + omitted == total`).
        pub omitted: usize,
    }

    impl CappedCount {
        /// Spec predicate asserting exact capacity-bound and count-conservation invariants.
        pub open spec fn spec_valid_for(self, total: usize, max: usize) -> bool {
            self.kept <= max
                && (self.kept as int) + (self.omitted as int) == (total as int)
                && (self.omitted > 0 <==> total > max)
                && (self.omitted > 0 ==> self.kept == max)
                && (total <= max ==> self.kept == total && self.omitted == 0)
        }

        /// Compute the exact `(kept, omitted)` split for `total` distinct items
        /// capped at `max` without aborting or dropping omission accounting.
        #[inline]
        #[must_use]
        pub const fn compute(total: usize, max: usize) -> (out: Self)
            ensures
                out.spec_valid_for(total, max),
        {
            let omitted = total.saturating_sub(max);
            Self { kept: total - omitted, omitted }
        }

        /// Return `true` iff at least one distinct item was omitted beyond `max`.
        #[inline]
        #[must_use]
        pub const fn has_omissions(self) -> (out: bool)
            ensures
                out <==> (self.omitted > 0),
        {
            self.omitted > 0
        }
    }

    /// Formal proof that capping any subset (such as one file's tags) never omits
    /// more items than capping its superset (such as the full revision range's tags),
    /// so zero range omissions guarantees zero per-file omissions.
    #[cfg(verus_keep_ghost)]
    pub(crate) proof fn lemma_subset_omitted_le_superset_omitted(
        subset_total: usize,
        superset_total: usize,
        max: usize,
    )
        requires
            subset_total <= superset_total,
        ensures
            ({
                let sub = if subset_total <= max { 0int } else { (subset_total - max) as int };
                let sup = if superset_total <= max { 0int } else { (superset_total - max) as int };
                sub <= sup && (sup == 0 ==> sub == 0)
            }),
    {
    }
}

impl PinnedRange {
    /// Format the immutable `<base_oid>..<head_oid>` two-dot range argument for `git diff`.
    #[must_use]
    pub fn diff_arg(&self) -> String {
        format!("{}..{}", self.base.as_str(), self.head.as_str())
    }

    fn diff_command_arg(&self) -> CommandArg {
        CommandArg::concat_short([
            crate::types::git_oid_short_arg(&self.base),
            short_command_arg!(".."),
            crate::types::git_oid_short_arg(&self.head),
        ])
    }

    /// Build canonical `git diff --name-status -z` arguments strictly from the
    /// pinned commit OIDs.
    #[must_use]
    pub fn name_status_diff_args(&self) -> CommandArgs {
        CommandArgs::from_validated_array([
            static_command_arg!("diff"),
            static_command_arg!("--name-status"),
            static_command_arg!("-z"),
            static_command_arg!("--no-ext-diff"),
            static_command_arg!("--no-textconv"),
            static_command_arg!("--no-relative"),
            self.diff_command_arg(),
            static_command_arg!("--"),
        ])
    }

    /// Build canonical `git diff --unified=0` arguments strictly from the pinned
    /// commit OIDs.
    #[must_use]
    pub fn unified_patch_diff_args(&self) -> CommandArgs {
        CommandArgs::from_validated_array([
            static_command_arg!("diff"),
            static_command_arg!("--unified=0"),
            static_command_arg!("--no-color"),
            static_command_arg!("--no-ext-diff"),
            static_command_arg!("--no-textconv"),
            static_command_arg!("--no-relative"),
            static_command_arg!("--inter-hunk-context=0"),
            static_command_arg!("--submodule=short"),
            static_command_arg!("--src-prefix=a/"),
            static_command_arg!("--dst-prefix=b/"),
            self.diff_command_arg(),
            static_command_arg!("--"),
        ])
    }
}

impl fmt::Display for PinnedRange {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}..{}", self.base.as_str(), self.head.as_str())
    }
}

/// Validated options for the `sym review` subcommand.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewOptions {
    /// Path to `babl-f.pack.yaml` or directory containing `babl-f.pack.yaml`.
    pub pack: PackManifestPath,
    /// Pinned two-dot Git revision range (`BASE..HEAD`).
    pub rev: RevisionRange,
    /// Active [`WorkStratum`] whose rubrics and detectors are loaded.
    pub stratum: WorkStratum,
    /// Optional append-only `babl-f` JSONL signal log output path.
    pub output_log: Option<SignalLogPath>,
    /// Optional explicit local preferences Markdown file path.
    pub preferences: Option<PreferencesPath>,
    /// Output formatting mode (`Text` or `Json`).
    pub format: OutputFormat,
}

/// Fail-closed validation error returned when loading or parsing a `babl-f` pack.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum PackValidationError {
    /// Manifest YAML could not be parsed or had an invalid document shape.
    #[error("invalid pack manifest YAML: {0}")]
    InvalidYaml(String),
    /// Required manifest field or active stratum entry was absent.
    #[error("missing required pack manifest field `{0}`")]
    MissingField(&'static str),
    /// Manifest field failed domain or closed-set validation.
    #[error("invalid pack manifest field `{field}`: {detail}")]
    InvalidField {
        /// Manifest field path.
        field: &'static str,
        /// Validation failure detail.
        detail: String,
    },
    /// Duplicate identifier appeared inside a pack manifest collection.
    #[error("duplicate {kind} identifier `{id}` in pack manifest")]
    DuplicateId {
        /// Collection kind (`authority_order`, `hard_constraint`, `detector`, or `reviewer`).
        kind: &'static str,
        /// Repeated identifier value.
        id: String,
    },
    /// Declared rubric path attempted parent traversal, absolute access, or symlink escape.
    #[error("rubric path `{path}` escapes pack root")]
    RubricPathEscape {
        /// Rejected rubric path.
        path: String,
    },
    /// Active stratum declared a rubric file that does not exist as a regular file.
    #[error("missing active stratum rubric file `{path}`")]
    MissingRubricFile {
        /// Missing rubric relative path.
        path: String,
    },
}

/// Compact non-negotiable hard constraint declared by a `babl-f` pack.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HardConstraint {
    /// Unique constraint identifier.
    pub id: RuleId,
    /// Single-line constraint rule statement.
    pub rule: SignalSummary,
    /// Associated detector identifier.
    pub detector: RuleId,
}

/// Validated relative rubric file reference (with optional Markdown `#anchor`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RubricFileRef {
    /// Relative POSIX path under the pack root (verified traversal-free).
    pub rel_path: String,
    /// Optional `#anchor` heading fragment.
    pub fragment: Option<String>,
}

impl RubricFileRef {
    /// Render the canonical `rel_path` or `rel_path#fragment` reference string.
    #[must_use]
    pub fn display_ref(&self) -> String {
        match &self.fragment {
            Some(frag) => format!("{}#{frag}", self.rel_path),
            None => self.rel_path.clone(),
        }
    }
}

/// Validated rubric bundle for one [`WorkStratum`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StratumRubric {
    /// Work Stratum owning these rubric files.
    pub stratum: WorkStratum,
    /// Human-readable stratum label.
    pub label: SignalSummary,
    /// Ordered list of traversal-free rubric file references.
    pub files: Vec<RubricFileRef>,
}

/// Validated detector entry declared by a `babl-f` pack.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackDetector {
    /// Unique detector identifier.
    pub id: RuleId,
    /// Primary [`WorkStratum`] governed by this detector.
    pub stratum: WorkStratum,
    /// Execution cadence tier.
    pub tier: DetectorTier,
    /// Declared detector command text.
    pub command: SignalSummary,
    /// Optional declared autofix command text.
    pub autofix_command: Option<SignalSummary>,
    /// Fail-closed or advisory-or-strict exit semantics.
    pub exit_semantics: ExitSemantics,
}

/// Validated cross-review reviewer profile declared by a `babl-f` pack.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CrossReviewReviewer {
    /// Unique reviewer profile identifier.
    pub id: RuleId,
    /// Target [`WorkStratum`] set evaluated by this reviewer.
    pub target_strata: Vec<WorkStratum>,
    /// Focus area identifiers.
    pub focus: Vec<RuleId>,
    /// Optional triage routing target.
    pub triage_route: Option<SignalSummary>,
}

/// Validated `cross_review` manifest section enforcing read-only pinned inspection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CrossReviewProfile {
    /// Strictly read-only execution mode.
    pub mode: ReviewMode,
    /// Strictly revision-pinned range isolation.
    pub isolation: ReviewIsolation,
    /// Explicitly disallowed mutating actions (always includes `edit-files`).
    pub disallowed_actions: Vec<RuleId>,
    /// Declared reviewer profiles.
    pub reviewers: Vec<CrossReviewReviewer>,
}

/// Validated in-memory `babl-f.pack.yaml` manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackManifest {
    /// Manifest schema discriminator (`1`).
    pub schema_version: PackSchemaVersion,
    /// Validated pack identifier.
    pub pack_id: PackId,
    /// Validated pinned pack release identifier.
    pub pack_version: PackVersion,
    /// Ordered authority hierarchy entries.
    pub authority_order: Vec<RuleId>,
    /// Compact hard constraints loaded across every stratum.
    pub hard_constraints: Vec<HardConstraint>,
    /// Stratified rubrics keyed by [`WorkStratum`].
    pub stratified_rubrics: BTreeMap<WorkStratum, StratumRubric>,
    /// Declared detectors with unique IDs.
    pub detectors: Vec<PackDetector>,
    /// Read-only cross-review profile.
    pub cross_review: CrossReviewProfile,
}

/// One rubric file loaded strictly for the active [`WorkStratum`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedRubric {
    /// Canonical relative path (plus optional `#fragment`).
    pub reference: String,
    /// Bounded UTF-8 rubric text read from disk.
    pub content: String,
}

/// Selectively loaded active-stratum context (never loading unrelated strata).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveStratumContext {
    /// Active [`WorkStratum`] being reviewed.
    pub stratum: WorkStratum,
    /// Rubric files loaded exclusively for `stratum`.
    pub loaded_rubrics: Vec<LoadedRubric>,
    /// Unrelated [`WorkStratum`] buckets intentionally skipped without disk reads.
    pub skipped_strata: Vec<WorkStratum>,
}

/// Polarity of a policy rule stance extracted from preference or detector prose.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StancePolarity {
    /// Policy requires the normalized subject token.
    Requires,
    /// Policy forbids the normalized subject token.
    Forbids,
}

/// Normalized `(polarity, subject)` policy stance used for tension detection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PolicyStance {
    /// Whether the rule requires or forbids `subject`.
    pub polarity: StancePolarity,
    /// Normalized lowercase subject token.
    pub subject: String,
}

/// Parsed residual engineering preference from `spec/PREFERENCES.md`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalPreference {
    /// Canonical local [`RuleId`] (`local:<slug>`).
    pub rule_id: RuleId,
    /// Bold preference title extracted from the Markdown bullet.
    pub title: String,
    /// Governing [`WorkStratum`] declared by the preference `stratum` metadata bullet.
    pub stratum: WorkStratum,
    /// Policy stances extracted from the preference prose.
    stances: Vec<PolicyStance>,
}

/// Observable summary returned by a read-only `sym review` execution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewSummary {
    /// Validated pack identifier.
    pub pack_id: PackId,
    /// Validated pinned pack release identifier.
    pub pack_version: PackVersion,
    /// Validated manifest schema discriminator (`1`).
    pub pack_schema_version: PackSchemaVersion,
    /// Cross-review execution mode (`read-only`).
    pub mode: ReviewMode,
    /// Cross-review isolation (`revision-pinned-range`).
    pub isolation: ReviewIsolation,
    /// Pinned Git revision range (`BASE..HEAD`).
    pub rev_range: RevisionRange,
    /// Exact resolved `BASE` commit [`GitOid`].
    pub base_commit_oid: GitOid,
    /// Exact resolved `HEAD` commit [`GitOid`].
    pub head_commit_oid: GitOid,
    /// Active [`WorkStratum`] reviewed.
    pub stratum: WorkStratum,
    /// Rubric references loaded exclusively for `stratum`.
    pub loaded_rubrics: Vec<String>,
    /// Unrelated [`WorkStratum`] entries skipped without reading their rubrics.
    pub skipped_strata: Vec<WorkStratum>,
    /// Count of always-on compact hard constraints loaded from the pack.
    pub hard_constraint_count: usize,
    /// Count of active-stratum detectors selected from the pack.
    pub active_detector_count: usize,
    /// Changed repository-relative destination file paths observed in `BASE..HEAD`.
    pub changed_files: Vec<String>,
    /// Affected workspace crate names derived from changed files (including both
    /// source and destination paths of renamed files, up to `MAX_AFFECTED_CRATES`).
    pub affected_crates: AffectedCrates,
    /// Number of additional distinct affected crates omitted beyond `MAX_AFFECTED_CRATES`.
    pub omitted_affected_crates: usize,
    /// Number of additional distinct linked tags omitted beyond `MAX_LINKED_TAGS`.
    pub omitted_linked_tags: usize,
    /// Optional append-only JSONL signal log written during this review.
    pub output_log: Option<SignalLogPath>,
    /// Emitted `FormatVersion::V1` [`SignalEvent`] payloads.
    pub signals: Vec<SignalEvent>,
}

impl ReviewSummary {
    /// Count emitted signals matching `status`.
    #[must_use]
    pub fn count_by_status(&self, status: ClaimStatus) -> usize {
        self.signals.iter().filter(|event| event.status() == status).count()
    }
}

fn yaml_hash_get<'a>(map: &'a yaml_rust2::yaml::Hash, key: &str) -> Option<&'a Yaml> {
    map.get(&Yaml::String(key.to_owned()))
}

fn require_yaml_str<'a>(
    map: &'a yaml_rust2::yaml::Hash,
    key: &'static str,
    field_path: &'static str,
) -> Result<&'a str, PackValidationError> {
    let value = yaml_hash_get(map, key).ok_or(PackValidationError::MissingField(field_path))?;
    value.as_str().ok_or_else(|| PackValidationError::InvalidField {
        field: field_path,
        detail: "expected string value".to_owned(),
    })
}

fn require_yaml_vec<'a>(
    map: &'a yaml_rust2::yaml::Hash,
    key: &'static str,
    field_path: &'static str,
) -> Result<&'a [Yaml], PackValidationError> {
    let value = yaml_hash_get(map, key).ok_or(PackValidationError::MissingField(field_path))?;
    value.as_vec().map(Vec::as_slice).ok_or_else(|| PackValidationError::InvalidField {
        field: field_path,
        detail: "expected YAML sequence".to_owned(),
    })
}

fn require_yaml_hash<'a>(
    map: &'a yaml_rust2::yaml::Hash,
    key: &'static str,
    field_path: &'static str,
) -> Result<&'a yaml_rust2::yaml::Hash, PackValidationError> {
    let value = yaml_hash_get(map, key).ok_or(PackValidationError::MissingField(field_path))?;
    value.as_hash().ok_or_else(|| PackValidationError::InvalidField {
        field: field_path,
        detail: "expected YAML mapping".to_owned(),
    })
}

fn parse_rule_id_field(raw: &str, field: &'static str) -> Result<RuleId, PackValidationError> {
    RuleId::try_new(raw.to_owned())
        .map_err(|err| PackValidationError::InvalidField { field, detail: err.to_string() })
}

fn parse_summary_field(
    raw: &str,
    field: &'static str,
) -> Result<SignalSummary, PackValidationError> {
    SignalSummary::try_new(raw.to_owned())
        .map_err(|err| PackValidationError::InvalidField { field, detail: err.to_string() })
}

fn validate_rubric_file_ref(raw: &str) -> Result<RubricFileRef, PackValidationError> {
    let trimmed = raw.trim_ascii();
    let (rel_part, fragment) = match trimmed.split_once('#') {
        Some((path_part, frag)) => {
            let clean_frag = frag.trim_ascii();
            if clean_frag.is_empty() {
                return Err(PackValidationError::InvalidField {
                    field: "stratified_rubrics.files",
                    detail: "rubric fragment after `#` must be non-empty".to_owned(),
                });
            }
            (path_part, Some(clean_frag.to_owned()))
        }
        None => (trimmed, None),
    };
    if rel_part.is_empty() || rel_part.contains('\0') || rel_part.contains('\\') {
        return Err(PackValidationError::RubricPathEscape { path: trimmed.to_owned() });
    }
    let path = Path::new(rel_part);
    if path.is_absolute() {
        return Err(PackValidationError::RubricPathEscape { path: trimmed.to_owned() });
    }
    for comp in path.components() {
        if !matches!(comp, Component::Normal(_) | Component::CurDir) {
            return Err(PackValidationError::RubricPathEscape { path: trimmed.to_owned() });
        }
    }
    Ok(RubricFileRef { rel_path: rel_part.to_owned(), fragment })
}

fn parse_schema_version(
    root: &yaml_rust2::yaml::Hash,
) -> Result<PackSchemaVersion, PackValidationError> {
    let raw = yaml_hash_get(root, "schema_version")
        .ok_or(PackValidationError::MissingField("schema_version"))?;
    let int_val = raw.as_i64().ok_or_else(|| PackValidationError::InvalidField {
        field: "schema_version",
        detail: "expected integer `1`".to_owned(),
    })?;
    let byte = u8::try_from(int_val).ok().and_then(NonZeroU8::new);
    byte.and_then(|nz| PackSchemaVersion::try_new(nz).ok()).ok_or_else(|| {
        PackValidationError::InvalidField {
            field: "schema_version",
            detail: format!("unsupported schema_version `{int_val}`; expected `1`"),
        }
    })
}

fn parse_authority_order(
    root: &yaml_rust2::yaml::Hash,
) -> Result<Vec<RuleId>, PackValidationError> {
    let items = require_yaml_vec(root, "authority_order", "authority_order")?;
    if items.is_empty() || items.len() > MAX_AUTHORITY_ORDER_ENTRIES {
        return Err(PackValidationError::InvalidField {
            field: "authority_order",
            detail: format!("expected 1..={MAX_AUTHORITY_ORDER_ENTRIES} entries"),
        });
    }
    let mut out = Vec::with_capacity(items.len());
    let mut seen = BTreeSet::new();
    for entry in items {
        let raw = entry.as_str().ok_or_else(|| PackValidationError::InvalidField {
            field: "authority_order",
            detail: "authority_order entry must be a string".to_owned(),
        })?;
        let id = parse_rule_id_field(raw, "authority_order")?;
        if !seen.insert(id.clone()) {
            return Err(PackValidationError::DuplicateId {
                kind: "authority_order",
                id: id.as_str().to_owned(),
            });
        }
        out.push(id);
    }
    Ok(out)
}

fn parse_hard_constraints(
    root: &yaml_rust2::yaml::Hash,
) -> Result<Vec<HardConstraint>, PackValidationError> {
    let items = require_yaml_vec(root, "hard_constraints", "hard_constraints")?;
    if items.is_empty() || items.len() > MAX_PACK_HARD_CONSTRAINTS {
        return Err(PackValidationError::InvalidField {
            field: "hard_constraints",
            detail: format!("expected 1..={MAX_PACK_HARD_CONSTRAINTS} entries"),
        });
    }
    let mut out = Vec::with_capacity(items.len());
    let mut seen = BTreeSet::new();
    for entry in items {
        let map = entry.as_hash().ok_or_else(|| PackValidationError::InvalidField {
            field: "hard_constraints",
            detail: "hard_constraints item must be a mapping".to_owned(),
        })?;
        let id = parse_rule_id_field(
            require_yaml_str(map, "id", "hard_constraints.id")?,
            "hard_constraints.id",
        )?;
        if !seen.insert(id.clone()) {
            return Err(PackValidationError::DuplicateId {
                kind: "hard_constraint",
                id: id.as_str().to_owned(),
            });
        }
        let rule = parse_summary_field(
            require_yaml_str(map, "rule", "hard_constraints.rule")?,
            "hard_constraints.rule",
        )?;
        let detector = parse_rule_id_field(
            require_yaml_str(map, "detector", "hard_constraints.detector")?,
            "hard_constraints.detector",
        )?;
        out.push(HardConstraint { id, rule, detector });
    }
    Ok(out)
}

fn parse_stratified_rubrics(
    root: &yaml_rust2::yaml::Hash,
) -> Result<BTreeMap<WorkStratum, StratumRubric>, PackValidationError> {
    let map = require_yaml_hash(root, "stratified_rubrics", "stratified_rubrics")?;
    if map.is_empty() {
        return Err(PackValidationError::InvalidField {
            field: "stratified_rubrics",
            detail: "must declare at least one WorkStratum".to_owned(),
        });
    }
    let mut out = BTreeMap::new();
    for (k, v) in map {
        let stratum_key = k.as_str().ok_or_else(|| PackValidationError::InvalidField {
            field: "stratified_rubrics",
            detail: "stratum key must be a string".to_owned(),
        })?;
        let stratum =
            WorkStratum::parse(stratum_key).map_err(|_| PackValidationError::InvalidField {
                field: "stratified_rubrics",
                detail: format!("unknown WorkStratum `{stratum_key}`; expected L4, L3, L2, or L1"),
            })?;
        let entry = v.as_hash().ok_or_else(|| PackValidationError::InvalidField {
            field: "stratified_rubrics",
            detail: "stratum rubric entry must be a mapping".to_owned(),
        })?;
        let label = parse_summary_field(
            require_yaml_str(entry, "label", "stratified_rubrics.label")?,
            "stratified_rubrics.label",
        )?;
        let raw_files = require_yaml_vec(entry, "files", "stratified_rubrics.files")?;
        if raw_files.is_empty() || raw_files.len() > MAX_PACK_RUBRIC_FILES {
            return Err(PackValidationError::InvalidField {
                field: "stratified_rubrics.files",
                detail: format!("expected 1..={MAX_PACK_RUBRIC_FILES} rubric files"),
            });
        }
        let mut files = Vec::with_capacity(raw_files.len());
        for raw_file in raw_files {
            let file_str = raw_file.as_str().ok_or_else(|| PackValidationError::InvalidField {
                field: "stratified_rubrics.files",
                detail: "rubric file entry must be a string".to_owned(),
            })?;
            files.push(validate_rubric_file_ref(file_str)?);
        }
        drop(out.insert(stratum, StratumRubric { stratum, label, files }));
    }
    Ok(out)
}

fn parse_detectors(
    root: &yaml_rust2::yaml::Hash,
) -> Result<Vec<PackDetector>, PackValidationError> {
    let items = require_yaml_vec(root, "detectors", "detectors")?;
    if items.len() > MAX_PACK_DETECTORS {
        return Err(PackValidationError::InvalidField {
            field: "detectors",
            detail: format!("detector count exceeds maximum {MAX_PACK_DETECTORS}"),
        });
    }
    let mut out = Vec::with_capacity(items.len());
    let mut seen = BTreeSet::new();
    for entry in items {
        let map = entry.as_hash().ok_or_else(|| PackValidationError::InvalidField {
            field: "detectors",
            detail: "detector entry must be a mapping".to_owned(),
        })?;
        let id = parse_rule_id_field(require_yaml_str(map, "id", "detectors.id")?, "detectors.id")?;
        if !seen.insert(id.clone()) {
            return Err(PackValidationError::DuplicateId {
                kind: "detector",
                id: id.as_str().to_owned(),
            });
        }
        let stratum_str = require_yaml_str(map, "stratum", "detectors.stratum")?;
        let stratum =
            WorkStratum::parse(stratum_str).map_err(|_| PackValidationError::InvalidField {
                field: "detectors.stratum",
                detail: format!("unknown WorkStratum `{stratum_str}`; expected L4, L3, L2, or L1"),
            })?;
        let tier_str = require_yaml_str(map, "tier", "detectors.tier")?;
        let tier =
            DetectorTier::parse(tier_str).map_err(|_| PackValidationError::InvalidField {
                field: "detectors.tier",
                detail: format!("invalid detector tier `{tier_str}`"),
            })?;
        let command = parse_summary_field(
            require_yaml_str(map, "command", "detectors.command")?,
            "detectors.command",
        )?;
        let autofix_command = match yaml_hash_get(map, "autofix_command") {
            Some(val) => {
                let raw = val.as_str().ok_or_else(|| PackValidationError::InvalidField {
                    field: "detectors.autofix_command",
                    detail: "expected string value".to_owned(),
                })?;
                Some(parse_summary_field(raw, "detectors.autofix_command")?)
            }
            None => None,
        };
        let exit_str = require_yaml_str(map, "exit_semantics", "detectors.exit_semantics")?;
        let exit_semantics =
            ExitSemantics::parse(exit_str).map_err(|_| PackValidationError::InvalidField {
                field: "detectors.exit_semantics",
                detail: format!("invalid exit_semantics `{exit_str}`"),
            })?;
        out.push(PackDetector { id, stratum, tier, command, autofix_command, exit_semantics });
    }
    Ok(out)
}

fn parse_cross_review_reviewers(
    map: &yaml_rust2::yaml::Hash,
) -> Result<Vec<CrossReviewReviewer>, PackValidationError> {
    let Some(raw_reviewers) = yaml_hash_get(map, "reviewers") else {
        return Ok(Vec::new());
    };
    let items = raw_reviewers.as_vec().ok_or_else(|| PackValidationError::InvalidField {
        field: "cross_review.reviewers",
        detail: "expected YAML sequence".to_owned(),
    })?;
    if items.len() > MAX_PACK_REVIEWERS {
        return Err(PackValidationError::InvalidField {
            field: "cross_review.reviewers",
            detail: format!("reviewer count exceeds maximum {MAX_PACK_REVIEWERS}"),
        });
    }
    let mut reviewers = Vec::with_capacity(items.len());
    let mut seen = BTreeSet::new();
    for item in items {
        let rmap = item.as_hash().ok_or_else(|| PackValidationError::InvalidField {
            field: "cross_review.reviewers",
            detail: "reviewer entry must be a mapping".to_owned(),
        })?;
        let id = parse_rule_id_field(
            require_yaml_str(rmap, "id", "cross_review.reviewers.id")?,
            "cross_review.reviewers.id",
        )?;
        if !seen.insert(id.clone()) {
            return Err(PackValidationError::DuplicateId {
                kind: "reviewer",
                id: id.as_str().to_owned(),
            });
        }
        let raw_strata =
            require_yaml_vec(rmap, "target_strata", "cross_review.reviewers.target_strata")?;
        if raw_strata.is_empty() {
            return Err(PackValidationError::InvalidField {
                field: "cross_review.reviewers.target_strata",
                detail: "must declare at least one target WorkStratum".to_owned(),
            });
        }
        let mut target_strata = Vec::with_capacity(raw_strata.len());
        for s in raw_strata {
            let s_str = s.as_str().ok_or_else(|| PackValidationError::InvalidField {
                field: "cross_review.reviewers.target_strata",
                detail: "stratum must be a string".to_owned(),
            })?;
            let parsed =
                WorkStratum::parse(s_str).map_err(|_| PackValidationError::InvalidField {
                    field: "cross_review.reviewers.target_strata",
                    detail: format!("unknown WorkStratum `{s_str}`"),
                })?;
            target_strata.push(parsed);
        }
        let raw_focus = require_yaml_vec(rmap, "focus", "cross_review.reviewers.focus")?;
        let mut focus = Vec::with_capacity(raw_focus.len());
        for f in raw_focus {
            let f_str = f.as_str().ok_or_else(|| PackValidationError::InvalidField {
                field: "cross_review.reviewers.focus",
                detail: "focus entry must be a string".to_owned(),
            })?;
            focus.push(parse_rule_id_field(f_str, "cross_review.reviewers.focus")?);
        }
        let triage_route = match yaml_hash_get(rmap, "triage_route") {
            Some(val) => {
                let raw = val.as_str().ok_or_else(|| PackValidationError::InvalidField {
                    field: "cross_review.reviewers.triage_route",
                    detail: "expected string value".to_owned(),
                })?;
                Some(parse_summary_field(raw, "cross_review.reviewers.triage_route")?)
            }
            None => None,
        };
        reviewers.push(CrossReviewReviewer { id, target_strata, focus, triage_route });
    }
    Ok(reviewers)
}

fn parse_cross_review(
    root: &yaml_rust2::yaml::Hash,
) -> Result<CrossReviewProfile, PackValidationError> {
    let map = require_yaml_hash(root, "cross_review", "cross_review")?;
    let mode_str = require_yaml_str(map, "mode", "cross_review.mode")?;
    let mode = ReviewMode::parse(mode_str).map_err(|_| PackValidationError::InvalidField {
        field: "cross_review.mode",
        detail: format!("unsupported mode `{mode_str}`; expected `read-only`"),
    })?;
    let isolation_str = require_yaml_str(map, "isolation", "cross_review.isolation")?;
    let isolation =
        ReviewIsolation::parse(isolation_str).map_err(|_| PackValidationError::InvalidField {
            field: "cross_review.isolation",
            detail: format!(
                "unsupported isolation `{isolation_str}`; expected `revision-pinned-range`"
            ),
        })?;
    let raw_disallowed =
        require_yaml_vec(map, "disallowed_actions", "cross_review.disallowed_actions")?;
    let mut disallowed_actions = Vec::with_capacity(raw_disallowed.len());
    for entry in raw_disallowed {
        let raw = entry.as_str().ok_or_else(|| PackValidationError::InvalidField {
            field: "cross_review.disallowed_actions",
            detail: "disallowed action must be a string".to_owned(),
        })?;
        disallowed_actions.push(parse_rule_id_field(raw, "cross_review.disallowed_actions")?);
    }
    if !disallowed_actions.iter().any(|action| action.as_str() == "edit-files") {
        return Err(PackValidationError::InvalidField {
            field: "cross_review.disallowed_actions",
            detail: "must include `edit-files`".to_owned(),
        });
    }
    let reviewers = parse_cross_review_reviewers(map)?;
    Ok(CrossReviewProfile { mode, isolation, disallowed_actions, reviewers })
}

/// Parse and validate a `babl-f.pack.yaml` manifest string fail-closed.
///
/// Rejects malformed YAML, multi-document files, unknown top-level keys,
/// unsupported `schema_version`, invalid `pack_id` or `version`, unknown
/// [`WorkStratum`] keys, traversal/absolute rubric paths, duplicate IDs, and
/// non-read-only `cross_review` profiles.
///
/// # Errors
///
/// Returns [`PackValidationError`] on any schema or domain violation.
pub fn parse_pack_manifest(raw: &str) -> Result<PackManifest, PackValidationError> {
    if raw.len() > MAX_PACK_MANIFEST_BYTES {
        return Err(PackValidationError::InvalidYaml(format!(
            "manifest exceeds maximum size of {MAX_PACK_MANIFEST_BYTES} bytes"
        )));
    }
    let docs = YamlLoader::load_from_str(raw)
        .map_err(|err| PackValidationError::InvalidYaml(err.to_string()))?;
    if docs.len() != 1 {
        return Err(PackValidationError::InvalidYaml(format!(
            "expected exactly 1 YAML document, found {}",
            docs.len()
        )));
    }
    let root = docs[0].as_hash().ok_or_else(|| {
        PackValidationError::InvalidYaml("root YAML node must be a mapping".to_owned())
    })?;

    for key in root.keys() {
        let key_str = key.as_str().ok_or_else(|| {
            PackValidationError::InvalidYaml("top-level YAML keys must be strings".to_owned())
        })?;
        if !ALLOWED_TOP_LEVEL_KEYS.contains(&key_str) {
            return Err(PackValidationError::InvalidField {
                field: "manifest",
                detail: format!("unknown top-level key `{key_str}`"),
            });
        }
    }

    if let Some(principles) = yaml_hash_get(root, "principles")
        && principles.as_hash().is_none()
    {
        return Err(PackValidationError::InvalidField {
            field: "principles",
            detail: "expected YAML mapping".to_owned(),
        });
    }
    if let Some(amplifiers) = yaml_hash_get(root, "exploration_amplifiers")
        && amplifiers.as_vec().is_none()
    {
        return Err(PackValidationError::InvalidField {
            field: "exploration_amplifiers",
            detail: "expected YAML sequence".to_owned(),
        });
    }

    let schema_version = parse_schema_version(root)?;
    let pack_id =
        PackId::try_new(require_yaml_str(root, "pack_id", "pack_id")?.to_owned()).map_err(
            |err| PackValidationError::InvalidField { field: "pack_id", detail: err.to_string() },
        )?;
    let pack_version =
        PackVersion::try_new(require_yaml_str(root, "version", "version")?.to_owned()).map_err(
            |err| PackValidationError::InvalidField { field: "version", detail: err.to_string() },
        )?;
    let authority_order = parse_authority_order(root)?;
    let hard_constraints = parse_hard_constraints(root)?;
    let stratified_rubrics = parse_stratified_rubrics(root)?;
    let detectors = parse_detectors(root)?;
    let cross_review = parse_cross_review(root)?;

    Ok(PackManifest {
        schema_version,
        pack_id,
        pack_version,
        authority_order,
        hard_constraints,
        stratified_rubrics,
        detectors,
        cross_review,
    })
}

fn review_err(err: impl fmt::Display) -> RunnerError {
    RunnerError::InvalidConfig { field: "review", detail: err.to_string() }
}

/// Read a bounded UTF-8 text payload from `reader`, failing closed above `max_bytes`.
///
/// # Errors
///
/// Returns [`RunnerError`] on read failure, size overflow, or invalid UTF-8.
pub fn read_bounded_utf8_reader(
    reader: &mut dyn std::io::Read,
    max_bytes: usize,
    label: &str,
) -> Result<String, RunnerError> {
    let mut buf = Vec::new();
    let limit = (max_bytes as u64).saturating_add(1);
    reader.take(limit).read_to_end(&mut buf).map_err(|err| RunnerError::Io {
        operation: "read review input file",
        detail: format!("{label}: {err}"),
    })?;
    if buf.len() > max_bytes {
        return Err(RunnerError::InvalidConfig {
            field: "pack",
            detail: format!("file `{label}` exceeds maximum size of {max_bytes} bytes"),
        });
    }
    String::from_utf8(buf).map_err(|err| RunnerError::InvalidConfig {
        field: "pack",
        detail: format!("file `{label}` is not valid UTF-8: {err}"),
    })
}

/// Open and read a bounded UTF-8 regular file at `path`.
///
/// # Errors
///
/// Returns [`RunnerError`] if `path` is missing, non-regular, oversized, or invalid UTF-8.
pub fn read_bounded_utf8_file(path: &Path, max_bytes: usize) -> Result<String, RunnerError> {
    let mut file = open_readonly_regular_file(path).map_err(|err| RunnerError::Io {
        operation: "open review input file",
        detail: format!("{}: {err:?}", path.display()),
    })?;
    read_bounded_utf8_reader(&mut file, max_bytes, &path.display().to_string())
}

/// Resolve a `--pack <PATH>` argument into `(pack_root, manifest_file)`.
///
/// Accepts either a directory containing `babl-f.pack.yaml` or a direct path
/// to a manifest file.
///
/// # Errors
///
/// Returns [`RunnerError`] if the path does not exist or cannot be resolved.
pub fn resolve_pack_paths(pack_path: &Path) -> Result<(PathBuf, PathBuf), RunnerError> {
    let meta = fs::metadata(pack_path).map_err(|err| RunnerError::Io {
        operation: "inspect pack path",
        detail: format!("{}: {err}", pack_path.display()),
    })?;
    if meta.is_dir() {
        let manifest_file = pack_path.join(PACK_MANIFEST_FILE_NAME);
        Ok((pack_path.to_path_buf(), manifest_file))
    } else {
        let pack_root = pack_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf();
        Ok((pack_root, pack_path.to_path_buf()))
    }
}

/// Load ONLY the active [`WorkStratum`]'s rubric files from `pack_root` while
/// verifying canonical containment under `pack_root` (blocking symlink escapes)
/// and skipping every unrelated [`WorkStratum`] without reading its files.
///
/// # Errors
///
/// Returns [`PackValidationError`] when `active_stratum` is missing from
/// `manifest.stratified_rubrics`, any active rubric file is missing/non-regular,
/// or a symlink resolves outside `pack_root`.
pub fn load_active_stratum_rubrics(
    pack_root: &Path,
    manifest: &PackManifest,
    active_stratum: WorkStratum,
) -> Result<ActiveStratumContext, PackValidationError> {
    let active_rubric = manifest
        .stratified_rubrics
        .get(&active_stratum)
        .ok_or(PackValidationError::MissingField("stratified_rubrics.<active_stratum>"))?;
    let canonical_root =
        fs::canonicalize(pack_root).map_err(|err| PackValidationError::InvalidField {
            field: "pack",
            detail: format!("failed to canonicalize pack root: {err}"),
        })?;

    let mut loaded_rubrics = Vec::with_capacity(active_rubric.files.len());
    for file_ref in &active_rubric.files {
        let candidate = canonical_root.join(&file_ref.rel_path);
        let canonical_file = fs::canonicalize(&candidate).map_err(|_| {
            PackValidationError::MissingRubricFile { path: file_ref.rel_path.clone() }
        })?;
        if !canonical_file.starts_with(&canonical_root) {
            return Err(PackValidationError::RubricPathEscape { path: file_ref.rel_path.clone() });
        }
        let content =
            read_bounded_utf8_file(&canonical_file, MAX_RUBRIC_FILE_BYTES).map_err(|_| {
                PackValidationError::MissingRubricFile { path: file_ref.rel_path.clone() }
            })?;
        loaded_rubrics.push(LoadedRubric { reference: file_ref.display_ref(), content });
    }

    let skipped_strata: Vec<WorkStratum> = manifest
        .stratified_rubrics
        .keys()
        .copied()
        .filter(|&stratum| stratum != active_stratum)
        .collect();

    Ok(ActiveStratumContext { stratum: active_stratum, loaded_rubrics, skipped_strata })
}

fn parse_flexible_stratum(raw: &str) -> Option<WorkStratum> {
    let trimmed = raw.trim().trim_matches('`').trim_end_matches('.').trim();
    let token = trimmed.split_ascii_whitespace().next()?;
    WorkStratum::parse(token.trim_matches('`')).ok()
}

/// Normalize arbitrary text into a lowercase ASCII rule-ID slug bounded to `max_len`.
#[must_use]
pub fn slugify_rule_component(raw: &str, max_len: usize) -> String {
    let mut slug = String::new();
    let mut prev_dash = true;
    for ch in raw.chars() {
        if slug.len() >= max_len {
            break;
        }
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash {
            slug.push('-');
            prev_dash = true;
        }
    }
    while slug.ends_with('-') {
        let _ = slug.pop();
    }
    if slug.is_empty() {
        slug.push_str("rule");
    }
    slug
}

fn normalize_subject_token(raw: &str) -> Option<String> {
    let cleaned = raw
        .trim()
        .trim_start_matches("cargo ")
        .trim_start_matches('.')
        .trim_end_matches("()")
        .trim_matches('`');
    let first = cleaned
        .split_once(|c: char| c.is_ascii_whitespace() || c == '(')
        .map_or(cleaned, |(head, _)| head);
    let lower = first.to_ascii_lowercase();
    if lower.len() >= 2
        && lower.len() <= 64
        && lower
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_'))
    {
        Some(lower)
    } else {
        None
    }
}

fn classify_clause_polarity(clause_lower: &str) -> Option<StancePolarity> {
    const FORBID_WORDS: &[&str] = &[
        "avoid",
        "ban",
        "banned",
        "bans",
        "disallow",
        "disallowed",
        "forbid",
        "forbidden",
        "forbids",
        "never",
        "no",
        "prohibit",
        "prohibits",
        "retire",
        "retired",
    ];
    const REQUIRE_WORDS: &[&str] = &[
        "adopt",
        "always",
        "enable",
        "enforce",
        "enforces",
        "prefer",
        "prefers",
        "recommend",
        "recommends",
        "require",
        "required",
        "requires",
        "use",
        "uses",
    ];
    let mut has_forbid = false;
    let mut has_require = false;
    for word in clause_lower.split(|c: char| !c.is_ascii_alphabetic()) {
        if FORBID_WORDS.contains(&word) {
            has_forbid = true;
        }
        if REQUIRE_WORDS.contains(&word) {
            has_require = true;
        }
    }
    match (has_require, has_forbid) {
        (true, false) => Some(StancePolarity::Requires),
        (false, true) => Some(StancePolarity::Forbids),
        _ => None,
    }
}

fn extract_backtick_spans(text: &str) -> Vec<&str> {
    let mut spans = Vec::new();
    let mut rest = text;
    while let Some((_, after_open)) = rest.split_once('`') {
        let Some((span, after_close)) = after_open.split_once('`') else {
            break;
        };
        spans.push(span);
        rest = after_close;
    }
    spans
}

/// Extract normalized [`PolicyStance`] entries from preference or rubric prose.
#[must_use]
pub fn extract_policy_stances(text: &str) -> Vec<PolicyStance> {
    let mut stances = Vec::new();
    for clause in text.split(['.', ';', ',', '(', ')', '\n']) {
        let lower = clause.to_ascii_lowercase();
        let Some(polarity) = classify_clause_polarity(&lower) else {
            continue;
        };
        for span in extract_backtick_spans(clause) {
            if let Some(subject) = normalize_subject_token(span) {
                let candidate = PolicyStance { polarity, subject };
                if !stances.contains(&candidate) {
                    stances.push(candidate);
                }
            }
        }
    }
    stances
}

/// Extract required tool [`PolicyStance`] entries from a pack detector command string.
#[must_use]
pub fn extract_detector_command_stances(command: &str) -> Vec<PolicyStance> {
    let mut stances = Vec::new();
    for part in command.split("&&") {
        let mut tokens = part.split_ascii_whitespace();
        let Some(first) = tokens.next() else {
            continue;
        };
        let raw_subject = if first == "cargo" { tokens.next().unwrap_or(first) } else { first };
        if let Some(subject) = normalize_subject_token(raw_subject) {
            let stance = PolicyStance { polarity: StancePolarity::Requires, subject };
            if !stances.contains(&stance) {
                stances.push(stance);
            }
        }
    }
    stances
}

/// Parse residual local engineering preferences from `spec/PREFERENCES.md` Markdown.
///
/// Follows the repository's `## ` heading, top-level bullet, and `stratum`
/// metadata bullet format used by `cargo xtask preferences`, ignoring fenced code blocks.
///
/// # Errors
///
/// Returns [`RunnerError::InvalidConfig`] if a residual preference bullet lacks a
/// valid `stratum` metadata line.
pub fn parse_preferences_markdown(markdown: &str) -> Result<Vec<LocalPreference>, RunnerError> {
    parse_preferences_markdown_with(markdown, build_local_rule_id)
}

/// Parse residual preferences Markdown using an injectable rule-ID builder.
///
/// # Errors
///
/// Returns [`RunnerError::InvalidConfig`] when any bullet lacks a valid stratum
/// or `id_builder` rejects a derived rule slug.
pub fn parse_preferences_markdown_with(
    markdown: &str,
    id_builder: fn(&str) -> Result<RuleId, RunnerError>,
) -> Result<Vec<LocalPreference>, RunnerError> {
    let mut raw_entries: Vec<(usize, &str, Vec<&str>)> = Vec::new();
    let mut in_fence = false;
    let mut in_section = false;
    let mut current: Option<(usize, &str, Vec<&str>)> = None;

    for (idx, line) in markdown.lines().enumerate() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }
        if line.starts_with("## ") {
            if let Some(entry) = current.take() {
                raw_entries.push(entry);
            }
            in_section = true;
            continue;
        }
        if !in_section {
            continue;
        }
        if line.starts_with("- ") || line.starts_with("* ") {
            if let Some(entry) = current.take() {
                raw_entries.push(entry);
            }
            current = Some((idx + 1, line, Vec::new()));
        } else if let Some((_, _, ref mut rest)) = current {
            rest.push(line);
        }
    }
    if let Some(entry) = current.take() {
        raw_entries.push(entry);
    }

    let mut out = Vec::with_capacity(raw_entries.len());
    for (line_no, first, rest) in raw_entries {
        let body = first[2..].trim();
        let title = body
            .strip_prefix("**")
            .and_then(|tail| tail.split_once("**"))
            .map_or_else(|| body.to_owned(), |(t, _)| t.trim_end_matches(':').trim().to_owned());

        let mut stratum: Option<WorkStratum> = None;
        let mut prose_lines = vec![body];
        for line in rest {
            let trimmed = line.trim();
            if let Some(val) = trimmed.strip_prefix("- `stratum`:") {
                stratum = parse_flexible_stratum(val);
            } else if !trimmed.starts_with("- `origin_task`:")
                && !trimmed.starts_with("- `enforcement_owner`:")
                && !trimmed.starts_with("- `Revisit when:`")
                && !trimmed.is_empty()
            {
                prose_lines.push(trimmed);
            }
        }
        let stratum = stratum.ok_or_else(|| RunnerError::InvalidConfig {
            field: "preferences",
            detail: format!("preference `{title}` at line {line_no} lacks valid `- `stratum`:`"),
        })?;
        let slug = slugify_rule_component(&title, 100);
        let rule_id = id_builder(&slug)?;
        let prose = prose_lines.join(" ");
        let stances = extract_policy_stances(&prose);
        out.push(LocalPreference { rule_id, title, stratum, stances });
    }
    Ok(out)
}

/// Build a local preference [`RuleId`] (`local:<slug>`).
///
/// # Errors
///
/// Returns [`RunnerError::InvalidConfig`] when the resulting ID violates [`RuleId`] bounds.
pub fn build_local_rule_id(slug: &str) -> Result<RuleId, RunnerError> {
    RuleId::try_new(format!("local:{slug}"))
        .map_err(|err| RunnerError::InvalidConfig { field: "preferences", detail: err.to_string() })
}

/// One validated file change parsed from `git diff --name-status -z`.
///
/// Preserves the closed [`DiffFileStatus`] alongside the destination path and
/// (for [`DiffFileStatus::Renamed`] and [`DiffFileStatus::Copied`]) the source
/// path, enforcing that single-path statuses never carry `old_path` and
/// two-path statuses always carry a non-empty `old_path`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DiffFileChange {
    path: String,
    status: DiffFileStatus,
    old_path: Option<String>,
}

impl DiffFileChange {
    /// Construct a validated [`DiffFileChange`] enforcing status-path parity
    /// and non-empty paths.
    ///
    /// # Errors
    ///
    /// Returns [`RunnerError::InvalidConfig`] when `path` is empty, a two-path
    /// status (`Renamed` or `Copied`) omits or empties `old_path`, or a
    /// single-path status supplies `old_path`.
    pub fn try_new(
        status: DiffFileStatus,
        old_path: Option<String>,
        path: String,
    ) -> Result<Self, RunnerError> {
        if path.is_empty() {
            return Err(diff_parse_err(format!(
                "missing path for `{status}` in git diff --name-status -z"
            )));
        }
        let validated_old = match (status.has_source_path(), old_path) {
            (true, Some(src)) if !src.is_empty() => Some(src),
            (true, _) => {
                return Err(diff_parse_err(format!(
                    "missing source path for `{status}` in git diff --name-status -z"
                )));
            }
            (false, None) => None,
            (false, Some(_)) => {
                return Err(diff_parse_err(format!(
                    "unexpected source path for single-path status `{status}`"
                )));
            }
        };
        Ok(Self { path, status, old_path: validated_old })
    }

    /// Return the closed [`DiffFileStatus`] of this file change.
    #[inline]
    #[must_use]
    pub const fn status(&self) -> DiffFileStatus {
        self.status
    }

    /// Borrow the destination repository-relative path (or deleted path for [`DiffFileStatus::Deleted`]).
    #[inline]
    #[must_use]
    pub fn path(&self) -> &str {
        &self.path
    }

    /// Borrow the source repository-relative path for [`DiffFileStatus::Renamed`]
    /// and [`DiffFileStatus::Copied`], or `None` for single-path statuses.
    #[inline]
    #[must_use]
    pub fn old_path(&self) -> Option<&str> {
        self.old_path.as_deref()
    }

    /// Borrow the source path when this change also alters or removes it
    /// ([`DiffFileStatus::Renamed`]), or `None` otherwise.
    #[inline]
    #[must_use]
    pub fn affected_old_path(&self) -> Option<&str> {
        if self.status.source_path_is_affected() { self.old_path.as_deref() } else { None }
    }

    /// Return `true` iff any path affected by this change satisfies `predicate`.
    ///
    /// Evaluates the destination path for every status (including `Deleted`),
    /// and also evaluates the source path for [`DiffFileStatus::Renamed`].
    #[must_use]
    pub fn any_affected_path(&self, mut predicate: impl FnMut(&str) -> bool) -> bool {
        predicate(&self.path) || self.affected_old_path().is_some_and(predicate)
    }
}

/// Bounded affected workspace crates paired with exact omitted crate count.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoundedAffectedCrates {
    /// Up to [`MAX_AFFECTED_CRATES`] deterministically sorted unique crate names.
    pub crates: AffectedCrates,
    /// Number of additional distinct crates omitted beyond [`MAX_AFFECTED_CRATES`].
    pub omitted: usize,
}

/// Bounded linked requirement tags paired with exact omitted tag count.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoundedLinkedTags {
    /// Up to [`MAX_LINKED_TAGS`] deterministically sorted unique requirement tags.
    pub tags: LinkedTags,
    /// Number of additional distinct tags omitted beyond [`MAX_LINKED_TAGS`].
    pub omitted: usize,
}

/// Read-only inspection snapshot of a pinned `BASE..HEAD` Git revision range.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitRangeInspection {
    /// Resolved commit OID of `BASE` in the revision range.
    pub base_commit_oid: GitOid,
    /// Resolved commit OID of `HEAD` in the revision range.
    pub head_commit_oid: GitOid,
    /// Sorted file changes with preserved Git diff status across the range.
    pub changed_files: Vec<DiffFileChange>,
    /// Added `(file, line)` pairs extracted from unified diff hunks.
    pub added_lines: Vec<(String, String)>,
    /// Derived bounded affected workspace crates (up to `MAX_AFFECTED_CRATES`).
    pub affected_crates: AffectedCrates,
    /// Number of distinct affected crates omitted beyond `MAX_AFFECTED_CRATES`.
    pub omitted_affected_crates: usize,
    /// Derived bounded range-wide linked requirement tags (up to `MAX_LINKED_TAGS`).
    pub linked_tags: LinkedTags,
    /// Number of distinct range-wide linked tags omitted beyond `MAX_LINKED_TAGS`.
    pub omitted_linked_tags: usize,
}

fn format_git_inspection_process_error(err: &ProcessError) -> String {
    let raw = err.to_string();
    let limit_marker = format!("exceeded {MAX_PROCESS_OUTPUT_BYTES} byte limit");
    if raw.contains(&limit_marker) {
        format!(
            "{raw}; git diff output exceeded the 4 MiB cap — split the commit range and review smaller `--rev BASE..HEAD` ranges"
        )
    } else {
        raw
    }
}

/// Execute a read-only Git command with an explicit executable name via `runner`.
fn run_readonly_git_with_program_and_interrupt(
    runner: &mut dyn ProcessRunner,
    program_name: &str,
    args: CommandArgs,
    interrupt: Option<&AtomicBool>,
) -> Result<String, RunnerError> {
    let program = ProgramName::try_new(program_name)
        .map_err(|err| RunnerError::InvalidConfig { field: "rev", detail: err.to_string() })?;
    let spec = CommandSpec { program, args, stdin: CommandStdin::default(), working_dir: None };
    let output = if let Some(flag) = interrupt {
        runner
            .run_cancellable(&spec, flag)
            .map_err(|err| RunnerError::Io {
                operation: "run read-only git inspection",
                detail: format_git_inspection_process_error(&err),
            })?
            .filter(|_| !flag.load(Ordering::Acquire))
            .ok_or(RunnerError::Interrupted)?
    } else {
        runner.run(&spec).map_err(|err| RunnerError::Io {
            operation: "run read-only git inspection",
            detail: format_git_inspection_process_error(&err),
        })?
    };
    if !output.exit.is_success() {
        return Err(RunnerError::InvalidConfig {
            field: "rev",
            detail: format!(
                "read-only git inspection failed ({}): {}",
                output.exit,
                output.stderr.trim()
            ),
        });
    }
    Ok(output.stdout)
}

///
/// # Errors
///
/// Returns [`RunnerError`] if `program_name` is invalid, process execution fails,
/// or Git exits non-zero.
pub fn run_readonly_git_with_program(
    runner: &mut dyn ProcessRunner,
    program_name: &str,
    args: CommandArgs,
) -> Result<String, RunnerError> {
    run_readonly_git_with_program_and_interrupt(runner, program_name, args, None)
}

fn run_readonly_git(
    runner: &mut dyn ProcessRunner,
    args: CommandArgs,
    interrupt: Option<&AtomicBool>,
) -> Result<String, RunnerError> {
    run_readonly_git_with_program_and_interrupt(runner, "git", args, interrupt)
}

fn crate_name_for_path(path: &str) -> Option<CrateName> {
    let candidate = if let Some(rest) = path.strip_prefix("crates/") {
        rest.split('/').next()
    } else if path.starts_with("apps/symbiote/") {
        Some("symbiote")
    } else if path.starts_with("xtask/") {
        Some("xtask")
    } else {
        None
    };
    candidate.and_then(|raw_name| CrateName::try_new(raw_name.to_owned()).ok())
}

/// Derive bounded affected workspace crates from changed repository entries.
///
/// Includes the destination path for every status (including deleted source
/// files) and also includes the source path for [`DiffFileStatus::Renamed`].
///
/// Keeps up to [`MAX_AFFECTED_CRATES`] deterministically sorted unique crate
/// names and records how many additional distinct crates were omitted without
/// aborting the review.
#[must_use]
pub fn derive_affected_crates(changed_files: &[DiffFileChange]) -> BoundedAffectedCrates {
    let mut names = BTreeSet::new();
    for change in changed_files {
        if let Some(crate_name) = crate_name_for_path(change.path()) {
            let _ = names.insert(crate_name);
        }
        if let Some(old_path) = change.affected_old_path()
            && let Some(crate_name) = crate_name_for_path(old_path)
        {
            let _ = names.insert(crate_name);
        }
    }
    let counts = CappedCount::compute(names.len(), MAX_AFFECTED_CRATES);
    let list: Vec<CrateName> = names.into_iter().take(counts.kept).collect();
    let crates = AffectedCrates::try_new(list).unwrap_or_default();
    BoundedAffectedCrates { crates, omitted: counts.omitted }
}

fn collect_tags_from_line(line: &str, tags: &mut BTreeSet<RequirementTag>) {
    for token in line.split(|c: char| !c.is_ascii_alphanumeric() && !matches!(c, '@' | '-')) {
        if token.starts_with('@')
            && let Ok(tag) = RequirementTag::parse(token)
        {
            let _ = tags.insert(tag);
        }
    }
}

fn cap_linked_tags(tags: BTreeSet<RequirementTag>) -> BoundedLinkedTags {
    let counts = CappedCount::compute(tags.len(), MAX_LINKED_TAGS);
    let list: Vec<RequirementTag> = tags.into_iter().take(counts.kept).collect();
    let bounded = LinkedTags::try_new(list).unwrap_or_default();
    BoundedLinkedTags { tags: bounded, omitted: counts.omitted }
}

/// Extract bounded linked `@TAG` requirement identifiers across added diff lines.
///
/// Keeps up to [`MAX_LINKED_TAGS`] deterministically sorted unique requirement
/// tags and records how many additional distinct tags were omitted without
/// aborting the review.
#[must_use]
pub fn extract_linked_tags(added_lines: &[(String, String)]) -> BoundedLinkedTags {
    let mut tags = BTreeSet::new();
    for (_, line) in added_lines {
        collect_tags_from_line(line, &mut tags);
    }
    cap_linked_tags(tags)
}

/// Extract bounded linked `@TAG` requirement identifiers strictly from added
/// diff lines belonging to `target_file`.
///
/// Keeps up to [`MAX_LINKED_TAGS`] deterministically sorted unique requirement
/// tags for `target_file` and records any per-file omissions without aborting.
#[must_use]
pub fn extract_linked_tags_for_file(
    added_lines: &[(String, String)],
    target_file: &str,
) -> BoundedLinkedTags {
    let mut tags = BTreeSet::new();
    for (file, line) in added_lines {
        if file == target_file {
            collect_tags_from_line(line, &mut tags);
        }
    }
    cap_linked_tags(tags)
}

/// Parsed file coverage and added lines extracted from a unified `git diff` patch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedDiffPatch {
    /// Sorted unique repository-relative destination paths accounted for in patch headers.
    pub seen_files: BTreeSet<String>,
    /// Added `(file, line)` pairs extracted strictly from `@@` hunk bodies.
    pub added_lines: Vec<(String, String)>,
}

fn diff_parse_err(detail: impl Into<String>) -> RunnerError {
    RunnerError::InvalidConfig { field: "rev", detail: detail.into() }
}

fn unquote_git_path(raw: &str) -> Result<String, RunnerError> {
    let Some(without_open) = raw.strip_prefix('"') else {
        return Ok(raw.to_owned());
    };
    let Some(inner) = without_open.strip_suffix('"') else {
        return Err(diff_parse_err(format!("unterminated git-quoted path `{raw}`")));
    };
    let bytes = inner.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut idx = 0usize;
    while idx < bytes.len() {
        let byte = bytes[idx];
        if byte == b'"' {
            return Err(diff_parse_err(format!("unescaped quote inside git-quoted path `{raw}`")));
        }
        if byte != b'\\' {
            out.push(byte);
            idx += 1;
            continue;
        }
        idx += 1;
        let Some(&esc) = bytes.get(idx) else {
            return Err(diff_parse_err(format!("trailing escape in git-quoted path `{raw}`")));
        };
        match esc {
            b'\\' => {
                out.push(b'\\');
                idx += 1;
            }
            b'"' => {
                out.push(b'"');
                idx += 1;
            }
            b'a' => {
                out.push(0x07);
                idx += 1;
            }
            b'b' => {
                out.push(0x08);
                idx += 1;
            }
            b'f' => {
                out.push(0x0C);
                idx += 1;
            }
            b'n' => {
                out.push(b'\n');
                idx += 1;
            }
            b'r' => {
                out.push(b'\r');
                idx += 1;
            }
            b't' => {
                out.push(b'\t');
                idx += 1;
            }
            b'v' => {
                out.push(0x0B);
                idx += 1;
            }
            b'0'..=b'3' => {
                let d1 =
                    bytes.get(idx + 1).copied().filter(|b| matches!(b, b'0'..=b'7')).ok_or_else(
                        || {
                            diff_parse_err(format!(
                                "incomplete octal escape in git-quoted path `{raw}`"
                            ))
                        },
                    )?;
                let d2 =
                    bytes.get(idx + 2).copied().filter(|b| matches!(b, b'0'..=b'7')).ok_or_else(
                        || {
                            diff_parse_err(format!(
                                "incomplete octal escape in git-quoted path `{raw}`"
                            ))
                        },
                    )?;
                let decoded = ((esc - b'0') << 6) | ((d1 - b'0') << 3) | (d2 - b'0');
                out.push(decoded);
                idx += 3;
            }
            _ => {
                return Err(diff_parse_err(format!(
                    "unsupported escape sequence in git-quoted path `{raw}`"
                )));
            }
        }
    }
    String::from_utf8(out)
        .map_err(|err| diff_parse_err(format!("git-quoted path `{raw}` is not valid UTF-8: {err}")))
}

fn parse_prefixed_git_path(raw: &str, prefix: &str) -> Result<String, RunnerError> {
    let decoded = unquote_git_path(raw)?;
    let Some(rel) = decoded.strip_prefix(prefix) else {
        return Err(diff_parse_err(format!(
            "expected git diff path with `{prefix}` prefix, got `{raw}`"
        )));
    };
    if rel.is_empty() {
        return Err(diff_parse_err(format!("empty git diff path after `{prefix}` in `{raw}`")));
    }
    Ok(rel.to_owned())
}

fn find_closing_git_quote(raw: &str) -> Option<usize> {
    let bytes = raw.as_bytes();
    let mut idx = 1usize;
    while idx < bytes.len() {
        match bytes[idx] {
            b'\\' => idx += 2,
            b'"' => return Some(idx),
            _ => idx += 1,
        }
    }
    None
}

struct DiffBlockPathState {
    phase: DiffBlockPathPhase,
    payload: String,
}

impl DiffBlockPathState {
    const fn resolved() -> Self {
        Self { phase: DiffBlockPathPhase::Resolved, payload: String::new() }
    }

    const fn fallback(path: String) -> Self {
        Self { phase: DiffBlockPathPhase::PendingFallback, payload: path }
    }

    const fn ambiguous(header_rest: String) -> Self {
        Self { phase: DiffBlockPathPhase::PendingAmbiguous, payload: header_rest }
    }

    fn mark_resolved(&mut self) {
        self.phase = self.phase.step(DiffBlockPathEvent::AuthoritativePath);
        self.payload.clear();
    }

    fn note_dev_null(&mut self) {
        self.phase = self.phase.step(DiffBlockPathEvent::DevNullPlus);
    }

    fn finalize(&mut self, seen_files: &mut BTreeSet<String>) -> Result<(), RunnerError> {
        let action = self.phase.close();
        self.phase = DiffBlockPathPhase::Resolved;
        let payload = core::mem::take(&mut self.payload);
        match action {
            DiffBlockCloseAction::AlreadyResolved => Ok(()),
            DiffBlockCloseAction::RecordFallback => {
                let _ = seen_files.insert(payload);
                Ok(())
            }
            DiffBlockCloseAction::FailUnresolvedAmbiguous => Err(diff_parse_err(format!(
                "ambiguous unquoted `diff --git {payload}` header without authoritative `rename to`, `copy to`, or `+++ b/` path"
            ))),
        }
    }
}

fn parse_diff_git_header(rest: &str) -> Result<DiffBlockPathState, RunnerError> {
    if rest.starts_with('"') {
        let end_a = find_closing_git_quote(rest).ok_or_else(|| {
            diff_parse_err(format!("unterminated quoted source path in `diff --git {rest}`"))
        })?;
        let raw_a = &rest[..=end_a];
        let after_a = rest[end_a + 1..].strip_prefix(' ').ok_or_else(|| {
            diff_parse_err(format!("missing space separator in `diff --git {rest}`"))
        })?;
        drop(parse_prefixed_git_path(raw_a, "a/")?);
        return parse_prefixed_git_path(after_a, "b/").map(DiffBlockPathState::fallback);
    }
    if let Some(quote_idx) = rest.find('"') {
        let raw_a = rest[..quote_idx].strip_suffix(' ').ok_or_else(|| {
            diff_parse_err(format!("malformed destination quote in `diff --git {rest}`"))
        })?;
        drop(parse_prefixed_git_path(raw_a, "a/")?);
        return parse_prefixed_git_path(&rest[quote_idx..], "b/").map(DiffBlockPathState::fallback);
    }
    if rest.len() >= 7 && !rest.len().is_multiple_of(2) {
        let mid = rest.len() / 2;
        if rest.as_bytes()[mid] == b' '
            && let (Some(a_rel), Some(b_rel)) =
                (rest[..mid].strip_prefix("a/"), rest[mid + 1..].strip_prefix("b/"))
            && a_rel == b_rel
        {
            return Ok(DiffBlockPathState::fallback(b_rel.to_owned()));
        }
    }
    let after_a = rest
        .strip_prefix("a/")
        .ok_or_else(|| diff_parse_err(format!("missing `a/` prefix in `diff --git {rest}`")))?;
    match find_unquoted_diff_git_split(after_a.as_bytes()) {
        UnquotedDiffGitSplit::Unique { sep_idx } => {
            Ok(DiffBlockPathState::fallback(after_a[sep_idx + 3..].to_owned()))
        }
        UnquotedDiffGitSplit::Ambiguous => Ok(DiffBlockPathState::ambiguous(rest.to_owned())),
        UnquotedDiffGitSplit::NoValidSplit => {
            Err(diff_parse_err(format!("missing non-empty ` b/` separator in `diff --git {rest}`")))
        }
    }
}

fn parse_ascii_usize(raw: &str, label: &str) -> Result<usize, RunnerError> {
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return Err(diff_parse_err(format!("invalid {label} `{raw}` in unified diff hunk header")));
    }
    raw.parse::<usize>()
        .map_err(|err| diff_parse_err(format!("overflow in {label} `{raw}`: {err}")))
}

fn parse_hunk_span(spec: &str, prefix: char) -> Result<usize, RunnerError> {
    let Some(rest) = spec.strip_prefix(prefix) else {
        return Err(diff_parse_err(format!(
            "expected `{prefix}` span in unified diff hunk header, got `{spec}`"
        )));
    };
    if let Some((start, count)) = rest.split_once(',') {
        let _ = parse_ascii_usize(start, "hunk start")?;
        parse_ascii_usize(count, "hunk count")
    } else {
        let _ = parse_ascii_usize(rest, "hunk start")?;
        Ok(1)
    }
}

fn parse_hunk_header_body(after_open: &str, line: &str) -> Result<HunkRemaining, RunnerError> {
    let Some((range_spec, _context)) = after_open.split_once(" @@") else {
        return Err(diff_parse_err(format!("unclosed unified diff hunk header `{line}`")));
    };
    let Some((old_spec, new_spec)) = range_spec.split_once(' ') else {
        return Err(diff_parse_err(format!("incomplete unified diff hunk range `{line}`")));
    };
    let old_remaining = parse_hunk_span(old_spec, '-')?;
    let new_remaining = parse_hunk_span(new_spec, '+')?;
    Ok(HunkRemaining { old_remaining, new_remaining })
}

fn parse_diff_status_token(raw: &str) -> Option<DiffFileStatus> {
    let (head, rest) = raw.split_at_checked(1)?;
    let status = DiffFileStatus::parse(head).ok()?;
    if status.has_source_path() {
        (!rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit())).then_some(status)
    } else if status == DiffFileStatus::Modified {
        rest.bytes().all(|b| b.is_ascii_digit()).then_some(status)
    } else {
        rest.is_empty().then_some(status)
    }
}

/// Parse sorted unique status-preserving file changes from `git diff --name-status -z` stdout.
///
/// # Errors
///
/// Returns [`RunnerError::InvalidConfig`] if `stdout` is non-empty without a
/// trailing NUL terminator, contains an unrecognized Git status token, or omits
/// a required path field.
pub fn parse_diff_name_status(stdout: &str) -> Result<Vec<DiffFileChange>, RunnerError> {
    if stdout.is_empty() {
        return Ok(Vec::new());
    }
    let Some(body) = stdout.strip_suffix('\0') else {
        return Err(diff_parse_err("git diff --name-status -z output must be NUL-terminated"));
    };
    let mut changes = BTreeSet::new();
    let mut tokens = body.split('\0');
    while let Some(raw_status) = tokens.next() {
        let Some(status) = parse_diff_status_token(raw_status) else {
            return Err(diff_parse_err(format!(
                "unexpected status `{raw_status}` in git diff --name-status -z output"
            )));
        };
        let old_path = if status.has_source_path() {
            let src = tokens.next().ok_or_else(|| {
                diff_parse_err(format!(
                    "missing source path for `{raw_status}` in git diff --name-status -z"
                ))
            })?;
            Some(src.to_owned())
        } else {
            None
        };
        let path = tokens.next().ok_or_else(|| {
            diff_parse_err(format!("missing path for `{raw_status}` in git diff --name-status -z"))
        })?;
        let change = DiffFileChange::try_new(status, old_path, path.to_owned())?;
        let _ = changes.insert(change);
    }
    Ok(changes.into_iter().collect())
}

/// Parse unified `git diff` stdout strictly using `@@` hunk line counts and
/// Git C-quoted path decoding.
///
/// Tracks every destination path accounted for in `diff --git`, `rename to`,
/// `copy to`, and `+++ b/` headers via the Verus-verified `DiffBlockPathPhase`
/// state machine (resolving equal-path headers and unique non-empty splits as
/// fallbacks, deferring genuinely ambiguous unquoted rename/copy headers until
/// an authoritative `rename to`, `copy to`, or `+++ b/` arrives, and failing
/// closed at block end if still ambiguous), and consumes exact hunk-body line
/// counts via Verus-verified [`HunkRemaining::step`] so added lines starting
/// with `++ b/`, `+++ b/`, or `diff --git` never hijack file attribution.
///
/// # Errors
///
/// Returns [`RunnerError::InvalidConfig`] on malformed or unresolved ambiguous
/// headers, invalid Git-quoted paths, malformed or truncated `@@` hunks, or
/// hunk line-count underflow.
pub fn parse_diff_patch(stdout: &str) -> Result<ParsedDiffPatch, RunnerError> {
    let mut seen_files = BTreeSet::new();
    let mut added_lines = Vec::new();
    let mut block_path = DiffBlockPathState::resolved();
    let mut current_target_file = String::new();
    let mut current_hunk = HunkRemaining { old_remaining: 0, new_remaining: 0 };

    for line in stdout.lines() {
        if current_hunk.is_active() {
            let kind = if line.starts_with('+') {
                HunkBodyLineKind::Added
            } else if line.starts_with('-') {
                HunkBodyLineKind::Removed
            } else if line.starts_with(' ') {
                HunkBodyLineKind::Context
            } else if line.starts_with('\\') {
                HunkBodyLineKind::NoNewline
            } else {
                return Err(diff_parse_err(format!(
                    "unexpected line inside active unified diff hunk: `{line}`"
                )));
            };
            match current_hunk.step(kind) {
                HunkStepOutcome::Consumed { next, record_added } => {
                    current_hunk = next;
                    if record_added {
                        added_lines.push((current_target_file.clone(), line[1..].to_owned()));
                    }
                }
                HunkStepOutcome::CountUnderflow => {
                    return Err(diff_parse_err(format!(
                        "unified diff hunk body exceeded declared line counts at `{line}`"
                    )));
                }
            }
            continue;
        }

        if let Some(rest) = line.strip_prefix("diff --git ") {
            block_path.finalize(&mut seen_files)?;
            block_path = parse_diff_git_header(rest)?;
            current_target_file.clear();
        } else if let Some(raw_to) =
            line.strip_prefix("rename to ").or_else(|| line.strip_prefix("copy to "))
        {
            let path = unquote_git_path(raw_to)?;
            if path.is_empty() {
                return Err(diff_parse_err("empty destination path in rename/copy header"));
            }
            block_path.mark_resolved();
            let _ = seen_files.insert(path);
        } else if let Some(raw_plus) = line.strip_prefix("+++ ") {
            let token = raw_plus.split_once('\t').map_or(raw_plus, |(head, _)| head);
            if token == "/dev/null" {
                block_path.note_dev_null();
                current_target_file.clear();
            } else {
                let path = parse_prefixed_git_path(token, "b/")?;
                block_path.mark_resolved();
                let _ = seen_files.insert(path.clone());
                current_target_file = path;
            }
        } else if let Some(after_open) = line.strip_prefix("@@ ") {
            let hunk = parse_hunk_header_body(after_open, line)?;
            if hunk.new_remaining > 0 && current_target_file.is_empty() {
                return Err(diff_parse_err(
                    "unified diff hunk adds lines without an active `+++ b/` target file",
                ));
            }
            current_hunk = hunk;
        }
    }

    if current_hunk.is_active() {
        return Err(diff_parse_err(
            "truncated unified diff hunk ended before declared line counts completed",
        ));
    }

    block_path.finalize(&mut seen_files)?;

    Ok(ParsedDiffPatch { seen_files, added_lines })
}

/// Parse added `(file, line)` pairs from canonical `git diff --unified=0` stdout.
///
/// # Errors
///
/// Returns [`RunnerError::InvalidConfig`] when `stdout` violates unified diff
/// header, Git quoting, or `@@` hunk-count invariants.
pub fn parse_diff_added_lines(stdout: &str) -> Result<Vec<(String, String)>, RunnerError> {
    parse_diff_patch(stdout).map(|parsed| parsed.added_lines)
}

/// Verify fail-closed bidirectional parity between the changed-file list from
/// `git diff --name-status -z` and the parsed unified diff patch.
///
/// Rejects both missing changed files (present in `--name-status -z` but absent
/// from the patch) and unexpected extra patch files (present in the patch but
/// absent from `--name-status -z`).
///
/// # Errors
///
/// Returns [`RunnerError::InvalidConfig`] if `changed_files` and
/// `parsed_patch.seen_files` do not contain the exact same set of paths.
pub fn check_patch_accounts_for_changed_files(
    changed_files: &[DiffFileChange],
    parsed_patch: &ParsedDiffPatch,
) -> Result<(), RunnerError> {
    let expected_set: BTreeSet<&str> = changed_files.iter().map(DiffFileChange::path).collect();
    let expected_paths: Vec<&str> = expected_set.into_iter().collect();
    let expected_bytes: Vec<&[u8]> = expected_paths.iter().map(|p| p.as_bytes()).collect();
    let actual_paths: Vec<&str> = parsed_patch.seen_files.iter().map(String::as_str).collect();
    let actual_bytes: Vec<&[u8]> = actual_paths.iter().map(|p| p.as_bytes()).collect();
    match find_sorted_path_set_parity(&expected_bytes, &actual_bytes) {
        PatchFileParity::ExactMatch => Ok(()),
        PatchFileParity::MissingFromPatch { index } => Err(diff_parse_err(format!(
            "git diff patch did not account for changed file `{}` reported by `--name-status -z`",
            expected_paths[index]
        ))),
        PatchFileParity::UnexpectedInPatch { index } => Err(diff_parse_err(format!(
            "git diff patch contained unexpected file `{}` not reported by `--name-status -z`",
            actual_paths[index]
        ))),
    }
}

fn resolve_commit_oid(
    ref_spec: &GitRefSpec,
    runner: &mut dyn ProcessRunner,
    interrupt: Option<&AtomicBool>,
) -> Result<GitOid, RunnerError> {
    let commit_spec = CommandArg::concat_short([
        ShortCommandArg::from_domain(ref_spec),
        short_command_arg!("^{commit}"),
    ]);
    let out = run_readonly_git(
        runner,
        CommandArgs::from_validated_array([
            static_command_arg!("rev-parse"),
            static_command_arg!("--verify"),
            static_command_arg!("--quiet"),
            commit_spec,
        ]),
        interrupt,
    )?;
    GitOid::try_new(&out)
        .map_err(|err| RunnerError::InvalidConfig { field: "rev", detail: err.to_string() })
}

fn resolve_pinned_range_with_interrupt(
    rev_range: &RevisionRange,
    runner: &mut dyn ProcessRunner,
    interrupt: Option<&AtomicBool>,
) -> Result<PinnedRange, RunnerError> {
    let head_commit_oid = resolve_commit_oid(rev_range.head(), runner, interrupt)?;
    let base_commit_oid = resolve_commit_oid(rev_range.base(), runner, interrupt)?;
    Ok(PinnedRange::new(base_commit_oid, head_commit_oid))
}

/// Resolve both symbolic endpoints of `rev_range` into an immutable
/// [`PinnedRange`] via `git rev-parse --verify --quiet <NAME>^{commit}`.
///
/// Resolves `head` and `base` before either `git diff` executes so later ref
/// movements cannot shift which commits are inspected.
///
/// # Errors
///
/// Returns [`RunnerError`] if either `git rev-parse` command fails or yields an
/// invalid [`GitOid`].
pub fn resolve_pinned_range(
    rev_range: &RevisionRange,
    runner: &mut dyn ProcessRunner,
) -> Result<PinnedRange, RunnerError> {
    resolve_pinned_range_with_interrupt(rev_range, runner, None)
}

fn inspect_git_range(
    rev_range: &RevisionRange,
    runner: &mut dyn ProcessRunner,
    interrupt: Option<&AtomicBool>,
) -> Result<GitRangeInspection, RunnerError> {
    let pinned = resolve_pinned_range_with_interrupt(rev_range, runner, interrupt)?;
    let names_out = run_readonly_git(runner, pinned.name_status_diff_args(), interrupt)?;
    let patch_out = run_readonly_git(runner, pinned.unified_patch_diff_args(), interrupt)?;

    let changed_files = parse_diff_name_status(&names_out)?;
    let parsed_patch = parse_diff_patch(&patch_out)?;
    check_patch_accounts_for_changed_files(&changed_files, &parsed_patch)?;
    let added_lines = parsed_patch.added_lines;
    let bounded_crates = derive_affected_crates(&changed_files);
    let bounded_tags = extract_linked_tags(&added_lines);

    Ok(GitRangeInspection {
        base_commit_oid: pinned.base().clone(),
        head_commit_oid: pinned.head().clone(),
        changed_files,
        added_lines,
        affected_crates: bounded_crates.crates,
        omitted_affected_crates: bounded_crates.omitted,
        linked_tags: bounded_tags.tags,
        omitted_linked_tags: bounded_tags.omitted,
    })
}

/// Sanitize and bound raw text into a valid printable-ASCII [`SignalSummary`].
///
/// Control characters become spaces and non-ASCII Unicode scalar values are
/// escaped with `\u{...}` before bounding to `512` bytes without splitting any
/// escape sequence, so non-ASCII file paths remain representable inside
/// [`SignalSummary`].
///
/// # Errors
///
/// Returns [`RunnerError::InvalidConfig`] when the sanitized string is empty.
pub fn bounded_signal_summary(raw: &str) -> Result<SignalSummary, RunnerError> {
    SignalSummary::try_from_lossy(raw)
        .ok_or_else(|| review_err("signal summary must contain at least one non-blank character"))
}

struct ObservationBuildContext<'a> {
    manifest: &'a PackManifest,
    rev_range: &'a RevisionRange,
    stratum: WorkStratum,
    inspection: &'a GitRangeInspection,
    digester: fn(&[u8]) -> Result<ArtifactDigest, ArtifactDigestError>,
}

fn has_extension_ci(file: &str, ext: &str) -> bool {
    Path::new(file).extension().is_some_and(|e| e.eq_ignore_ascii_case(ext))
}

/// Construct a validated `SignalSource::CrossReview` observation [`SignalEvent`]
/// with explicit `linked_tags`.
///
/// # Errors
///
/// Returns [`RunnerError::InvalidConfig`] on summary or event invariant violations.
pub fn try_build_observation_event_with_tags(
    summary_text: &str,
    stratum: WorkStratum,
    status: ClaimStatus,
    inspection: &GitRangeInspection,
    linked_tags: LinkedTags,
    target_layer: PreventionLayer,
    digest: ArtifactDigest,
) -> Result<SignalEvent, RunnerError> {
    let summary = bounded_signal_summary(summary_text)?;
    SignalEvent::try_new(SignalEventParams {
        format_version: FormatVersion::V1,
        source: SignalSource::CrossReview,
        stratum,
        status,
        commit_oid: inspection.head_commit_oid.clone(),
        affected_crates: inspection.affected_crates.clone(),
        linked_tags,
        causal_parents: CausalParents::empty(),
        body: SignalBody::Observation(ObservationPayload {
            summary,
            target_layer: Some(target_layer),
            witness: Some(ReproWitness::ArtifactEvidence { digest }),
        }),
    })
    .map_err(review_err)
}

/// Construct a validated `SignalSource::CrossReview` observation [`SignalEvent`]
/// carrying the range-wide `inspection.linked_tags`.
///
/// # Errors
///
/// Returns [`RunnerError::InvalidConfig`] on summary or event invariant violations.
pub fn try_build_observation_event(
    summary_text: &str,
    stratum: WorkStratum,
    status: ClaimStatus,
    inspection: &GitRangeInspection,
    target_layer: PreventionLayer,
    digest: ArtifactDigest,
) -> Result<SignalEvent, RunnerError> {
    try_build_observation_event_with_tags(
        summary_text,
        stratum,
        status,
        inspection,
        inspection.linked_tags.clone(),
        target_layer,
        digest,
    )
}

fn build_observation_signal_with_tags(
    ctx: &ObservationBuildContext<'_>,
    disposition: FindingDisposition,
    rule_id: &str,
    target_layer: PreventionLayer,
    detail: &str,
    linked_tags: LinkedTags,
) -> Result<SignalEvent, RunnerError> {
    let summary_text = format!(
        "[source_pack={}@{} base={} rule={rule_id}] {detail}",
        ctx.manifest.pack_id.as_str(),
        ctx.manifest.pack_version.as_str(),
        ctx.inspection.base_commit_oid.as_str()
    );
    let witness_input = format!(
        "{}|{}|{}|{}|{}|{}|{}",
        ctx.manifest.pack_id.as_str(),
        ctx.manifest.pack_version.as_str(),
        ctx.rev_range,
        ctx.inspection.base_commit_oid.as_str(),
        ctx.inspection.head_commit_oid.as_str(),
        rule_id,
        detail
    );
    let digest = (ctx.digester)(witness_input.as_bytes()).map_err(review_err)?;
    try_build_observation_event_with_tags(
        &summary_text,
        ctx.stratum,
        disposition.to_claim_status(),
        ctx.inspection,
        linked_tags,
        target_layer,
        digest,
    )
}

fn build_observation_signal(
    ctx: &ObservationBuildContext<'_>,
    disposition: FindingDisposition,
    rule_id: &str,
    target_layer: PreventionLayer,
    detail: &str,
) -> Result<SignalEvent, RunnerError> {
    build_observation_signal_with_tags(
        ctx,
        disposition,
        rule_id,
        target_layer,
        detail,
        ctx.inspection.linked_tags.clone(),
    )
}

fn build_file_observation_signal(
    ctx: &ObservationBuildContext<'_>,
    file: &str,
    disposition: FindingDisposition,
    rule_id: &str,
    target_layer: PreventionLayer,
    detail: &str,
) -> Result<SignalEvent, RunnerError> {
    let file_tags = extract_linked_tags_for_file(&ctx.inspection.added_lines, file);
    build_observation_signal_with_tags(
        ctx,
        disposition,
        rule_id,
        target_layer,
        detail,
        file_tags.tags,
    )
}

const PANIC_SHORTCUT_MACROS: &[&[u8]] = &[b"panic", b"todo", b"unimplemented", b"unreachable"];
const PANIC_SHORTCUT_METHODS: &[&[u8]] = &[b"unwrap", b"expect"];

/// Canonical whole-word Verus soundness escape identifiers and verifier
/// directives mirroring `AGENTS.md` and `xtask/src/hygiene.rs`
/// (`ForbiddenVerifierDirective` and `check_forbidden_ident_token`).
const VERUS_ESCAPE_WORDS: &[&[u8]] = &[
    b"assume",
    b"uninterp",
    b"fndecl",
    b"verus_verify",
    b"exec_spec_unverified",
    b"inline_air_stmt",
    b"external_body",
    b"external_derive",
    b"external_fn_specification",
    b"external_type_specification",
    b"external_trait_specification",
    b"external_trait_extension",
    b"exec_allows_no_decreases_clause",
];

const VERUS_AXIOM_FOLLOWERS: &[&[u8]] = &[b"fn", b"proof", b"spec", b"broadcast"];

fn rust_code_before_line_comment(line: &str) -> &[u8] {
    let bytes = line.as_bytes();
    &bytes[..rust_line_comment_start(bytes)]
}

fn contains_ascii_word(haystack: &[u8], word: &[u8]) -> bool {
    find_ascii_word_from(haystack, word, 0, true).is_some()
}

fn contains_ascii_word_prefix(haystack: &[u8], prefix: &[u8]) -> bool {
    find_ascii_word_from(haystack, prefix, 0, false).is_some()
}

fn skip_ascii_ws(bytes: &[u8], mut idx: usize) -> usize {
    while idx < bytes.len() && bytes[idx].is_ascii_whitespace() {
        idx += 1;
    }
    idx
}

fn prev_non_ws_end(bytes: &[u8], mut end: usize) -> usize {
    while end > 0 && bytes[end - 1].is_ascii_whitespace() {
        end -= 1;
    }
    end
}

fn contains_macro_invocation(code: &[u8], name: &[u8]) -> bool {
    let mut cursor = 0;
    while let Some(pos) = find_ascii_word_from(code, name, cursor, true) {
        let end = pos + name.len();
        let bang = skip_ascii_ws(code, end);
        if bang < code.len() && code[bang] == b'!' {
            let delim = skip_ascii_ws(code, bang + 1);
            if delim == code.len() || matches!(code[delim], b'(' | b'[' | b'{') {
                return true;
            }
        }
        cursor = end;
    }
    false
}

fn contains_dot_method_call(code: &[u8], method: &[u8]) -> bool {
    let mut cursor = 0;
    while let Some(pos) = find_ascii_word_from(code, method, cursor, true) {
        let end = pos + method.len();
        let before_end = prev_non_ws_end(code, pos);
        let after = skip_ascii_ws(code, end);
        if before_end > 0
            && code[before_end - 1] == b'.'
            && after < code.len()
            && code[after] == b'('
        {
            return true;
        }
        cursor = end;
    }
    false
}

fn contains_verus_admit(code: &[u8]) -> bool {
    let mut cursor = 0;
    while let Some(pos) = find_ascii_word_from(code, b"admit", cursor, true) {
        let before_end = prev_non_ws_end(code, pos);
        let is_method_call = before_end > 0 && code[before_end - 1] == b'.';
        let is_fn_decl = before_end >= 2
            && &code[before_end - 2..before_end] == b"fn"
            && (before_end == 2 || !is_ascii_ident_byte(code[before_end - 3]));
        if !is_method_call && !is_fn_decl {
            return true;
        }
        cursor = pos + b"admit".len();
    }
    false
}

fn contains_verifier_external(code: &[u8]) -> bool {
    let mut cursor = 0;
    while let Some(pos) = find_ascii_word_from(code, b"verifier", cursor, true) {
        let end = pos + b"verifier".len();
        let after = skip_ascii_ws(code, end);
        if after + 1 < code.len() && code[after] == b':' && code[after + 1] == b':' {
            let dir_start = skip_ascii_ws(code, after + 2);
            if find_ascii_word_from(code, b"external", dir_start, true) == Some(dir_start) {
                return true;
            }
        } else if after < code.len() && code[after] == b'(' {
            let inner_start = after + 1;
            let close = code[inner_start..]
                .iter()
                .position(|&b| b == b')')
                .map_or(code.len(), |offset| inner_start + offset);
            if contains_ascii_word(&code[inner_start..close], b"external") {
                return true;
            }
        }
        cursor = end;
    }
    false
}

fn contains_verus_axiom(code: &[u8]) -> bool {
    let mut cursor = 0;
    while let Some(pos) = find_ascii_word_from(code, b"axiom", cursor, true) {
        let end = pos + b"axiom".len();
        let after = skip_ascii_ws(code, end);
        if after > end
            && VERUS_AXIOM_FOLLOWERS
                .iter()
                .any(|kw| find_ascii_word_from(code, kw, after, true) == Some(after))
        {
            return true;
        }
        cursor = end;
    }
    false
}

/// Return `true` iff `line` in Rust source file `file` adds an `unsafe` keyword
/// outside `//` line comments.
///
/// Matches `unsafe` as a whole ASCII identifier word (bounded by non-`[A-Za-z0-9_]`
/// bytes) after stripping any unquoted `//` line comment, so `unsafe_code` (such as
/// `#![forbid(unsafe_code)]`) does not match while `unsafe {`, `unsafe{`,
/// `unsafe fn`, `unsafe impl`, `unsafe trait`, `unsafe extern`, `#[unsafe(...)]`,
/// and `unsafe` followed by a newline all match.
///
/// Matching outside line comments intentionally errs on the safe side for review
/// observations: whole-word `unsafe` inside string literals or `/* ... */` block
/// comments also matches.
#[must_use]
pub fn is_added_unsafe_code_line(file: &str, line: &str) -> bool {
    if !has_extension_ci(file, "rs") {
        return false;
    }
    let code = rust_code_before_line_comment(line);
    contains_ascii_word(code, b"unsafe")
}

/// Return `true` iff `line` in Rust source file `file` adds a panic shortcut
/// (`.unwrap()`, `.expect(`, `panic!`, `todo!`, `unimplemented!`, or
/// `unreachable!` with any Rust macro delimiter) outside `//` line comments.
///
/// Matching outside line comments intentionally errs on the safe side for review
/// observations: matching tokens inside string literals or `/* ... */` block
/// comments also match.
#[must_use]
pub fn is_added_panic_shortcut_line(file: &str, line: &str) -> bool {
    if !has_extension_ci(file, "rs") {
        return false;
    }
    let code = rust_code_before_line_comment(line);
    PANIC_SHORTCUT_METHODS.iter().any(|method| contains_dot_method_call(code, method))
        || PANIC_SHORTCUT_MACROS.iter().any(|name| contains_macro_invocation(code, name))
}

/// Return `true` iff `line` in Rust source file `file` adds a forbidden Verus
/// soundness escape or verifier directive outside `//` line comments.
///
/// Mirrors the Verus escape set enforced by `AGENTS.md` and
/// `xtask/src/hygiene.rs` (`admit` outside `.admit` method calls and `fn admit`
/// declarations, `assume`, `assume_*`, `uninterp`, `fndecl`, `verus_verify`,
/// `exec_spec_unverified`, `inline_air_stmt`, `verifier::external` /
/// `verifier(... external ...)`, `external_body`, `external_derive`,
/// `external_fn_specification`, `external_type_specification`,
/// `external_trait_specification`, `external_trait_extension`,
/// `exec_allows_no_decreases_clause`, and `axiom {fn,proof,spec,broadcast}`).
///
/// Matching outside line comments intentionally errs on the safe side for review
/// observations: matching tokens inside string literals or `/* ... */` block
/// comments also match.
#[must_use]
pub fn is_added_verus_escape_line(file: &str, line: &str) -> bool {
    if !has_extension_ci(file, "rs") {
        return false;
    }
    let code = rust_code_before_line_comment(line);
    VERUS_ESCAPE_WORDS.iter().any(|word| contains_ascii_word(code, word))
        || contains_ascii_word_prefix(code, b"assume_")
        || contains_verus_admit(code)
        || contains_verifier_external(code)
        || contains_verus_axiom(code)
}

/// Return `true` iff `line` in a manifest file adds an unpinned version or tag.
#[must_use]
pub fn is_added_unpinned_manifest_line(file: &str, line: &str) -> bool {
    let is_manifest = file.ends_with("Cargo.toml")
        || has_extension_ci(file, "yml")
        || has_extension_ci(file, "yaml");
    if !is_manifest {
        return false;
    }
    let trimmed = line.trim();
    if trimmed.starts_with('#') {
        return false;
    }
    trimmed.contains("-latest") || trimmed.contains(":latest") || trimmed.contains("\"*\"")
}

/// Return `true` iff `change` leaves a Python (`.py`) file present at its
/// destination path.
///
/// Excludes [`DiffFileStatus::Deleted`] so removing an existing `.py` file
/// never triggers the `no-python` hard constraint, while adding, modifying,
/// copying, or renaming into a `.py` destination path still triggers it.
#[must_use]
pub fn is_disallowed_python_file_change(change: &DiffFileChange) -> bool {
    change.status().triggers_no_python_constraint() && has_extension_ci(change.path(), "py")
}

fn evaluate_hard_constraint_findings(
    ctx: &ObservationBuildContext<'_>,
    signals: &mut Vec<SignalEvent>,
) -> Result<(), RunnerError> {
    let touches_product = ctx.inspection.changed_files.iter().any(|change| {
        change.any_affected_path(|p| p.starts_with("crates/") || p.starts_with("apps/"))
    });
    let touches_sdlc = ctx.inspection.changed_files.iter().any(|change| {
        change.any_affected_path(|p| {
            p.starts_with("skills/") || p == "spec/PREFERENCES.md" || p.starts_with("xtask/")
        })
    });

    for constraint in &ctx.manifest.hard_constraints {
        let id_lower = constraint.id.as_str().to_ascii_lowercase();
        if id_lower.contains("unsafe") {
            if let Some((file, _)) =
                ctx.inspection.added_lines.iter().find(|(f, l)| is_added_unsafe_code_line(f, l))
            {
                signals.push(build_file_observation_signal(
                    ctx,
                    file,
                    FindingDisposition::Observed,
                    constraint.id.as_str(),
                    PreventionLayer::TypeShape,
                    &format!("added unsafe Rust construct in `{file}`"),
                )?);
            }
        } else if id_lower.contains("python") {
            if let Some(file) = ctx
                .inspection
                .changed_files
                .iter()
                .find(|change| is_disallowed_python_file_change(change))
                .map(DiffFileChange::path)
            {
                signals.push(build_observation_signal(
                    ctx,
                    FindingDisposition::Observed,
                    constraint.id.as_str(),
                    PreventionLayer::DeterministicTool,
                    &format!("added or modified Python file `{file}`"),
                )?);
            }
        } else if id_lower.contains("self-grading") && touches_product && touches_sdlc {
            signals.push(build_observation_signal(
                ctx,
                FindingDisposition::Inferred,
                constraint.id.as_str(),
                PreventionLayer::Guidance,
                "revision range mixes product crates with SDLC or preference artifacts",
            )?);
        }
    }
    Ok(())
}

fn evaluate_l2_findings(
    ctx: &ObservationBuildContext<'_>,
    primary_rule: &str,
    signals: &mut Vec<SignalEvent>,
) -> Result<(), RunnerError> {
    if let Some((file, _)) =
        ctx.inspection.added_lines.iter().find(|(f, l)| is_added_verus_escape_line(f, l))
    {
        signals.push(build_file_observation_signal(
            ctx,
            file,
            FindingDisposition::Observed,
            primary_rule,
            PreventionLayer::BoundaryProof,
            &format!("added proof escape in `{file}`"),
        )?);
    }
    let touches_src = ctx.inspection.changed_files.iter().any(|change| {
        change.any_affected_path(|p| p.contains("/src/") && has_extension_ci(p, "rs"))
    });
    let touches_spec = ctx
        .inspection
        .changed_files
        .iter()
        .any(|change| change.any_affected_path(|p| p.starts_with("spec/features/")));
    if touches_src && !touches_spec {
        signals.push(build_observation_signal(
            ctx,
            FindingDisposition::Inferred,
            primary_rule,
            PreventionLayer::Evaluation,
            "changed Rust source modules without updating lockstep Gherkin scenarios",
        )?);
    }
    Ok(())
}

fn evaluate_l3_findings(
    ctx: &ObservationBuildContext<'_>,
    primary_rule: &str,
    signals: &mut Vec<SignalEvent>,
) -> Result<(), RunnerError> {
    if let Some((file, _)) =
        ctx.inspection.added_lines.iter().find(|(f, l)| is_added_unpinned_manifest_line(f, l))
    {
        signals.push(build_file_observation_signal(
            ctx,
            file,
            FindingDisposition::Observed,
            primary_rule,
            PreventionLayer::DeterministicTool,
            &format!("added unpinned floating tag or wildcard in `{file}`"),
        )?);
    }
    let touches_cargo = ctx
        .inspection
        .changed_files
        .iter()
        .any(|change| change.any_affected_path(|p| p.ends_with("Cargo.toml")));
    let touches_arch = ctx
        .inspection
        .changed_files
        .iter()
        .any(|change| change.any_affected_path(|p| p == "docs/architecture.md"));
    if touches_cargo && !touches_arch {
        signals.push(build_observation_signal(
            ctx,
            FindingDisposition::Inferred,
            primary_rule,
            PreventionLayer::DeterministicTool,
            "changed crate manifest without syncing docs/architecture.md",
        )?);
    }
    Ok(())
}

fn evaluate_active_stratum_findings(
    ctx: &ObservationBuildContext<'_>,
    signals: &mut Vec<SignalEvent>,
) -> Result<(), RunnerError> {
    let active_detectors: Vec<&PackDetector> =
        ctx.manifest.detectors.iter().filter(|d| d.stratum == ctx.stratum).collect();
    if active_detectors.is_empty() {
        return Ok(());
    }
    let primary_rule = active_detectors[0].id.as_str();
    match ctx.stratum {
        WorkStratum::L1 => {
            if let Some((file, _)) =
                ctx.inspection.added_lines.iter().find(|(f, l)| is_added_panic_shortcut_line(f, l))
            {
                signals.push(build_file_observation_signal(
                    ctx,
                    file,
                    FindingDisposition::Observed,
                    primary_rule,
                    PreventionLayer::DeterministicTool,
                    &format!("added panic-prone shortcut in `{file}`"),
                )?);
            }
            Ok(())
        }
        WorkStratum::L2 => evaluate_l2_findings(ctx, primary_rule, signals),
        WorkStratum::L3 => evaluate_l3_findings(ctx, primary_rule, signals),
        WorkStratum::L4 => {
            let touches_governance = ctx.inspection.changed_files.iter().any(|change| {
                change.any_affected_path(|p| p.starts_with("skills/") || p == "spec/PREFERENCES.md")
            });
            if touches_governance {
                signals.push(build_observation_signal(
                    ctx,
                    FindingDisposition::Inferred,
                    primary_rule,
                    PreventionLayer::Guidance,
                    "modified governance skills or preferences requiring read-back review",
                )?);
            }
            Ok(())
        }
    }
}

fn collect_foreign_rule_stances(
    manifest: &PackManifest,
    active_ctx: &ActiveStratumContext,
) -> Vec<(String, Vec<PolicyStance>)> {
    let mut rules = Vec::new();
    for constraint in &manifest.hard_constraints {
        let stances = extract_policy_stances(constraint.rule.as_str());
        if !stances.is_empty() {
            rules.push((constraint.id.as_str().to_owned(), stances));
        }
    }
    for detector in manifest.detectors.iter().filter(|d| d.stratum == active_ctx.stratum) {
        let stances = extract_detector_command_stances(detector.command.as_str());
        if !stances.is_empty() {
            rules.push((detector.id.as_str().to_owned(), stances));
        }
    }
    for rubric in &active_ctx.loaded_rubrics {
        let stances = extract_policy_stances(&rubric.content);
        if !stances.is_empty() {
            let slug = slugify_rule_component(&rubric.reference, 48);
            rules.push((format!("rubric/{slug}"), stances));
        }
    }
    rules
}

/// Construct a validated `SignalSource::CrossReview` [`PreferenceTension`] [`SignalEvent`].
///
/// # Errors
///
/// Returns [`RunnerError::InvalidConfig`] on rationale, tension, or event invariant violations.
pub fn try_build_tension_event(
    first_rule: RuleId,
    second_rule: RuleId,
    stratum: WorkStratum,
    status: ClaimStatus,
    context_text: &str,
    inspection: &GitRangeInspection,
) -> Result<SignalEvent, RunnerError> {
    let context = RationaleText::try_new(context_text.to_owned()).map_err(review_err)?;
    let tension = PreferenceTension::try_new(first_rule, second_rule, stratum, context)
        .map_err(review_err)?;
    SignalEvent::try_new(SignalEventParams {
        format_version: FormatVersion::V1,
        source: SignalSource::CrossReview,
        stratum,
        status,
        commit_oid: inspection.head_commit_oid.clone(),
        affected_crates: inspection.affected_crates.clone(),
        linked_tags: inspection.linked_tags.clone(),
        causal_parents: CausalParents::empty(),
        body: SignalBody::PreferenceTension(tension),
    })
    .map_err(review_err)
}

fn evaluate_preference_tensions(
    manifest: &PackManifest,
    active_ctx: &ActiveStratumContext,
    local_preferences: &[LocalPreference],
    inspection: &GitRangeInspection,
    signals: &mut Vec<SignalEvent>,
) -> Result<(), RunnerError> {
    let foreign_rules = collect_foreign_rule_stances(manifest, active_ctx);
    let mut emitted_pairs: BTreeSet<(RuleId, RuleId)> = BTreeSet::new();

    for local in local_preferences.iter().filter(|p| p.stratum == active_ctx.stratum) {
        for (foreign_id, foreign_stances) in &foreign_rules {
            let conflict = local.stances.iter().find_map(|ls| {
                foreign_stances.iter().find_map(|fs| {
                    if ls.subject == fs.subject && ls.polarity != fs.polarity {
                        Some((&ls.subject, ls.polarity, fs.polarity))
                    } else {
                        None
                    }
                })
            });
            let Some((subject, local_pol, foreign_pol)) = conflict else {
                continue;
            };
            let foreign_rule_raw = format!(
                "pack:{}/{}/{foreign_id}",
                manifest.pack_id.as_str(),
                manifest.pack_version.as_str()
            );
            let second_rule = RuleId::try_new(foreign_rule_raw).map_err(review_err)?;
            if !emitted_pairs.insert((local.rule_id.clone(), second_rule.clone())) {
                continue;
            }
            let local_verb = match local_pol {
                StancePolarity::Forbids => "forbids",
                StancePolarity::Requires => "requires",
            };
            let foreign_verb = match foreign_pol {
                StancePolarity::Forbids => "forbids",
                StancePolarity::Requires => "requires",
            };
            let context_text = format!(
                "source_pack={}@{} base={}: foreign rule `{foreign_id}` {foreign_verb} `{subject}` while local preference `{}` {local_verb} `{subject}`.",
                manifest.pack_id.as_str(),
                manifest.pack_version.as_str(),
                inspection.base_commit_oid.as_str(),
                local.title
            );
            let event = try_build_tension_event(
                local.rule_id.clone(),
                second_rule,
                active_ctx.stratum,
                FindingDisposition::Contested.to_claim_status(),
                &context_text,
                inspection,
            )?;
            signals.push(event);
        }
    }
    Ok(())
}

/// Write serialized [`SignalEvent`] lines through injectable `write_line`,
/// `flush_sink`, and `sync_sink` callbacks.
///
/// # Errors
///
/// Returns [`RunnerError::Io`] when writing, flushing, or syncing fails.
pub fn write_signals_with_io(
    signals: &[SignalEvent],
    label: &str,
    write_line: &mut dyn FnMut(&str) -> std::io::Result<()>,
    flush_sink: &mut dyn FnMut() -> std::io::Result<()>,
    sync_sink: &mut dyn FnMut() -> std::io::Result<()>,
) -> Result<(), RunnerError> {
    for event in signals {
        let line = serde_json::json!(event).to_string();
        write_line(&line).map_err(|err| RunnerError::Io {
            operation: "append signal event to JSONL log",
            detail: format!("{label}: {err}"),
        })?;
    }
    flush_sink().map_err(|err| RunnerError::Io {
        operation: "flush signal log",
        detail: format!("{label}: {err}"),
    })?;
    sync_sink().map_err(|err| RunnerError::Io {
        operation: "sync signal log",
        detail: format!("{label}: {err}"),
    })
}

/// Record cross-review [`SignalEvent`] items through an injected [`SignalLogStore`].
///
/// # Errors
///
/// Returns [`RunnerError::Io`] if persisting any signal into `store` fails.
pub fn record_review_signals_to_store(
    store: &mut dyn SignalLogStore,
    signals: &[SignalEvent],
) -> Result<Vec<EventId>, RunnerError> {
    let mut ids = Vec::with_capacity(signals.len());
    for event in signals {
        let accepted = store
            .append_next(BABLF_CROSS_REVIEW_IMPORT_PRODUCER_ID, event.clone())
            .map_err(|err| RunnerError::Io {
                operation: "append cross-review signal to SignalLogStore",
                detail: err.to_string(),
            })?;
        ids.push(accepted.id());
    }
    Ok(ids)
}

/// Append validated `FormatVersion::V1` [`SignalEvent`] records to an
/// append-only JSONL signal log file under an exclusive single-writer OS lock
/// without truncating prior lines.
///
/// Rejects symlinks and non-regular files fail-closed.
///
/// # Errors
///
/// Returns [`RunnerError::Io`] or [`RunnerError::InvalidConfig`] if `path` is a
/// symlink or non-regular file, the exclusive lock is held, or writing/syncing fails.
fn append_signals_jsonl_with_interrupt(
    path: &Path,
    signals: &[SignalEvent],
    interrupt: Option<&AtomicBool>,
) -> Result<(), RunnerError> {
    if fs::symlink_metadata(path)
        .is_ok_and(|meta| meta.file_type().is_symlink() || !meta.file_type().is_file())
    {
        return Err(RunnerError::InvalidConfig {
            field: "output_log",
            detail: format!(
                "`{}` must be a regular file, not a symlink or directory",
                path.display()
            ),
        });
    }
    let file =
        OpenOptions::new().create(true).read(true).append(true).open(path).map_err(|err| {
            RunnerError::Io {
                operation: "open signal log for append",
                detail: format!("{}: {err}", path.display()),
            }
        })?;
    let mut lock = lock_signal_log_file(file, path, "lock signal log for append")?;
    if signals.is_empty() {
        return check_optional_interrupt(interrupt);
    }
    drop(read_and_repair_locked_jsonl(
        lock.file_mut(),
        LockedTailRepairOps { read: "read signal log", truncate: "truncate torn signal log tail" },
    )?);
    check_optional_interrupt(interrupt)?;
    let label = path.display().to_string();
    append_locked_file(
        lock.file_mut(),
        LockedAppendOps {
            inspect: "inspect signal log length",
            sync: "sync signal log",
            rollback: "rollback signal log",
        },
        &mut |f| {
            let file_ref = &*f;
            write_signals_with_io(
                signals,
                &label,
                &mut |line| writeln!(&mut (&*file_ref), "{line}"),
                &mut || (&*file_ref).flush(),
                &mut || Ok(()),
            )
        },
        &mut sync_data,
    )
    .and_then(LockedAppendResult::into_result)
}

/// Durably append `signals` as JSONL lines to `path` under an exclusive file lock.
///
/// # Errors
///
/// Returns [`RunnerError`] if `path` is not a regular file, lock acquisition
/// fails, torn-tail repair fails, or write/sync fails.
pub fn append_signals_jsonl(path: &Path, signals: &[SignalEvent]) -> Result<(), RunnerError> {
    append_signals_jsonl_with_interrupt(path, signals, None)
}

fn load_local_preferences(
    explicit: Option<&PreferencesPath>,
    default_preferences_path: Option<&Path>,
) -> Result<Vec<LocalPreference>, RunnerError> {
    match explicit {
        Some(path) => {
            let raw = read_bounded_utf8_file(Path::new(path.as_str()), MAX_PREFERENCES_BYTES)?;
            parse_preferences_markdown(&raw)
        }
        None => match default_preferences_path {
            Some(path) if path.is_file() => {
                let raw = read_bounded_utf8_file(path, MAX_PREFERENCES_BYTES)?;
                parse_preferences_markdown(&raw)
            }
            _ => Ok(Vec::new()),
        },
    }
}

/// Execute read-only `sym review` using an injectable [`ProcessRunner`] and
/// optional fallback preferences path when `--preferences` is omitted.
///
/// # Errors
///
/// Returns [`RunnerError`] on fail-closed pack validation failure, rubric path
/// escape, missing active rubric, read-only Git range inspection failure,
/// preferences parsing error, or JSONL log append error.
pub fn execute_review_with_runner_and_default_preferences(
    options: &ReviewOptions,
    runner: &mut dyn ProcessRunner,
    default_preferences_path: Option<&Path>,
) -> Result<ReviewSummary, RunnerError> {
    execute_review_internal(
        options,
        runner,
        default_preferences_path,
        ArtifactDigest::sha256_from_bytes,
    )
}

/// Execute read-only cross-review using an injectable [`ProcessRunner`], optional
/// fallback preferences path, and injectable artifact `digester`.
///
/// # Errors
///
/// Returns [`RunnerError`] on pack validation, Git inspection, digest, or log errors.
pub fn execute_review_internal(
    options: &ReviewOptions,
    runner: &mut dyn ProcessRunner,
    default_preferences_path: Option<&Path>,
    digester: fn(&[u8]) -> Result<ArtifactDigest, ArtifactDigestError>,
) -> Result<ReviewSummary, RunnerError> {
    execute_review_with_interrupt_internal(
        options,
        runner,
        default_preferences_path,
        digester,
        None,
    )
}

fn execute_review_with_interrupt_internal(
    options: &ReviewOptions,
    runner: &mut dyn ProcessRunner,
    default_preferences_path: Option<&Path>,
    digester: fn(&[u8]) -> Result<ArtifactDigest, ArtifactDigestError>,
    interrupt: Option<&AtomicBool>,
) -> Result<ReviewSummary, RunnerError> {
    check_optional_interrupt(interrupt)?;
    let (pack_root, manifest_path) = resolve_pack_paths(Path::new(options.pack.as_str()))?;
    let raw_manifest = read_bounded_utf8_file(&manifest_path, MAX_PACK_MANIFEST_BYTES)?;
    let manifest = parse_pack_manifest(&raw_manifest)
        .map_err(|err| RunnerError::InvalidConfig { field: "pack", detail: err.to_string() })?;
    let active_ctx = load_active_stratum_rubrics(&pack_root, &manifest, options.stratum)
        .map_err(|err| RunnerError::InvalidConfig { field: "pack", detail: err.to_string() })?;
    let local_preferences =
        load_local_preferences(options.preferences.as_ref(), default_preferences_path)?;

    let inspection = inspect_git_range(&options.rev, runner, interrupt)?;
    let obs_ctx = ObservationBuildContext {
        manifest: &manifest,
        rev_range: &options.rev,
        stratum: options.stratum,
        inspection: &inspection,
        digester,
    };
    let mut signals = Vec::new();
    evaluate_hard_constraint_findings(&obs_ctx, &mut signals)?;
    evaluate_active_stratum_findings(&obs_ctx, &mut signals)?;
    evaluate_preference_tensions(
        &manifest,
        &active_ctx,
        &local_preferences,
        &inspection,
        &mut signals,
    )?;

    if let Some(log_path) = &options.output_log {
        check_optional_interrupt(interrupt).and_then(|()| {
            append_signals_jsonl_with_interrupt(Path::new(log_path.as_str()), &signals, interrupt)
        })?;
    }

    let active_detector_count =
        manifest.detectors.iter().filter(|d| d.stratum == options.stratum).count();
    let loaded_rubrics = active_ctx.loaded_rubrics.into_iter().map(|r| r.reference).collect();
    let changed_files: Vec<String> = inspection
        .changed_files
        .iter()
        .map(|change| change.path().to_owned())
        .collect::<BTreeSet<String>>()
        .into_iter()
        .collect();

    let final_interrupt =
        if options.output_log.is_some() && !signals.is_empty() { None } else { interrupt };
    check_optional_interrupt(final_interrupt).map(|()| ReviewSummary {
        pack_id: manifest.pack_id,
        pack_version: manifest.pack_version,
        pack_schema_version: manifest.schema_version,
        mode: manifest.cross_review.mode,
        isolation: manifest.cross_review.isolation,
        rev_range: options.rev.clone(),
        base_commit_oid: inspection.base_commit_oid,
        head_commit_oid: inspection.head_commit_oid,
        stratum: options.stratum,
        loaded_rubrics,
        skipped_strata: active_ctx.skipped_strata,
        hard_constraint_count: manifest.hard_constraints.len(),
        active_detector_count,
        changed_files,
        affected_crates: inspection.affected_crates,
        omitted_affected_crates: inspection.omitted_affected_crates,
        omitted_linked_tags: inspection.omitted_linked_tags,
        output_log: options.output_log.clone(),
        signals,
    })
}

/// Execute read-only `sym review` using an injectable [`ProcessRunner`], the
/// default repository `spec/PREFERENCES.md` fallback when `--preferences` is
/// omitted, and a cooperative `interrupt` flag (`SIGINT`/`SIGTERM`).
///
/// # Errors
///
/// Returns [`RunnerError::Interrupted`] if `interrupt` is set before or during
/// execution (without writing to `--output-log`), or another [`RunnerError`]
/// on pack validation, Git inspection, preferences parsing, or log failures.
pub fn execute_review_with_runner_and_interrupt(
    options: &ReviewOptions,
    runner: &mut dyn ProcessRunner,
    interrupt: &AtomicBool,
) -> Result<ReviewSummary, RunnerError> {
    execute_review_with_interrupt_internal(
        options,
        runner,
        Some(Path::new(DEFAULT_PREFERENCES_REL_PATH)),
        ArtifactDigest::sha256_from_bytes,
        Some(interrupt),
    )
}

/// Execute read-only `sym review` using an injectable [`ProcessRunner`] and
/// the default repository `spec/PREFERENCES.md` fallback when `--preferences`
/// is omitted.
///
/// # Errors
///
/// Returns [`RunnerError`] on fail-closed pack validation, Git inspection,
/// preferences parsing, or JSONL log append failures.
pub fn execute_review_with_runner(
    options: &ReviewOptions,
    runner: &mut dyn ProcessRunner,
) -> Result<ReviewSummary, RunnerError> {
    execute_review_with_runner_and_default_preferences(
        options,
        runner,
        Some(Path::new(DEFAULT_PREFERENCES_REL_PATH)),
    )
}
