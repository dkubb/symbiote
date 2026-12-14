//! Race-free Linux delegated cgroup v2 process-tree containment.
//!
//! Provides validated domain types ([`CgroupV2Root`], [`CgroupLeafName`]),
//! closed control-file and lifecycle classifications ([`CgroupControlFile`],
//! [`CgroupProcsState`], [`CgroupLeafState`]), an injectable filesystem seam
//! ([`CgroupV2Fs`]), and a portable leaf containment driver
//! ([`CgroupV2Leaf`]) with zero `unsafe` code.
//!
//! On Linux kernels exposing `cgroup.kill` (Linux 5.14+) under a writable
//! delegated cgroup v2 root, placing a child process into a dedicated leaf
//! directory and writing `1` to `<leaf>/cgroup.kill` terminates every process
//! in the subtree atomically — including descendants that called `setsid()` —
//! without racy `/proc` or `ps` PID-tree walking. Confirming
//! `<leaf>/cgroup.procs` empty and removing the leaf directory establishes
//! [`ContainmentTier::FullContainment`].

use core::cmp::Ordering;
use core::fmt;
use core::hash::{Hash, Hasher};
use core::num::NonZeroU32;
use core::str::FromStr;
use std::io;
use std::path::{Component, Path, PathBuf};
#[cfg(target_os = "linux")]
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};

#[cfg(verus_keep_ghost)]
use vstd::prelude::{Seq, View, int};

use crate::runner::ContainmentTier;

#[verin::domain(normalize(trim_ascii), bytes(1..=4_096), printable_line)]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct RawCgroupV2Root(String);

#[verin::domain(normalize(trim_ascii), bytes(1..=128), printable_line)]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct RawCgroupLeafName(String);

/// Typed error returned when constructing a [`CgroupV2Root`] fails validation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CgroupV2RootError(String);

impl fmt::Display for CgroupV2RootError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl core::error::Error for CgroupV2RootError {}

/// Typed error returned when constructing a [`CgroupLeafName`] fails validation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CgroupLeafNameError(String);

impl fmt::Display for CgroupLeafNameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl core::error::Error for CgroupLeafNameError {}

/// Closed set of Linux cgroup v2 control files accessed by [`CgroupV2Leaf`].
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum CgroupControlFile {
    /// Process membership list (`cgroup.procs`).
    #[verin(wire = "cgroup.procs")]
    Procs,
    /// Atomic cgroup kill trigger (`cgroup.kill`, Linux 5.14+).
    #[verin(wire = "cgroup.kill")]
    Kill,
}

/// Closed observation of whether a leaf cgroup's `cgroup.procs` is empty.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum CgroupProcsState {
    /// Zero live process IDs remain in `cgroup.procs`.
    #[verin(wire = "empty")]
    Empty,
    /// At least one live process ID remains in `cgroup.procs`.
    #[verin(wire = "populated")]
    Populated,
}

/// Closed lifecycle state of one delegated cgroup v2 leaf directory.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum CgroupLeafState {
    /// Leaf directory created and verified to expose `cgroup.procs` and
    /// `cgroup.kill`, awaiting child PID attachment.
    #[verin(wire = "prepared")]
    Prepared,
    /// Child process ID attached to `<leaf>/cgroup.procs`.
    #[verin(wire = "attached")]
    Attached,
    /// Atomic `1` write sent to `<leaf>/cgroup.kill`.
    #[verin(wire = "kill_sent")]
    KillSent,
    /// Leaf cgroup directory removed after teardown or failed attachment.
    #[verin(wire = "cleaned_up")]
    CleanedUp,
}

verin::verus! {
    /// Maximum UTF-8 byte length permitted in [`CgroupV2Root`] (`4_096` bytes).
    pub const MAX_CGROUP_V2_ROOT_BYTES: usize = 4_096;

    /// Maximum ASCII byte length permitted in [`CgroupLeafName`] (`128` bytes).
    pub const MAX_CGROUP_LEAF_NAME_BYTES: usize = 128;

    /// Spec predicate checking whether a byte is valid inside a [`CgroupLeafName`].
    pub open spec fn spec_is_cgroup_leaf_byte(byte: u8) -> bool {
        (b'a' <= byte && byte <= b'z')
            || (b'A' <= byte && byte <= b'Z')
            || (b'0' <= byte && byte <= b'9')
            || byte == b'.'
            || byte == b'_'
            || byte == b'-'
    }

    const fn is_cgroup_leaf_byte(byte: u8) -> (out: bool)
        ensures
            out == spec_is_cgroup_leaf_byte(byte),
    {
        (b'a' <= byte && byte <= b'z')
            || (b'A' <= byte && byte <= b'Z')
            || (b'0' <= byte && byte <= b'9')
            || byte == b'.'
            || byte == b'_'
            || byte == b'-'
    }

    impl CgroupProcsState {
        /// Spec predicate for [`Self::is_empty`].
        pub open spec fn spec_is_empty(self) -> bool {
            self == CgroupProcsState::Empty
        }

        /// Return `true` if and only if zero live PIDs remain in `cgroup.procs`.
        #[inline]
        #[must_use]
        pub const fn is_empty(self) -> (out: bool)
            ensures
                out == self.spec_is_empty(),
        {
            matches!(self, Self::Empty)
        }
    }

    /// Formal proof that [`CgroupProcsState::Empty`] and
    /// [`CgroupProcsState::Populated`] partition all membership probe results.
    pub proof fn lemma_cgroup_procs_state_partition(state: CgroupProcsState)
        ensures
            state.spec_is_empty() <==> state == CgroupProcsState::Empty,
            !state.spec_is_empty() <==> state == CgroupProcsState::Populated,
    {
    }

    impl CgroupLeafState {
        /// Spec predicate for [`Self::is_active_containment`].
        pub open spec fn spec_is_active_containment(self) -> bool {
            self == CgroupLeafState::Attached || self == CgroupLeafState::KillSent
        }

        /// Spec predicate for [`Self::is_cleaned_up`].
        pub open spec fn spec_is_cleaned_up(self) -> bool {
            self == CgroupLeafState::CleanedUp
        }

        /// Return `true` when a child PID is actively contained in this leaf.
        #[inline]
        #[must_use]
        pub const fn is_active_containment(self) -> (out: bool)
            ensures
                out == self.spec_is_active_containment(),
        {
            matches!(self, Self::Attached | Self::KillSent)
        }

        /// Return `true` when the leaf directory has been removed.
        #[inline]
        #[must_use]
        pub const fn is_cleaned_up(self) -> (out: bool)
            ensures
                out == self.spec_is_cleaned_up(),
        {
            matches!(self, Self::CleanedUp)
        }
    }

    /// Formal proof that active containment and cleaned-up states are disjoint
    /// on [`CgroupLeafState`].
    pub proof fn lemma_cgroup_leaf_state_disjoint(state: CgroupLeafState)
        ensures
            !(state.spec_is_active_containment() && state.spec_is_cleaned_up()),
    {
    }

    /// Validated absolute delegated Linux cgroup v2 root directory path
    /// (`1..=4_096` printable UTF-8 bytes starting with `'/'` and containing no
    /// `..` parent-directory traversal components).
    #[derive(PartialEq, Eq, PartialOrd, Ord, Hash)]
    pub struct CgroupV2Root {
        inner: String,
    }

    #[cfg(verus_keep_ghost)]
    impl View for CgroupV2Root {
        type V = Seq<u8>;

        closed spec fn view(&self) -> Seq<u8> {
            vstd::utf8::encode_utf8(self.inner@)
        }
    }

    impl CgroupV2Root {
        #[verifier::type_invariant]
        closed spec fn inv(self) -> bool {
            let bytes = vstd::utf8::encode_utf8(self.inner@);
            1 <= bytes.len() && bytes.len() <= MAX_CGROUP_V2_ROOT_BYTES && bytes[0] == b'/'
        }

        /// Construct a [`CgroupV2Root`] from a validated [`RawCgroupV2Root`]
        /// after confirming the leading `'/'` invariant.
        fn from_raw_absolute(raw: RawCgroupV2Root) -> (out: Option<Self>)
            ensures
                match out {
                    Some(root) => {
                        root@ == raw@
                            && 1 <= root@.len()
                            && root@.len() <= MAX_CGROUP_V2_ROOT_BYTES
                            && root@[0] == b'/'
                    }
                    None => raw@[0] != b'/',
                },
        {
            let inner = raw.into_inner();
            let text: &str = inner.as_str();
            let bytes = text.as_bytes();
            if bytes[0] == b'/' {
                Some(Self { inner })
            } else {
                None
            }
        }

        /// Borrow the validated cgroup v2 root path as `&str`.
        #[inline]
        #[must_use]
        pub fn as_str(&self) -> (out: &str)
            ensures
                vstd::utf8::encode_utf8(out@) == self@,
                1 <= vstd::utf8::encode_utf8(out@).len(),
                vstd::utf8::encode_utf8(out@).len() <= MAX_CGROUP_V2_ROOT_BYTES,
                vstd::utf8::encode_utf8(out@)[0] == b'/',
        {
            proof {
                vstd::prelude::use_type_invariant(self);
            }
            self.inner.as_str()
        }
    }

    /// Validated single-component cgroup v2 leaf directory name
    /// (`1..=128` ASCII `[A-Za-z0-9._-]` bytes, never `.` or `..`).
    #[derive(PartialEq, Eq, PartialOrd, Ord, Hash)]
    pub struct CgroupLeafName {
        inner: String,
    }

    #[cfg(verus_keep_ghost)]
    impl View for CgroupLeafName {
        type V = Seq<u8>;

        closed spec fn view(&self) -> Seq<u8> {
            vstd::utf8::encode_utf8(self.inner@)
        }
    }

    impl CgroupLeafName {
        #[verifier::type_invariant]
        closed spec fn inv(self) -> bool {
            let bytes = vstd::utf8::encode_utf8(self.inner@);
            1 <= bytes.len()
                && bytes.len() <= MAX_CGROUP_LEAF_NAME_BYTES
                && (forall|i: int|
                    0 <= i < bytes.len() ==> spec_is_cgroup_leaf_byte(#[trigger] bytes[i]))
        }

        /// Construct a [`CgroupLeafName`] from a validated [`RawCgroupLeafName`]
        /// after verifying every byte satisfies [`spec_is_cgroup_leaf_byte`].
        fn from_raw_checked(raw: RawCgroupLeafName) -> (out: Option<Self>)
            ensures
                match out {
                    Some(name) => {
                        name@ == raw@
                            && 1 <= name@.len()
                            && name@.len() <= MAX_CGROUP_LEAF_NAME_BYTES
                            && (forall|i: int|
                                0 <= i < name@.len()
                                    ==> spec_is_cgroup_leaf_byte(#[trigger] name@[i]))
                    }
                    None => exists|i: int|
                        0 <= i < raw@.len()
                            && !spec_is_cgroup_leaf_byte(#[trigger] raw@[i]),
                },
        {
            let inner = raw.into_inner();
            let text: &str = inner.as_str();
            let bytes = text.as_bytes();
            let len = bytes.len();
            let mut idx: usize = 0;
            while idx < len
                invariant
                    0 <= idx <= len,
                    len == bytes@.len(),
                    bytes@ == vstd::utf8::encode_utf8(inner@),
                    bytes@ == raw@,
                    forall|j: int|
                        0 <= j < idx ==> spec_is_cgroup_leaf_byte(#[trigger] bytes@[j]),
                decreases len - idx,
            {
                if !is_cgroup_leaf_byte(bytes[idx]) {
                    proof {
                        assert(!spec_is_cgroup_leaf_byte(raw@[idx as int]));
                    }
                    return None;
                }
                idx += 1;
            }
            Some(Self { inner })
        }

        /// Borrow the validated cgroup leaf name as `&str`.
        #[inline]
        #[must_use]
        pub fn as_str(&self) -> (out: &str)
            ensures
                vstd::utf8::encode_utf8(out@) == self@,
                1 <= vstd::utf8::encode_utf8(out@).len(),
                vstd::utf8::encode_utf8(out@).len() <= MAX_CGROUP_LEAF_NAME_BYTES,
                forall|i: int|
                    0 <= i < vstd::utf8::encode_utf8(out@).len()
                        ==> spec_is_cgroup_leaf_byte(#[trigger] vstd::utf8::encode_utf8(out@)[i]),
        {
            proof {
                vstd::prelude::use_type_invariant(self);
            }
            self.inner.as_str()
        }
    }
}

impl Clone for CgroupV2Root {
    #[inline]
    fn clone(&self) -> Self {
        Self { inner: self.inner.clone() }
    }
}

impl CgroupV2Root {
    /// Validate `raw` and construct a [`CgroupV2Root`].
    ///
    /// # Errors
    ///
    /// Returns [`CgroupV2RootError`] when `raw` is empty, exceeds `4_096`
    /// bytes, contains control characters or newlines, does not start with
    /// `'/'`, or contains a `..` parent-directory traversal segment.
    pub fn try_new(raw: impl Into<String>) -> Result<Self, CgroupV2RootError> {
        let validated = RawCgroupV2Root::try_new(raw.into())
            .map_err(|err| CgroupV2RootError(err.to_string()))?;
        if Path::new(validated.as_str())
            .components()
            .any(|component| matches!(component, Component::ParentDir))
        {
            return Err(CgroupV2RootError(
                "cgroup v2 root path must not contain `..` parent traversal segments".to_owned(),
            ));
        }
        Self::from_raw_absolute(validated).ok_or_else(|| {
            CgroupV2RootError(
                "cgroup v2 root path must be an absolute path starting with `/`".to_owned(),
            )
        })
    }

    /// Borrow the validated cgroup v2 root as a [`Path`].
    #[inline]
    #[must_use]
    pub fn as_path(&self) -> &Path {
        Path::new(self.as_str())
    }
}

impl fmt::Debug for CgroupV2Root {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("CgroupV2Root").field(&self.as_str()).finish()
    }
}

impl fmt::Display for CgroupV2Root {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for CgroupV2Root {
    type Err = CgroupV2RootError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::try_new(s.to_owned())
    }
}

impl TryFrom<&str> for CgroupV2Root {
    type Error = CgroupV2RootError;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        Self::from_str(value)
    }
}

impl serde::Serialize for CgroupV2Root {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> serde::Deserialize<'de> for CgroupV2Root {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        Self::try_new(raw).map_err(serde::de::Error::custom)
    }
}

impl schemars::JsonSchema for CgroupV2Root {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        std::borrow::Cow::Borrowed("CgroupV2Root")
    }

    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        RawCgroupV2Root::json_schema(generator)
    }
}

impl Clone for CgroupLeafName {
    #[inline]
    fn clone(&self) -> Self {
        Self { inner: self.inner.clone() }
    }
}

impl CgroupLeafName {
    /// Validate `raw` and construct a [`CgroupLeafName`].
    ///
    /// # Errors
    ///
    /// Returns [`CgroupLeafNameError`] when `raw` is empty, exceeds `128`
    /// bytes, equals `.` or `..`, or contains bytes outside `[A-Za-z0-9._-]`.
    pub fn try_new(raw: impl Into<String>) -> Result<Self, CgroupLeafNameError> {
        let validated = RawCgroupLeafName::try_new(raw.into())
            .map_err(|err| CgroupLeafNameError(err.to_string()))?;
        if matches!(validated.as_str(), "." | "..") {
            return Err(CgroupLeafNameError("cgroup leaf name must not be `.` or `..`".to_owned()));
        }
        Self::from_raw_checked(validated).ok_or_else(|| {
            CgroupLeafNameError(
                "cgroup leaf name may contain only ASCII `[A-Za-z0-9._-]` bytes".to_owned(),
            )
        })
    }

    /// Construct a unique, guaranteed-valid [`CgroupLeafName`] for one spawned
    /// child under `parent_pid` and monotonic sequence counter `seq`.
    #[must_use]
    pub fn for_spawn(parent_pid: NonZeroU32, seq: u64) -> Self {
        Self { inner: format!("symbiote-p{}-{seq}", parent_pid.get()) }
    }
}

impl fmt::Debug for CgroupLeafName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("CgroupLeafName").field(&self.as_str()).finish()
    }
}

impl fmt::Display for CgroupLeafName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for CgroupLeafName {
    type Err = CgroupLeafNameError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::try_new(s.to_owned())
    }
}

impl TryFrom<&str> for CgroupLeafName {
    type Error = CgroupLeafNameError;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        Self::from_str(value)
    }
}

impl serde::Serialize for CgroupLeafName {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> serde::Deserialize<'de> for CgroupLeafName {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        Self::try_new(raw).map_err(serde::de::Error::custom)
    }
}

impl schemars::JsonSchema for CgroupLeafName {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        std::borrow::Cow::Borrowed("CgroupLeafName")
    }

    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        RawCgroupLeafName::json_schema(generator)
    }
}

/// Typed error returned by [`CgroupV2Leaf`] containment operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CgroupV2Error {
    /// Creating the leaf cgroup directory under the delegated root failed.
    CreateLeafFailed {
        /// Diagnostic failure detail.
        detail: String,
    },
    /// Delegated leaf does not expose both `cgroup.procs` and `cgroup.kill`.
    KillControlUnsupported {
        /// Diagnostic failure detail.
        detail: String,
    },
    /// Writing the child PID to `<leaf>/cgroup.procs` failed.
    AttachFailed {
        /// Diagnostic failure detail.
        detail: String,
    },
    /// Writing `1` to `<leaf>/cgroup.kill` failed.
    KillFailed {
        /// Diagnostic failure detail.
        detail: String,
    },
    /// Reading `<leaf>/cgroup.procs` failed.
    ProbeFailed {
        /// Diagnostic failure detail.
        detail: String,
    },
    /// Contents of `<leaf>/cgroup.procs` were not valid positive PID lines.
    MalformedProcs {
        /// Diagnostic failure detail.
        detail: String,
    },
    /// Removing the empty leaf cgroup directory failed.
    CleanupFailed {
        /// Diagnostic failure detail.
        detail: String,
    },
}

impl CgroupV2Error {
    /// Convert this typed cgroup v2 error into an [`io::Error`].
    #[must_use]
    pub fn into_io_error(self) -> io::Error {
        io::Error::other(self)
    }
}

impl fmt::Display for CgroupV2Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CreateLeafFailed { detail } => {
                write!(f, "failed to create cgroup v2 leaf directory: {detail}")
            }
            Self::KillControlUnsupported { detail } => {
                write!(f, "delegated cgroup v2 kill control unsupported: {detail}")
            }
            Self::AttachFailed { detail } => {
                write!(f, "failed to attach child PID to cgroup.procs: {detail}")
            }
            Self::KillFailed { detail } => {
                write!(f, "failed to trigger cgroup.kill: {detail}")
            }
            Self::ProbeFailed { detail } => {
                write!(f, "failed to read cgroup.procs: {detail}")
            }
            Self::MalformedProcs { detail } => {
                write!(f, "malformed cgroup.procs contents: {detail}")
            }
            Self::CleanupFailed { detail } => {
                write!(f, "failed to remove cgroup v2 leaf directory: {detail}")
            }
        }
    }
}

impl core::error::Error for CgroupV2Error {}

/// Injectable filesystem seam for Linux delegated cgroup v2 containment.
///
/// Restricts control-file access to the closed [`CgroupControlFile`] set
/// (`cgroup.procs` and `cgroup.kill`) so the complete cgroup v2 containment
/// state machine is deterministically verifiable on both macOS and Linux with
/// zero `unsafe` code.
pub trait CgroupV2Fs: Send + Sync {
    /// Create a dedicated leaf cgroup directory at `leaf_dir`.
    ///
    /// # Errors
    ///
    /// Returns [`io::Error`] if creating the directory fails.
    fn create_leaf_dir(&self, leaf_dir: &Path) -> io::Result<()>;

    /// Remove an empty leaf cgroup directory at `leaf_dir`.
    ///
    /// # Errors
    ///
    /// Returns [`io::Error`] if removing the directory fails.
    fn remove_leaf_dir(&self, leaf_dir: &Path) -> io::Result<()>;

    /// Return `true` when `file` exists inside `leaf_dir`.
    #[must_use]
    fn control_file_exists(&self, leaf_dir: &Path, file: CgroupControlFile) -> bool;

    /// Write `bytes` to `file` inside `leaf_dir`.
    ///
    /// # Errors
    ///
    /// Returns [`io::Error`] if writing the control file fails.
    fn write_control_file(
        &self,
        leaf_dir: &Path,
        file: CgroupControlFile,
        bytes: &[u8],
    ) -> io::Result<()>;

    /// Read the UTF-8 contents of `file` inside `leaf_dir`.
    ///
    /// # Errors
    ///
    /// Returns [`io::Error`] if reading the control file fails.
    fn read_control_file(&self, leaf_dir: &Path, file: CgroupControlFile) -> io::Result<String>;
}

/// Production [`CgroupV2Fs`] backed directly by [`std::fs`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct OsCgroupV2Fs;

impl OsCgroupV2Fs {
    /// Construct the production [`OsCgroupV2Fs`] port.
    #[inline]
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

impl CgroupV2Fs for OsCgroupV2Fs {
    fn create_leaf_dir(&self, leaf_dir: &Path) -> io::Result<()> {
        std::fs::create_dir(leaf_dir)
    }

    fn remove_leaf_dir(&self, leaf_dir: &Path) -> io::Result<()> {
        std::fs::remove_dir(leaf_dir)
    }

    fn control_file_exists(&self, leaf_dir: &Path, file: CgroupControlFile) -> bool {
        leaf_dir.join(file.as_str()).is_file()
    }

    fn write_control_file(
        &self,
        leaf_dir: &Path,
        file: CgroupControlFile,
        bytes: &[u8],
    ) -> io::Result<()> {
        std::fs::write(leaf_dir.join(file.as_str()), bytes)
    }

    fn read_control_file(&self, leaf_dir: &Path, file: CgroupControlFile) -> io::Result<String> {
        std::fs::read_to_string(leaf_dir.join(file.as_str()))
    }
}

/// Probe whether `root` exposes both `cgroup.procs` and `cgroup.kill` through `fs`.
#[must_use]
pub fn is_delegated_cgroup_v2_root_ready<F: CgroupV2Fs>(root: &CgroupV2Root, fs: &F) -> bool {
    let path = root.as_path();
    fs.control_file_exists(path, CgroupControlFile::Procs)
        && fs.control_file_exists(path, CgroupControlFile::Kill)
}

fn parse_cgroup_procs_state(contents: &str) -> Result<CgroupProcsState, CgroupV2Error> {
    let mut saw_pid = false;
    for raw_line in contents.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(pid) = trimmed.parse::<NonZeroU32>() else {
            return Err(CgroupV2Error::MalformedProcs {
                detail: format!("invalid PID entry `{trimmed}`"),
            });
        };
        let _ = pid;
        saw_pid = true;
    }
    if saw_pid { Ok(CgroupProcsState::Populated) } else { Ok(CgroupProcsState::Empty) }
}

/// Managed delegated Linux cgroup v2 leaf directory guarding one child process
/// subtree across `setsid()`.
///
/// Enforces capability verification (`cgroup.procs` and `cgroup.kill`) before
/// attaching any child PID, atomic termination via `cgroup.kill = 1`, exact
/// empty-`cgroup.procs` confirmation, and idempotent leaf directory removal.
pub struct CgroupV2Leaf<F: CgroupV2Fs> {
    fs: F,
    leaf_dir: PathBuf,
    state: CgroupLeafState,
}

impl<F: CgroupV2Fs> fmt::Debug for CgroupV2Leaf<F> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CgroupV2Leaf")
            .field("leaf_dir", &self.leaf_dir)
            .field("state", &self.state)
            .finish_non_exhaustive()
    }
}

impl<F: CgroupV2Fs> PartialEq for CgroupV2Leaf<F> {
    fn eq(&self, other: &Self) -> bool {
        self.leaf_dir == other.leaf_dir && self.state == other.state
    }
}

impl<F: CgroupV2Fs> Eq for CgroupV2Leaf<F> {}

impl<F: CgroupV2Fs> PartialOrd for CgroupV2Leaf<F> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl<F: CgroupV2Fs> Ord for CgroupV2Leaf<F> {
    fn cmp(&self, other: &Self) -> Ordering {
        self.leaf_dir.cmp(&other.leaf_dir).then_with(|| self.state.cmp(&other.state))
    }
}

impl<F: CgroupV2Fs> Hash for CgroupV2Leaf<F> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.leaf_dir.hash(state);
        self.state.hash(state);
    }
}

impl<F: CgroupV2Fs> CgroupV2Leaf<F> {
    /// Create a fresh leaf cgroup directory under `root` and verify that both
    /// `cgroup.procs` and `cgroup.kill` exist before returning.
    ///
    /// If either control file is missing, removes the leaf directory and fails
    /// closed with [`CgroupV2Error::KillControlUnsupported`].
    ///
    /// # Errors
    ///
    /// Returns [`CgroupV2Error::CreateLeafFailed`] if creating the leaf
    /// directory fails, or [`CgroupV2Error::KillControlUnsupported`] if
    /// `cgroup.procs` or `cgroup.kill` is absent.
    pub fn prepare(
        root: &CgroupV2Root,
        leaf_name: &CgroupLeafName,
        fs: F,
    ) -> Result<Self, CgroupV2Error> {
        let leaf_dir = root.as_path().join(leaf_name.as_str());
        fs.create_leaf_dir(&leaf_dir)
            .map_err(|err| CgroupV2Error::CreateLeafFailed { detail: err.to_string() })?;
        let has_procs = fs.control_file_exists(&leaf_dir, CgroupControlFile::Procs);
        let has_kill = fs.control_file_exists(&leaf_dir, CgroupControlFile::Kill);
        if !has_procs || !has_kill {
            drop(fs.remove_leaf_dir(&leaf_dir));
            return Err(CgroupV2Error::KillControlUnsupported {
                detail: "leaf cgroup missing cgroup.procs or cgroup.kill".to_owned(),
            });
        }
        Ok(Self { fs, leaf_dir, state: CgroupLeafState::Prepared })
    }

    /// Attach `pid` into `<leaf>/cgroup.procs`.
    ///
    /// On write failure, removes the leaf directory and transitions to
    /// [`CgroupLeafState::CleanedUp`] so no orphaned directory remains.
    ///
    /// # Errors
    ///
    /// Returns [`CgroupV2Error::AttachFailed`] if the leaf is not in
    /// [`CgroupLeafState::Prepared`] or writing `cgroup.procs` fails.
    pub fn attach_pid(&mut self, pid: NonZeroU32) -> Result<(), CgroupV2Error> {
        if self.state != CgroupLeafState::Prepared {
            return Err(CgroupV2Error::AttachFailed {
                detail: format!("cannot attach PID in state `{}`", self.state.as_str()),
            });
        }
        let payload = format!("{}\n", pid.get());
        if let Err(err) =
            self.fs.write_control_file(&self.leaf_dir, CgroupControlFile::Procs, payload.as_bytes())
        {
            drop(self.fs.remove_leaf_dir(&self.leaf_dir));
            self.state = CgroupLeafState::CleanedUp;
            return Err(CgroupV2Error::AttachFailed { detail: err.to_string() });
        }
        self.state = CgroupLeafState::Attached;
        Ok(())
    }

    /// Atomically terminate every process in the leaf cgroup (including
    /// `setsid()` descendants) by writing `1` to `<leaf>/cgroup.kill`.
    ///
    /// Idempotent once [`CgroupLeafState::CleanedUp`] is reached.
    ///
    /// # Errors
    ///
    /// Returns [`CgroupV2Error::KillFailed`] if writing `cgroup.kill` fails.
    pub fn kill_cgroup(&mut self) -> Result<(), CgroupV2Error> {
        if self.state.is_cleaned_up() {
            return Ok(());
        }
        self.fs
            .write_control_file(&self.leaf_dir, CgroupControlFile::Kill, b"1\n")
            .map_err(|err| CgroupV2Error::KillFailed { detail: err.to_string() })?;
        self.state = CgroupLeafState::KillSent;
        Ok(())
    }

    /// Probe whether `<leaf>/cgroup.procs` is completely empty.
    ///
    /// # Errors
    ///
    /// Returns [`CgroupV2Error::ProbeFailed`] if reading `cgroup.procs` fails,
    /// or [`CgroupV2Error::MalformedProcs`] if any non-empty line is not a
    /// valid positive PID.
    pub fn probe_empty(&self) -> Result<CgroupProcsState, CgroupV2Error> {
        if self.state.is_cleaned_up() {
            return Ok(CgroupProcsState::Empty);
        }
        let contents = self
            .fs
            .read_control_file(&self.leaf_dir, CgroupControlFile::Procs)
            .map_err(|err| CgroupV2Error::ProbeFailed { detail: err.to_string() })?;
        parse_cgroup_procs_state(&contents)
    }

    /// Remove the empty leaf cgroup directory idempotently.
    ///
    /// Treats `ErrorKind::NotFound` as already removed and fails closed on any
    /// other error (such as `EBUSY` while processes still populate the leaf).
    ///
    /// # Errors
    ///
    /// Returns [`CgroupV2Error::CleanupFailed`] if removing the leaf directory
    /// fails with an error other than `NotFound`.
    pub fn cleanup_leaf(&mut self) -> Result<(), CgroupV2Error> {
        if self.state.is_cleaned_up() {
            return Ok(());
        }
        match self.fs.remove_leaf_dir(&self.leaf_dir) {
            Ok(()) => {
                self.state = CgroupLeafState::CleanedUp;
                Ok(())
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                self.state = CgroupLeafState::CleanedUp;
                Ok(())
            }
            Err(err) => Err(CgroupV2Error::CleanupFailed { detail: err.to_string() }),
        }
    }

    /// Return the current [`CgroupLeafState`].
    #[inline]
    #[must_use]
    pub const fn state(&self) -> CgroupLeafState {
        self.state
    }

    /// Borrow the leaf cgroup directory path.
    #[inline]
    #[must_use]
    pub fn leaf_dir(&self) -> &Path {
        &self.leaf_dir
    }

    /// Return [`ContainmentTier::FullContainment`] while a child PID is
    /// actively attached to this leaf, or [`ContainmentTier::ProcessGroupOnly`]
    /// before attachment or after teardown.
    #[inline]
    #[must_use]
    pub const fn containment_tier(&self) -> ContainmentTier {
        if self.state.is_active_containment() {
            ContainmentTier::FullContainment
        } else {
            ContainmentTier::ProcessGroupOnly
        }
    }
}

impl<F: CgroupV2Fs> Drop for CgroupV2Leaf<F> {
    fn drop(&mut self) {
        match self.state {
            CgroupLeafState::CleanedUp => {}
            CgroupLeafState::Prepared => {
                drop(self.fs.remove_leaf_dir(&self.leaf_dir));
                self.state = CgroupLeafState::CleanedUp;
            }
            CgroupLeafState::Attached | CgroupLeafState::KillSent => {
                drop(self.fs.write_control_file(&self.leaf_dir, CgroupControlFile::Kill, b"1\n"));
                drop(self.fs.remove_leaf_dir(&self.leaf_dir));
                self.state = CgroupLeafState::CleanedUp;
            }
        }
    }
}

#[cfg(target_os = "linux")]
static OS_CGROUP_LEAF_SEQ: AtomicU64 = AtomicU64::new(0);

#[cfg(target_os = "linux")]
pub(crate) fn is_os_cgroup_v2_root_ready(root: &CgroupV2Root) -> bool {
    is_delegated_cgroup_v2_root_ready(root, &OsCgroupV2Fs::new())
}

#[cfg(target_os = "linux")]
pub(crate) fn prepare_os_cgroup_leaf(root: &CgroupV2Root) -> Option<CgroupV2Leaf<OsCgroupV2Fs>> {
    let parent_pid = NonZeroU32::new(std::process::id())?;
    let seq = OS_CGROUP_LEAF_SEQ.fetch_add(1, AtomicOrdering::Relaxed);
    let leaf_name = CgroupLeafName::for_spawn(parent_pid, seq);
    CgroupV2Leaf::prepare(root, &leaf_name, OsCgroupV2Fs::new()).ok()
}

#[cfg(test)]
mod tests {
    use core::num::NonZeroU32;
    use core::str::FromStr;
    use std::collections::{BTreeMap, VecDeque};
    use std::io;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};

    use verin::ClosedSet as _;

    use super::{
        CgroupControlFile, CgroupLeafName, CgroupLeafState, CgroupProcsState, CgroupV2Error,
        CgroupV2Fs, CgroupV2Leaf, CgroupV2Root, MAX_CGROUP_LEAF_NAME_BYTES,
        MAX_CGROUP_V2_ROOT_BYTES, OsCgroupV2Fs, is_delegated_cgroup_v2_root_ready,
    };
    use crate::runner::ContainmentTier;

    #[derive(Debug, Default, Clone, Copy)]
    struct ControlPresence {
        procs: bool,
        kill: bool,
    }

    #[derive(Debug, Default)]
    struct MockFsState {
        root: ControlPresence,
        leaf: ControlPresence,
        create_err: Option<String>,
        attach_err: Option<String>,
        kill_err: Option<String>,
        probe_responses: VecDeque<Result<String, String>>,
        remove_outcomes: VecDeque<Result<(), io::ErrorKind>>,
        dirs: BTreeMap<PathBuf, Vec<String>>,
        kill_writes: usize,
        remove_calls: usize,
    }

    #[derive(Debug, Clone)]
    struct MockCgroupV2Fs {
        state: Arc<Mutex<MockFsState>>,
    }

    impl MockCgroupV2Fs {
        fn new_ready() -> Self {
            Self {
                state: Arc::new(Mutex::new(MockFsState {
                    root: ControlPresence { procs: true, kill: true },
                    leaf: ControlPresence { procs: true, kill: true },
                    ..MockFsState::default()
                })),
            }
        }

        fn with_state<Out>(&self, f: impl FnOnce(&mut MockFsState) -> Out) -> Option<Out> {
            self.state.lock().ok().map(|mut guard| f(&mut guard))
        }
    }

    impl CgroupV2Fs for MockCgroupV2Fs {
        fn create_leaf_dir(&self, leaf_dir: &Path) -> io::Result<()> {
            let mut guard =
                self.state.lock().map_err(|_| io::Error::other("mock cgroup lock poisoned"))?;
            if let Some(detail) = guard.create_err.take() {
                return Err(io::Error::other(detail));
            }
            drop(guard.dirs.insert(leaf_dir.to_path_buf(), Vec::new()));
            Ok(())
        }

        fn remove_leaf_dir(&self, leaf_dir: &Path) -> io::Result<()> {
            let mut guard =
                self.state.lock().map_err(|_| io::Error::other("mock cgroup lock poisoned"))?;
            guard.remove_calls += 1;
            if let Some(outcome) = guard.remove_outcomes.pop_front() {
                return match outcome {
                    Ok(()) => {
                        drop(guard.dirs.remove(leaf_dir));
                        Ok(())
                    }
                    Err(kind) => Err(io::Error::new(kind, "injected remove failure")),
                };
            }
            if guard.dirs.remove(leaf_dir).is_some() {
                Ok(())
            } else {
                Err(io::Error::new(io::ErrorKind::NotFound, "leaf dir absent"))
            }
        }

        fn control_file_exists(&self, leaf_dir: &Path, file: CgroupControlFile) -> bool {
            let Ok(guard) = self.state.lock() else {
                return false;
            };
            let is_leaf = guard.dirs.contains_key(leaf_dir);
            let presence = if is_leaf { guard.leaf } else { guard.root };
            match file {
                CgroupControlFile::Procs => presence.procs,
                CgroupControlFile::Kill => presence.kill,
            }
        }

        fn write_control_file(
            &self,
            leaf_dir: &Path,
            file: CgroupControlFile,
            bytes: &[u8],
        ) -> io::Result<()> {
            let mut guard =
                self.state.lock().map_err(|_| io::Error::other("mock cgroup lock poisoned"))?;
            match file {
                CgroupControlFile::Procs => {
                    if let Some(detail) = guard.attach_err.take() {
                        return Err(io::Error::other(detail));
                    }
                    let text = core::str::from_utf8(bytes)
                        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
                    if let Some(entries) = guard.dirs.get_mut(leaf_dir) {
                        entries.push(text.trim().to_owned());
                    }
                    Ok(())
                }
                CgroupControlFile::Kill => {
                    if let Some(detail) = guard.kill_err.take() {
                        return Err(io::Error::other(detail));
                    }
                    guard.kill_writes += 1;
                    if let Some(entries) = guard.dirs.get_mut(leaf_dir) {
                        entries.clear();
                    }
                    Ok(())
                }
            }
        }

        fn read_control_file(
            &self,
            leaf_dir: &Path,
            file: CgroupControlFile,
        ) -> io::Result<String> {
            let mut guard =
                self.state.lock().map_err(|_| io::Error::other("mock cgroup lock poisoned"))?;
            if file == CgroupControlFile::Procs
                && let Some(response) = guard.probe_responses.pop_front()
            {
                return response.map_err(io::Error::other);
            }
            let entries = guard.dirs.get(leaf_dir).cloned().unwrap_or_default();
            Ok(entries.join("\n"))
        }
    }

    static TEMP_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

    struct TempCgroupDir(PathBuf);

    impl TempCgroupDir {
        fn new() -> Option<Self> {
            let pid = std::process::id();
            for _ in 0..32 {
                let seq = TEMP_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
                let path = std::env::temp_dir().join(format!("symbiote-cgroup-test-{pid}-{seq}"));
                if std::fs::create_dir(&path).is_ok() {
                    return Some(Self(path));
                }
            }
            None
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempCgroupDir {
        fn drop(&mut self) {
            drop(std::fs::remove_dir_all(&self.0));
        }
    }

    mod cgroup_control_file {
        use super::*;

        #[test]
        fn round_trips_closed_wire_names_and_schema() {
            assert_eq!(CgroupControlFile::COUNT, 2);
            assert_eq!(
                CgroupControlFile::members(),
                &[CgroupControlFile::Procs, CgroupControlFile::Kill]
            );
            assert_eq!(CgroupControlFile::Procs.as_str(), "cgroup.procs");
            assert_eq!(CgroupControlFile::Kill.as_str(), "cgroup.kill");
            for (idx, &file) in CgroupControlFile::members().iter().enumerate() {
                assert_eq!(file.index(), idx);
                assert_eq!(CgroupControlFile::parse(file.as_str()), Ok(file));
            }
            assert!(schemars::schema_for!(CgroupControlFile).as_object().is_some());
        }
    }

    mod cgroup_procs_state {
        use super::*;

        mod is_empty {
            use super::*;

            #[test]
            fn classifies_empty_and_populated_states() {
                assert_eq!(CgroupProcsState::COUNT, 2);
                assert!(CgroupProcsState::Empty.is_empty());
                assert!(!CgroupProcsState::Populated.is_empty());
                for (idx, &state) in CgroupProcsState::members().iter().enumerate() {
                    assert_eq!(state.index(), idx);
                    assert_eq!(CgroupProcsState::parse(state.as_str()), Ok(state));
                }
            }
        }
    }

    mod cgroup_leaf_state {
        use super::*;

        mod is_active_containment {
            use super::*;

            #[test]
            fn returns_true_only_for_attached_and_kill_sent() {
                assert_eq!(CgroupLeafState::COUNT, 4);
                assert!(!CgroupLeafState::Prepared.is_active_containment());
                assert!(CgroupLeafState::Attached.is_active_containment());
                assert!(CgroupLeafState::KillSent.is_active_containment());
                assert!(!CgroupLeafState::CleanedUp.is_active_containment());
            }
        }

        mod is_cleaned_up {
            use super::*;

            #[test]
            fn returns_true_only_for_cleaned_up() {
                assert!(!CgroupLeafState::Prepared.is_cleaned_up());
                assert!(!CgroupLeafState::Attached.is_cleaned_up());
                assert!(!CgroupLeafState::KillSent.is_cleaned_up());
                assert!(CgroupLeafState::CleanedUp.is_cleaned_up());
            }
        }
    }

    mod cgroup_v2_root {
        use super::*;

        mod try_new {
            use super::*;

            #[test]
            fn accepts_valid_absolute_paths_and_rejects_relative_or_traversal_paths() {
                let valid = CgroupV2Root::try_new("  /sys/fs/cgroup/symbiote.slice  ");
                assert!(valid.is_ok());
                if let Ok(root) = valid {
                    assert_eq!(root.as_str(), "/sys/fs/cgroup/symbiote.slice");
                    assert_eq!(root.as_path(), Path::new("/sys/fs/cgroup/symbiote.slice"));
                    assert_eq!(root.to_string(), "/sys/fs/cgroup/symbiote.slice");
                    assert!(format!("{root:?}").contains("CgroupV2Root"));
                    assert_eq!(root.clone(), root);
                    assert_eq!(
                        CgroupV2Root::from_str("/sys/fs/cgroup/symbiote.slice"),
                        Ok(root.clone())
                    );
                    assert_eq!(
                        CgroupV2Root::try_from("/sys/fs/cgroup/symbiote.slice"),
                        Ok(root.clone())
                    );
                    let encoded = serde_json::to_string(&root).ok();
                    assert_eq!(
                        encoded
                            .as_deref()
                            .and_then(|s| serde_json::from_str::<CgroupV2Root>(s).ok()),
                        Some(root)
                    );
                }

                let relative = CgroupV2Root::try_new("sys/fs/cgroup");
                assert!(relative.is_err());
                if let Err(err) = relative {
                    assert!(err.to_string().contains("absolute"));
                    let dyn_err: &dyn core::error::Error = &err;
                    assert_eq!(dyn_err.to_string(), err.to_string());
                }

                let traversal = CgroupV2Root::try_new("/sys/fs/cgroup/../escape");
                assert!(traversal.is_err());

                let empty = CgroupV2Root::try_new("   ");
                assert!(empty.is_err());

                let oversized = format!("/{}", "a".repeat(MAX_CGROUP_V2_ROOT_BYTES));
                assert!(CgroupV2Root::try_new(oversized).is_err());

                assert!(serde_json::from_str::<CgroupV2Root>("\"relative/path\"").is_err());
                assert!(schemars::schema_for!(CgroupV2Root).as_object().is_some());
            }
        }

        mod as_str {
            use super::*;

            #[test]
            fn borrows_normalized_root_path() {
                let root = CgroupV2Root::try_new("/sys/fs/cgroup/work");
                assert_eq!(
                    root.as_ref().ok().map(CgroupV2Root::as_str),
                    Some("/sys/fs/cgroup/work")
                );
            }
        }

        mod as_path {
            use super::*;

            #[test]
            fn borrows_path_matching_as_str() {
                let root = CgroupV2Root::try_new("/sys/fs/cgroup/work");
                assert_eq!(
                    root.as_ref().ok().map(CgroupV2Root::as_path),
                    Some(Path::new("/sys/fs/cgroup/work"))
                );
            }
        }
    }

    mod cgroup_leaf_name {
        use super::*;

        mod try_new {
            use super::*;

            #[test]
            fn accepts_safe_names_and_rejects_separators_or_dot_entries() {
                let valid = CgroupLeafName::try_new("  symbiote-leaf_01.scope  ");
                assert!(valid.is_ok());
                if let Ok(name) = valid {
                    assert_eq!(name.as_str(), "symbiote-leaf_01.scope");
                    assert_eq!(name.to_string(), "symbiote-leaf_01.scope");
                    assert!(format!("{name:?}").contains("CgroupLeafName"));
                    assert_eq!(name.clone(), name);
                    assert_eq!(
                        CgroupLeafName::from_str("symbiote-leaf_01.scope"),
                        Ok(name.clone())
                    );
                    assert_eq!(
                        CgroupLeafName::try_from("symbiote-leaf_01.scope"),
                        Ok(name.clone())
                    );
                    let encoded = serde_json::to_string(&name).ok();
                    assert_eq!(
                        encoded
                            .as_deref()
                            .and_then(|s| serde_json::from_str::<CgroupLeafName>(s).ok()),
                        Some(name)
                    );
                }

                for invalid in ["", ".", "..", "nested/leaf", "bad name", "a:b"] {
                    let res = CgroupLeafName::try_new(invalid);
                    assert!(res.is_err(), "expected invalid leaf `{invalid}`");
                    if let Err(err) = res {
                        assert_ne!(err.to_string(), "");
                        let dyn_err: &dyn core::error::Error = &err;
                        assert_eq!(dyn_err.to_string(), err.to_string());
                    }
                }
                assert!(
                    CgroupLeafName::try_new("a".repeat(MAX_CGROUP_LEAF_NAME_BYTES + 1)).is_err()
                );
                assert!(serde_json::from_str::<CgroupLeafName>("\"..\"").is_err());
                assert!(schemars::schema_for!(CgroupLeafName).as_object().is_some());
            }
        }

        mod for_spawn {
            use super::*;

            #[test]
            fn formats_deterministic_valid_leaf_name() {
                let pid = NonZeroU32::new(42);
                assert!(pid.is_some());
                if let Some(pid) = pid {
                    let name = CgroupLeafName::for_spawn(pid, 7);
                    assert_eq!(name.as_str(), "symbiote-p42-7");
                    assert_eq!(CgroupLeafName::try_new(name.as_str()), Ok(name));
                }
            }
        }

        mod as_str {
            use super::*;

            #[test]
            fn borrows_validated_leaf_name() {
                let name = CgroupLeafName::try_new("leaf-1");
                assert_eq!(name.as_ref().ok().map(CgroupLeafName::as_str), Some("leaf-1"));
            }
        }
    }

    mod cgroup_v2_error {
        use super::*;

        mod into_io_error {
            use super::*;

            #[test]
            fn displays_and_converts_every_error_variant() {
                let variants = [
                    CgroupV2Error::CreateLeafFailed { detail: "eacces".to_owned() },
                    CgroupV2Error::KillControlUnsupported { detail: "missing kill".to_owned() },
                    CgroupV2Error::AttachFailed { detail: "esrch".to_owned() },
                    CgroupV2Error::KillFailed { detail: "eperm".to_owned() },
                    CgroupV2Error::ProbeFailed { detail: "eio".to_owned() },
                    CgroupV2Error::MalformedProcs { detail: "bad pid".to_owned() },
                    CgroupV2Error::CleanupFailed { detail: "ebusy".to_owned() },
                ];
                for err in variants {
                    let msg = err.to_string();
                    assert_ne!(msg, "");
                    let dyn_err: &dyn core::error::Error = &err;
                    assert_eq!(dyn_err.to_string(), msg);
                    let io_err = err.into_io_error();
                    assert_eq!(io_err.kind(), io::ErrorKind::Other);
                    assert_eq!(io_err.to_string(), msg);
                }
            }
        }
    }

    mod os_cgroup_v2_fs {
        use super::*;

        mod new {
            use super::*;

            #[test]
            fn performs_real_temp_dir_lifecycle_without_unsafe() {
                let fs = OsCgroupV2Fs::new();
                assert_eq!(fs, OsCgroupV2Fs);
                let Some(temp) = TempCgroupDir::new() else {
                    return;
                };
                let leaf = temp.path().join("leaf-os");
                assert!(fs.create_leaf_dir(&leaf).is_ok());
                assert!(!fs.control_file_exists(&leaf, CgroupControlFile::Procs));
                assert!(!fs.control_file_exists(&leaf, CgroupControlFile::Kill));
                assert!(fs.write_control_file(&leaf, CgroupControlFile::Procs, b"123\n").is_ok());
                assert!(fs.write_control_file(&leaf, CgroupControlFile::Kill, b"1\n").is_ok());
                assert!(fs.control_file_exists(&leaf, CgroupControlFile::Procs));
                assert!(fs.control_file_exists(&leaf, CgroupControlFile::Kill));
                assert_eq!(
                    fs.read_control_file(&leaf, CgroupControlFile::Procs).ok().as_deref(),
                    Some("123\n")
                );
                drop(std::fs::remove_file(leaf.join("cgroup.procs")));
                drop(std::fs::remove_file(leaf.join("cgroup.kill")));
                assert!(fs.remove_leaf_dir(&leaf).is_ok());
            }
        }
    }

    mod is_delegated_cgroup_v2_root_ready {
        use super::*;

        #[test]
        fn requires_both_procs_and_kill_control_files() {
            let Ok(root) = CgroupV2Root::try_new("/sys/fs/cgroup/symbiote") else {
                return;
            };
            let fs = MockCgroupV2Fs::new_ready();
            assert!(is_delegated_cgroup_v2_root_ready(&root, &fs));

            let _ = fs.with_state(|s| s.root.kill = false);
            assert!(!is_delegated_cgroup_v2_root_ready(&root, &fs));

            let _ = fs.with_state(|s| {
                s.root.kill = true;
                s.root.procs = false;
            });
            assert!(!is_delegated_cgroup_v2_root_ready(&root, &fs));
        }
    }

    mod cgroup_v2_leaf {
        use super::*;

        fn sample_root_and_leaf() -> Option<(CgroupV2Root, CgroupLeafName)> {
            let root = CgroupV2Root::try_new("/sys/fs/cgroup/symbiote").ok()?;
            let name = CgroupLeafName::try_new("leaf-1").ok()?;
            Some((root, name))
        }

        mod prepare {
            use super::*;

            #[test]
            fn verifies_procs_and_kill_support_and_cleans_up_on_missing_control_files() {
                let Some((root, name)) = sample_root_and_leaf() else {
                    return;
                };

                let fs_ok = MockCgroupV2Fs::new_ready();
                let prepared = CgroupV2Leaf::prepare(&root, &name, fs_ok.clone());
                assert!(prepared.is_ok());
                if let Ok(leaf) = prepared {
                    assert_eq!(leaf.state(), CgroupLeafState::Prepared);
                    assert_eq!(leaf.leaf_dir(), Path::new("/sys/fs/cgroup/symbiote/leaf-1"));
                    assert_eq!(leaf.containment_tier(), ContainmentTier::ProcessGroupOnly);
                    assert!(format!("{leaf:?}").contains("CgroupV2Leaf"));
                    drop(leaf);
                    assert_eq!(fs_ok.with_state(|s| s.remove_calls), Some(1));
                }

                let fs_create_err = MockCgroupV2Fs::new_ready();
                let _ = fs_create_err.with_state(|s| s.create_err = Some("eacces".to_owned()));
                assert!(matches!(
                    CgroupV2Leaf::prepare(&root, &name, fs_create_err),
                    Err(CgroupV2Error::CreateLeafFailed { .. })
                ));

                let fs_no_kill = MockCgroupV2Fs::new_ready();
                let _ = fs_no_kill.with_state(|s| s.leaf.kill = false);
                assert!(matches!(
                    CgroupV2Leaf::prepare(&root, &name, fs_no_kill.clone()),
                    Err(CgroupV2Error::KillControlUnsupported { .. })
                ));
                assert_eq!(fs_no_kill.with_state(|s| s.remove_calls), Some(1));

                let fs_no_procs = MockCgroupV2Fs::new_ready();
                let _ = fs_no_procs.with_state(|s| s.leaf.procs = false);
                assert!(matches!(
                    CgroupV2Leaf::prepare(&root, &name, fs_no_procs.clone()),
                    Err(CgroupV2Error::KillControlUnsupported { .. })
                ));
                assert_eq!(fs_no_procs.with_state(|s| s.remove_calls), Some(1));
            }
        }

        mod attach_pid {
            use super::*;

            #[test]
            fn attaches_once_rejects_reattach_and_cleans_up_on_write_failure() {
                let Some((root, name)) = sample_root_and_leaf() else {
                    return;
                };
                let Some(pid) = NonZeroU32::new(4242) else {
                    return;
                };

                let fs = MockCgroupV2Fs::new_ready();
                let Ok(mut leaf) = CgroupV2Leaf::prepare(&root, &name, fs.clone()) else {
                    return;
                };
                assert_eq!(leaf.attach_pid(pid), Ok(()));
                assert_eq!(leaf.state(), CgroupLeafState::Attached);
                assert_eq!(leaf.containment_tier(), ContainmentTier::FullContainment);
                assert!(matches!(leaf.attach_pid(pid), Err(CgroupV2Error::AttachFailed { .. })));
                drop(leaf);
                assert_eq!(fs.with_state(|s| s.kill_writes), Some(1));
                assert_eq!(fs.with_state(|s| s.remove_calls), Some(1));

                let fs_err = MockCgroupV2Fs::new_ready();
                let _ = fs_err.with_state(|s| s.attach_err = Some("eperm".to_owned()));
                let Ok(mut failed_leaf) = CgroupV2Leaf::prepare(&root, &name, fs_err.clone())
                else {
                    return;
                };
                assert!(matches!(
                    failed_leaf.attach_pid(pid),
                    Err(CgroupV2Error::AttachFailed { .. })
                ));
                assert_eq!(failed_leaf.state(), CgroupLeafState::CleanedUp);
                assert_eq!(failed_leaf.containment_tier(), ContainmentTier::ProcessGroupOnly);
                assert_eq!(fs_err.with_state(|s| s.remove_calls), Some(1));
            }
        }

        mod kill_cgroup {
            use super::*;

            #[test]
            fn triggers_atomic_kill_propagates_errors_and_is_idempotent_after_cleanup() {
                let Some((root, name)) = sample_root_and_leaf() else {
                    return;
                };
                let Some(pid) = NonZeroU32::new(1001) else {
                    return;
                };

                let fs = MockCgroupV2Fs::new_ready();
                let Ok(mut leaf) = CgroupV2Leaf::prepare(&root, &name, fs.clone()) else {
                    return;
                };
                assert_eq!(leaf.attach_pid(pid), Ok(()));
                let _ = fs.with_state(|s| s.kill_err = Some("transient eio".to_owned()));
                assert!(matches!(leaf.kill_cgroup(), Err(CgroupV2Error::KillFailed { .. })));
                assert_eq!(leaf.state(), CgroupLeafState::Attached);

                assert_eq!(leaf.kill_cgroup(), Ok(()));
                assert_eq!(leaf.state(), CgroupLeafState::KillSent);
                assert_eq!(leaf.containment_tier(), ContainmentTier::FullContainment);

                // Drop while in KillSent also issues cleanup safely.
                let Ok(mut kill_sent_drop) = CgroupV2Leaf::prepare(&root, &name, fs.clone()) else {
                    return;
                };
                assert_eq!(kill_sent_drop.attach_pid(pid), Ok(()));
                assert_eq!(kill_sent_drop.kill_cgroup(), Ok(()));
                drop(kill_sent_drop);

                assert_eq!(leaf.cleanup_leaf(), Ok(()));
                assert_eq!(leaf.kill_cgroup(), Ok(()));
            }
        }

        mod probe_empty {
            use super::*;

            #[test]
            fn distinguishes_populated_empty_errors_and_malformed_procs() {
                let Some((root, name)) = sample_root_and_leaf() else {
                    return;
                };
                let Some(pid) = NonZeroU32::new(9001) else {
                    return;
                };

                let fs = MockCgroupV2Fs::new_ready();
                let Ok(mut leaf) = CgroupV2Leaf::prepare(&root, &name, fs.clone()) else {
                    return;
                };
                assert_eq!(leaf.attach_pid(pid), Ok(()));
                assert_eq!(leaf.probe_empty(), Ok(CgroupProcsState::Populated));

                let _ = fs.with_state(|s| {
                    s.probe_responses.push_back(Ok("\n  123 \n\n456\n".to_owned()));
                    s.probe_responses.push_back(Ok("  \n\t\n".to_owned()));
                    s.probe_responses.push_back(Ok("not-a-pid\n".to_owned()));
                    s.probe_responses.push_back(Ok("0\n".to_owned()));
                    s.probe_responses.push_back(Err("read failed".to_owned()));
                });
                assert_eq!(leaf.probe_empty(), Ok(CgroupProcsState::Populated));
                assert_eq!(leaf.probe_empty(), Ok(CgroupProcsState::Empty));
                assert!(matches!(leaf.probe_empty(), Err(CgroupV2Error::MalformedProcs { .. })));
                assert!(matches!(leaf.probe_empty(), Err(CgroupV2Error::MalformedProcs { .. })));
                assert!(matches!(leaf.probe_empty(), Err(CgroupV2Error::ProbeFailed { .. })));

                assert_eq!(leaf.kill_cgroup(), Ok(()));
                assert_eq!(leaf.probe_empty(), Ok(CgroupProcsState::Empty));
                assert_eq!(leaf.cleanup_leaf(), Ok(()));
                assert_eq!(leaf.probe_empty(), Ok(CgroupProcsState::Empty));
            }
        }

        mod cleanup_leaf {
            use super::*;

            #[test]
            fn handles_ok_not_found_busy_and_idempotent_cleanup() {
                let Some((root, name)) = sample_root_and_leaf() else {
                    return;
                };
                let fs = MockCgroupV2Fs::new_ready();
                let _ = fs.with_state(|s| {
                    s.remove_outcomes.push_back(Err(io::ErrorKind::ResourceBusy));
                    s.remove_outcomes.push_back(Err(io::ErrorKind::NotFound));
                });
                let Ok(mut leaf) = CgroupV2Leaf::prepare(&root, &name, fs.clone()) else {
                    return;
                };
                assert!(matches!(leaf.cleanup_leaf(), Err(CgroupV2Error::CleanupFailed { .. })));
                assert_eq!(leaf.state(), CgroupLeafState::Prepared);

                assert_eq!(leaf.cleanup_leaf(), Ok(()));
                assert_eq!(leaf.state(), CgroupLeafState::CleanedUp);
                assert_eq!(leaf.cleanup_leaf(), Ok(()));

                // Exercise comparison & hashing traits on CgroupV2Leaf.
                let Ok(mut leaf_a) = CgroupV2Leaf::prepare(&root, &name, fs.clone()) else {
                    return;
                };
                let Ok(leaf_a_same) = CgroupV2Leaf::prepare(&root, &name, fs.clone()) else {
                    return;
                };
                assert_eq!(leaf_a, leaf_a_same);
                assert_eq!(leaf_a.cleanup_leaf(), Ok(()));
                assert_ne!(leaf_a, leaf_a_same);
                let Ok(name_b) = CgroupLeafName::try_new("leaf-2") else {
                    return;
                };
                let Ok(leaf_b) = CgroupV2Leaf::prepare(&root, &name_b, fs) else {
                    return;
                };
                assert!(leaf_a < leaf_b);
                assert_eq!(leaf_a.partial_cmp(&leaf_b), Some(core::cmp::Ordering::Less));
                assert_ne!(leaf_a, leaf_b);
                let hash_of = |leaf: &CgroupV2Leaf<MockCgroupV2Fs>| {
                    use core::hash::{Hash as _, Hasher as _};
                    let mut hasher = std::collections::hash_map::DefaultHasher::new();
                    leaf.hash(&mut hasher);
                    hasher.finish()
                };
                assert_eq!(hash_of(&leaf_a), hash_of(&leaf_a));
                assert_ne!(hash_of(&leaf_a), hash_of(&leaf_b));
            }
        }

        mod state {
            use super::*;

            #[test]
            fn tracks_full_prepare_attach_kill_cleanup_progression() {
                let Some((root, name)) = sample_root_and_leaf() else {
                    return;
                };
                let Some(pid) = NonZeroU32::new(77) else {
                    return;
                };
                let fs = MockCgroupV2Fs::new_ready();
                let Ok(mut leaf) = CgroupV2Leaf::prepare(&root, &name, fs) else {
                    return;
                };
                assert_eq!(leaf.state(), CgroupLeafState::Prepared);
                assert_eq!(leaf.attach_pid(pid), Ok(()));
                assert_eq!(leaf.state(), CgroupLeafState::Attached);
                assert_eq!(leaf.kill_cgroup(), Ok(()));
                assert_eq!(leaf.state(), CgroupLeafState::KillSent);
                assert_eq!(leaf.cleanup_leaf(), Ok(()));
                assert_eq!(leaf.state(), CgroupLeafState::CleanedUp);
            }
        }

        mod leaf_dir {
            use super::*;

            #[test]
            fn joins_root_and_leaf_name() {
                let Some((root, name)) = sample_root_and_leaf() else {
                    return;
                };
                let fs = MockCgroupV2Fs::new_ready();
                let Ok(leaf) = CgroupV2Leaf::prepare(&root, &name, fs) else {
                    return;
                };
                assert_eq!(leaf.leaf_dir(), Path::new("/sys/fs/cgroup/symbiote/leaf-1"));
            }
        }

        mod containment_tier {
            use super::*;

            #[test]
            fn reports_full_containment_only_while_actively_attached() {
                let Some((root, name)) = sample_root_and_leaf() else {
                    return;
                };
                let Some(pid) = NonZeroU32::new(88) else {
                    return;
                };
                let fs = MockCgroupV2Fs::new_ready();
                let Ok(mut leaf) = CgroupV2Leaf::prepare(&root, &name, fs) else {
                    return;
                };
                assert_eq!(leaf.containment_tier(), ContainmentTier::ProcessGroupOnly);
                assert_eq!(leaf.attach_pid(pid), Ok(()));
                assert_eq!(leaf.containment_tier(), ContainmentTier::FullContainment);
                assert_eq!(leaf.kill_cgroup(), Ok(()));
                assert_eq!(leaf.containment_tier(), ContainmentTier::FullContainment);
                assert_eq!(leaf.cleanup_leaf(), Ok(()));
                assert_eq!(leaf.containment_tier(), ContainmentTier::ProcessGroupOnly);
            }
        }
    }
}

#[cfg(test)]
mod proptests {
    use core::num::NonZeroU32;
    use std::io;
    use std::path::Path;
    use std::sync::Mutex;

    use proptest::prelude::*;

    use super::{
        CgroupControlFile, CgroupLeafName, CgroupLeafState, CgroupProcsState, CgroupV2Error,
        CgroupV2Fs, CgroupV2Leaf, CgroupV2Root, is_delegated_cgroup_v2_root_ready,
    };
    use crate::runner::ContainmentTier;

    #[derive(Debug, Default)]
    struct PropCgroupFs {
        has_procs: bool,
        has_kill: bool,
        pids: Mutex<Vec<u32>>,
    }

    impl PropCgroupFs {
        fn new(has_procs: bool, has_kill: bool) -> Self {
            Self { has_procs, has_kill, pids: Mutex::new(Vec::new()) }
        }
    }

    impl CgroupV2Fs for PropCgroupFs {
        fn create_leaf_dir(&self, _leaf_dir: &Path) -> io::Result<()> {
            Ok(())
        }

        fn remove_leaf_dir(&self, _leaf_dir: &Path) -> io::Result<()> {
            Ok(())
        }

        fn control_file_exists(&self, _leaf_dir: &Path, file: CgroupControlFile) -> bool {
            match file {
                CgroupControlFile::Procs => self.has_procs,
                CgroupControlFile::Kill => self.has_kill,
            }
        }

        fn write_control_file(
            &self,
            _leaf_dir: &Path,
            file: CgroupControlFile,
            bytes: &[u8],
        ) -> io::Result<()> {
            let mut guard =
                self.pids.lock().map_err(|_| io::Error::other("prop cgroup lock poisoned"))?;
            match file {
                CgroupControlFile::Procs => {
                    let pid = core::str::from_utf8(bytes)
                        .ok()
                        .and_then(|s| s.trim().parse::<u32>().ok())
                        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "bad pid"))?;
                    guard.push(pid);
                    Ok(())
                }
                CgroupControlFile::Kill => {
                    guard.clear();
                    Ok(())
                }
            }
        }

        fn read_control_file(
            &self,
            _leaf_dir: &Path,
            _file: CgroupControlFile,
        ) -> io::Result<String> {
            let guard =
                self.pids.lock().map_err(|_| io::Error::other("prop cgroup lock poisoned"))?;
            Ok(guard.iter().map(u32::to_string).collect::<Vec<_>>().join("\n"))
        }
    }

    mod cgroup_procs_state {
        use super::*;

        mod is_empty {
            use super::*;

            proptest! {
                #[test]
                fn matches_empty_variant_for_every_member(idx in 0usize..2) {
                    let state = CgroupProcsState::members()[idx];
                    prop_assert_eq!(state.is_empty(), state == CgroupProcsState::Empty);
                    prop_assert_eq!(CgroupProcsState::parse(state.as_str()), Ok(state));
                }
            }
        }
    }

    mod cgroup_leaf_state {
        use super::*;

        mod is_active_containment {
            use super::*;

            proptest! {
                #[test]
                fn active_and_cleaned_up_are_always_disjoint(idx in 0usize..4) {
                    let state = CgroupLeafState::members()[idx];
                    prop_assert!(!(state.is_active_containment() && state.is_cleaned_up()));
                }
            }
        }

        mod is_cleaned_up {
            use super::*;

            proptest! {
                #[test]
                fn matches_cleaned_up_variant_for_every_member(idx in 0usize..4) {
                    let state = CgroupLeafState::members()[idx];
                    prop_assert_eq!(state.is_cleaned_up(), state == CgroupLeafState::CleanedUp);
                }
            }
        }
    }

    mod cgroup_v2_root {
        use super::*;

        mod try_new {
            use super::*;

            proptest! {
                #[test]
                fn accepts_valid_absolute_paths_and_rejects_relative(seg in "[a-zA-Z0-9._-]{1,16}") {
                    prop_assume!(seg != "." && seg != "..");
                    let abs = format!("/sys/fs/cgroup/{seg}");
                    let parsed = CgroupV2Root::try_new(abs.clone());
                    prop_assert!(parsed.is_ok());
                    if let Ok(root) = parsed {
                        prop_assert_eq!(root.as_str(), abs.as_str());
                        prop_assert_eq!(root.as_path(), Path::new(abs.as_str()));
                    }
                    prop_assert!(CgroupV2Root::try_new(seg).is_err());
                }
            }
        }
    }

    mod cgroup_leaf_name {
        use super::*;

        mod try_new {
            use super::*;

            proptest! {
                #[test]
                fn accepts_safe_ascii_leaf_names_and_rejects_slashes(seg in "[a-zA-Z0-9_-]{1,24}") {
                    let parsed = CgroupLeafName::try_new(seg.clone());
                    prop_assert!(parsed.is_ok());
                    if let Ok(name) = parsed {
                        prop_assert_eq!(name.as_str(), seg.as_str());
                    }
                    let with_slash = format!("{seg}/child");
                    prop_assert!(CgroupLeafName::try_new(with_slash).is_err());
                }
            }
        }

        mod for_spawn {
            use super::*;

            proptest! {
                #[test]
                fn always_produces_round_trip_valid_leaf_name(raw_pid in 1u32..100_000, seq in any::<u64>()) {
                    let Some(pid) = NonZeroU32::new(raw_pid) else {
                        return Ok(());
                    };
                    let leaf = CgroupLeafName::for_spawn(pid, seq);
                    prop_assert_eq!(CgroupLeafName::try_new(leaf.as_str()), Ok(leaf));
                }
            }
        }
    }

    mod is_delegated_cgroup_v2_root_ready {
        use super::*;

        proptest! {
            #[test]
            fn ready_iff_both_procs_and_kill_exist(has_procs in any::<bool>(), has_kill in any::<bool>()) {
                let Ok(root) = CgroupV2Root::try_new("/sys/fs/cgroup/symbiote") else {
                    return Ok(());
                };
                let fs = PropCgroupFs::new(has_procs, has_kill);
                prop_assert_eq!(is_delegated_cgroup_v2_root_ready(&root, &fs), has_procs && has_kill);
            }
        }
    }

    mod cgroup_v2_leaf {
        use super::*;

        mod prepare {
            use super::*;

            proptest! {
                #[test]
                fn full_lifecycle_empties_procs_and_cleans_up_for_any_pid(
                    raw_pid in 1u32..50_000,
                    seq in 0u64..1_000,
                    has_kill in any::<bool>(),
                ) {
                    let Ok(root) = CgroupV2Root::try_new("/sys/fs/cgroup/symbiote") else {
                        return Ok(());
                    };
                    let Some(pid) = NonZeroU32::new(raw_pid) else {
                        return Ok(());
                    };
                    let name = CgroupLeafName::for_spawn(pid, seq);
                    let fs = PropCgroupFs::new(true, has_kill);
                    let res = CgroupV2Leaf::prepare(&root, &name, fs);
                    if !has_kill {
                        let unsupported =
                            matches!(res, Err(CgroupV2Error::KillControlUnsupported { .. }));
                        prop_assert!(unsupported);
                        return Ok(());
                    }
                    prop_assert!(res.is_ok());
                    if let Ok(mut leaf) = res {
                        prop_assert_eq!(leaf.state(), CgroupLeafState::Prepared);
                        prop_assert_eq!(leaf.containment_tier(), ContainmentTier::ProcessGroupOnly);
                        prop_assert_eq!(leaf.attach_pid(pid), Ok(()));
                        prop_assert_eq!(leaf.containment_tier(), ContainmentTier::FullContainment);
                        prop_assert_eq!(leaf.probe_empty(), Ok(CgroupProcsState::Populated));
                        prop_assert_eq!(leaf.kill_cgroup(), Ok(()));
                        prop_assert_eq!(leaf.probe_empty(), Ok(CgroupProcsState::Empty));
                        prop_assert_eq!(leaf.cleanup_leaf(), Ok(()));
                        prop_assert_eq!(leaf.state(), CgroupLeafState::CleanedUp);
                    }
                }
            }
        }
    }
}
