//! Linux delegated cgroup v2 process-tree containment.
//!
//! Provides validated domain types ([`CgroupV2Root`], [`CgroupLeafName`]),
//! closed control-file, attachment-timing, and lifecycle classifications
//! ([`CgroupControlFile`], [`CgroupProcsState`], [`CgroupLeafState`],
//! [`CgroupAttachmentTiming`]), an injectable filesystem seam ([`CgroupV2Fs`]),
//! and a portable leaf containment driver ([`CgroupV2Leaf`]) with zero `unsafe`
//! code.
//!
//! On Linux kernels exposing `cgroup.kill` (Linux 5.14+) under a writable
//! delegated cgroup v2 root, placing a child process atomically into a
//! dedicated leaf directory before it executes its first instruction
//! ([`CgroupAttachmentTiming::PreExecAtomic`]) and writing `1` to
//! `<leaf>/cgroup.kill` terminates every process in the subtree atomically —
//! including descendants that called `setsid()` — without racy `/proc` or `ps`
//! PID-tree walking. Confirming `<leaf>/cgroup.procs` empty and removing the
//! leaf directory establishes [`ContainmentTier::FullContainment`].
//!
//! When a child is spawned first and migrated afterward via
//! [`CgroupV2Leaf::attach_pid`] ([`CgroupAttachmentTiming::PostSpawn`]), a
//! child can fork or call `setsid()` in the spawn-to-attach window before
//! membership takes effect; therefore post-spawn attachment fails closed to
//! [`ContainmentTier::ProcessGroupOnly`] rather than fabricating lifetime-complete
//! [`ContainmentTier::FullContainment`].

use core::cmp::Ordering;
use core::fmt;
use core::hash::{Hash, Hasher};
use core::num::NonZeroU32;
use core::str::FromStr;
use std::io;
use std::path::{Component, Path, PathBuf};

#[cfg(target_os = "linux")]
use symbiote_runtime::OsTempIdPort;
use symbiote_runtime::TempIdPort;

#[cfg(verus_keep_ghost)]
use vstd::prelude::{Seq, View, int};

use crate::runner::ContainmentTier;
#[cfg(verus_keep_ghost)]
use crate::runner::SessionEscapeStatus;

#[verin::domain(normalize(trim_ascii), bytes(1..=4_096), printable_line)]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct RawCgroupV2Root(String);

#[verin::domain(normalize(trim_ascii), bytes(1..=128), printable_line)]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct RawCgroupLeafName(String);

/// Typed error returned when constructing a [`CgroupV2Root`] fails validation.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct CgroupV2RootError(String);

/// Typed error returned when constructing a [`CgroupLeafName`] fails validation.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct CgroupLeafNameError(String);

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
    /// Attaching a child PID to `<leaf>/cgroup.procs` failed and removing the
    /// leaf directory was not yet confirmed; re-attachment is refused while
    /// cleanup and `Drop` still retry removal.
    #[verin(wire = "attach_failed")]
    AttachFailed,
    /// Leaf cgroup directory confirmed removed after teardown or failed
    /// attachment.
    #[verin(wire = "cleaned_up")]
    CleanedUp,
}

/// Closed classification recording whether a child process entered a leaf
/// cgroup atomically before executing any instructions or via post-spawn
/// `cgroup.procs` migration.
#[verin::closed_set]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum CgroupAttachmentTiming {
    /// Child entered the leaf cgroup atomically before its first instruction
    /// (for example via pre-exec kernel/launcher placement or an injected
    /// atomic simulator seam), closing the spawn-to-attach fork/`setsid`
    /// escape window.
    #[verin(wire = "pre_exec_atomic")]
    PreExecAtomic,
    /// Child was spawned first and migrated into `<leaf>/cgroup.procs`
    /// afterward; because the child can fork or call `setsid()` before
    /// attachment completes, lifetime-complete [`ContainmentTier::FullContainment`]
    /// cannot be claimed.
    #[default]
    #[verin(wire = "post_spawn")]
    PostSpawn,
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

        /// Verus-verified implementation of [`Self::is_empty`].
        #[inline]
        const fn is_empty_verified(self) -> (out: bool)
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

        /// Spec predicate for [`Self::can_attach`].
        pub open spec fn spec_can_attach(self) -> bool {
            self == CgroupLeafState::Prepared
        }

        /// Spec transition after a failed PID attachment and subsequent
        /// directory removal attempt (`dir_gone == true` iff removal confirmed
        /// the directory is gone).
        pub open spec fn spec_after_attach_failure(dir_gone: bool) -> CgroupLeafState {
            if dir_gone {
                CgroupLeafState::CleanedUp
            } else {
                CgroupLeafState::AttachFailed
            }
        }

        /// Spec transition after a cleanup removal attempt (`dir_gone == true`
        /// iff removal confirmed the directory is gone).
        pub open spec fn spec_after_cleanup_attempt(self, dir_gone: bool) -> CgroupLeafState {
            if dir_gone {
                CgroupLeafState::CleanedUp
            } else {
                self
            }
        }

        /// Verus-verified implementation of [`Self::is_active_containment`].
        #[inline]
        const fn is_active_containment_verified(self) -> (out: bool)
            ensures
                out == self.spec_is_active_containment(),
        {
            matches!(self, Self::Attached | Self::KillSent)
        }

        /// Verus-verified implementation of [`Self::is_cleaned_up`].
        #[inline]
        const fn is_cleaned_up_verified(self) -> (out: bool)
            ensures
                out == self.spec_is_cleaned_up(),
        {
            matches!(self, Self::CleanedUp)
        }

        /// Verus-verified implementation of [`Self::can_attach`].
        #[inline]
        const fn verified_can_attach(self) -> (out: bool)
            ensures
                out == self.spec_can_attach(),
        {
            matches!(self, Self::Prepared)
        }

        /// Verus-verified implementation of [`Self::after_attach_failure`].
        #[inline]
        const fn verified_after_attach_failure(dir_gone: bool) -> (out: Self)
            ensures
                out == Self::spec_after_attach_failure(dir_gone),
                out.spec_is_cleaned_up() <==> dir_gone,
                !out.spec_can_attach(),
                !out.spec_is_active_containment(),
        {
            if dir_gone {
                Self::CleanedUp
            } else {
                Self::AttachFailed
            }
        }

        /// Verus-verified implementation of [`Self::after_cleanup_attempt`].
        #[inline]
        const fn verified_after_cleanup_attempt(self, dir_gone: bool) -> (out: Self)
            ensures
                out == self.spec_after_cleanup_attempt(dir_gone),
                dir_gone ==> out.spec_is_cleaned_up(),
                !dir_gone ==> out == self,
                (!self.spec_is_cleaned_up() && !dir_gone) ==> !out.spec_is_cleaned_up(),
        {
            if dir_gone {
                Self::CleanedUp
            } else {
                self
            }
        }
    }

    /// Formal proof that attach-ready, active-containment, and cleaned-up
    /// states are pairwise disjoint on [`CgroupLeafState`].
    pub proof fn lemma_cgroup_leaf_state_disjoint(state: CgroupLeafState)
        ensures
            !(state.spec_is_active_containment() && state.spec_is_cleaned_up()),
            !(state.spec_can_attach() && state.spec_is_active_containment()),
            !(state.spec_can_attach() && state.spec_is_cleaned_up()),
    {
    }

    /// Formal proof that [`CgroupLeafState::CleanedUp`] is reachable from a
    /// non-cleaned-up state only after confirmed directory removal (`dir_gone`),
    /// never on a failed removal (`!dir_gone`).
    pub proof fn lemma_cleaned_up_requires_confirmed_removal(
        state: CgroupLeafState,
        dir_gone: bool,
    )
        ensures
            CgroupLeafState::spec_after_attach_failure(dir_gone).spec_is_cleaned_up()
                <==> dir_gone,
            !dir_gone ==> CgroupLeafState::spec_after_attach_failure(dir_gone)
                == CgroupLeafState::AttachFailed,
            (!state.spec_is_cleaned_up()
                && state.spec_after_cleanup_attempt(dir_gone).spec_is_cleaned_up())
                ==> dir_gone,
            !dir_gone ==> state.spec_after_cleanup_attempt(dir_gone) == state,
    {
    }

    /// Formal proof that [`CgroupLeafState::AttachFailed`] refuses
    /// re-attachment, never claims active containment or full containment, and
    /// still reaches [`CgroupLeafState::CleanedUp`] once directory removal is
    /// confirmed.
    pub proof fn lemma_attach_failed_refuses_reattach_and_allows_cleanup(
        timing: CgroupAttachmentTiming,
        dir_gone: bool,
    )
        ensures
            !CgroupLeafState::AttachFailed.spec_can_attach(),
            !CgroupLeafState::AttachFailed.spec_is_active_containment(),
            !CgroupLeafState::AttachFailed.spec_is_cleaned_up(),
            timing.spec_containment_tier(CgroupLeafState::AttachFailed)
                == ContainmentTier::ProcessGroupOnly,
            CgroupLeafState::AttachFailed
                .spec_after_cleanup_attempt(dir_gone)
                .spec_is_cleaned_up()
                <==> dir_gone,
            !dir_gone ==> CgroupLeafState::AttachFailed
                .spec_after_cleanup_attempt(dir_gone)
                == CgroupLeafState::AttachFailed,
    {
    }

    impl CgroupAttachmentTiming {
        /// Spec predicate for [`Self::proves_lifetime_containment`].
        pub open spec fn spec_proves_lifetime_containment(self) -> bool {
            self == CgroupAttachmentTiming::PreExecAtomic
        }

        /// Spec function mapping `(self, state)` to its honest [`ContainmentTier`].
        ///
        /// Only [`Self::PreExecAtomic`] paired with an active containment leaf
        /// state establishes [`ContainmentTier::FullContainment`]; post-spawn
        /// attachment and inactive leaf states always fail closed to
        /// [`ContainmentTier::ProcessGroupOnly`].
        pub open spec fn spec_containment_tier(self, state: CgroupLeafState) -> ContainmentTier {
            if self.spec_proves_lifetime_containment() && state.spec_is_active_containment() {
                ContainmentTier::FullContainment
            } else {
                ContainmentTier::ProcessGroupOnly
            }
        }

        /// Verus-verified implementation of [`Self::proves_lifetime_containment`].
        #[inline]
        const fn proves_lifetime_containment_verified(self) -> (out: bool)
            ensures
                out == self.spec_proves_lifetime_containment(),
        {
            matches!(self, Self::PreExecAtomic)
        }

        /// Verus-verified implementation of [`Self::containment_tier_for_state`].
        #[inline]
        const fn containment_tier_for_state_verified(self, state: CgroupLeafState) -> (out: ContainmentTier)
            ensures
                out == self.spec_containment_tier(state),
        {
            if self.proves_lifetime_containment_verified() && state.is_active_containment_verified() {
                ContainmentTier::FullContainment
            } else {
                ContainmentTier::ProcessGroupOnly
            }
        }
    }

    /// Formal proof that [`CgroupAttachmentTiming::PreExecAtomic`] and
    /// [`CgroupAttachmentTiming::PostSpawn`] cleanly partition lifetime-complete
    /// containment claims.
    pub proof fn lemma_cgroup_attachment_timing_partition(timing: CgroupAttachmentTiming)
        ensures
            timing.spec_proves_lifetime_containment()
                <==> timing == CgroupAttachmentTiming::PreExecAtomic,
            !timing.spec_proves_lifetime_containment()
                <==> timing == CgroupAttachmentTiming::PostSpawn,
    {
    }

    /// Formal proof that post-spawn cgroup attachment can never claim
    /// [`ContainmentTier::FullContainment`] or [`SessionEscapeStatus::Contained`]
    /// in any [`CgroupLeafState`].
    pub proof fn lemma_post_spawn_cgroup_never_full_containment(state: CgroupLeafState)
        ensures
            CgroupAttachmentTiming::PostSpawn.spec_containment_tier(state)
                == ContainmentTier::ProcessGroupOnly,
            !CgroupAttachmentTiming::PostSpawn
                .spec_containment_tier(state)
                .spec_guarantees_full_tree_containment(),
            !CgroupAttachmentTiming::PostSpawn
                .spec_containment_tier(state)
                .spec_permits_escape_status(SessionEscapeStatus::Contained),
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

        /// Verus-verified implementation of [`Self::as_str`].
        #[inline]
        fn as_str_verified(&self) -> (out: &str)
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

        /// Verus-verified implementation of [`Self::as_str`].
        #[inline]
        fn as_str_verified(&self) -> (out: &str)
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

impl CgroupControlFile {
    /// Return the canonical cgroup v2 control filename (`"cgroup.procs"` or
    /// `"cgroup.kill"`).
    #[inline]
    #[must_use]
    pub const fn file_name(self) -> &'static str {
        match self {
            Self::Procs => "cgroup.procs",
            Self::Kill => "cgroup.kill",
        }
    }
}

impl CgroupProcsState {
    /// Return `true` if and only if zero live PIDs remain in `cgroup.procs`.
    #[inline]
    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.is_empty_verified()
    }
}

impl CgroupLeafState {
    /// Return `true` when a child PID is actively contained in this leaf.
    #[inline]
    #[must_use]
    pub const fn is_active_containment(self) -> bool {
        self.is_active_containment_verified()
    }

    /// Return `true` when the leaf directory has been confirmed removed.
    #[inline]
    #[must_use]
    pub const fn is_cleaned_up(self) -> bool {
        self.is_cleaned_up_verified()
    }

    /// Return `true` if and only if this leaf is ready for a child PID to
    /// attach ([`Self::Prepared`]).
    #[inline]
    #[must_use]
    pub const fn can_attach(self) -> bool {
        self.verified_can_attach()
    }

    /// Compute the next [`CgroupLeafState`] after a failed attach attempt and
    /// directory removal check (`dir_gone == true` iff removal succeeded or
    /// confirmed the directory was already absent).
    #[inline]
    #[must_use]
    pub const fn after_attach_failure(dir_gone: bool) -> Self {
        Self::verified_after_attach_failure(dir_gone)
    }

    /// Compute the next [`CgroupLeafState`] after a cleanup removal attempt
    /// (`dir_gone == true` iff removal succeeded or confirmed the directory was
    /// already absent).
    #[inline]
    #[must_use]
    pub const fn after_cleanup_attempt(self, dir_gone: bool) -> Self {
        self.verified_after_cleanup_attempt(dir_gone)
    }
}

impl CgroupAttachmentTiming {
    /// Return `true` if and only if child membership was established
    /// atomically before child execution began.
    #[inline]
    #[must_use]
    pub const fn proves_lifetime_containment(self) -> bool {
        self.proves_lifetime_containment_verified()
    }

    /// Compute the honest [`ContainmentTier`] for this attachment timing
    /// and leaf lifecycle `state`.
    #[inline]
    #[must_use]
    pub fn containment_tier_for_state(self, state: CgroupLeafState) -> ContainmentTier {
        self.containment_tier_for_state_verified(state)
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

    /// Borrow the validated cgroup v2 root path as `&str`.
    #[inline]
    #[must_use]
    pub fn as_str(&self) -> &str {
        self.as_str_verified()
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

    /// Borrow the validated cgroup leaf name as `&str`.
    #[inline]
    #[must_use]
    pub fn as_str(&self) -> &str {
        self.as_str_verified()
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
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CgroupV2Error {
    /// Creating the leaf cgroup directory under the delegated root failed.
    #[error("failed to create cgroup v2 leaf directory: {detail}")]
    CreateLeafFailed {
        /// Diagnostic failure detail.
        detail: String,
    },
    /// Delegated leaf does not expose both `cgroup.procs` and `cgroup.kill`.
    #[error("delegated cgroup v2 kill control unsupported: {detail}")]
    KillControlUnsupported {
        /// Diagnostic failure detail.
        detail: String,
    },
    /// Writing the child PID to `<leaf>/cgroup.procs` failed.
    #[error("failed to attach child PID to cgroup.procs: {detail}")]
    AttachFailed {
        /// Diagnostic failure detail.
        detail: String,
    },
    /// Writing `1` to `<leaf>/cgroup.kill` failed.
    #[error("failed to trigger cgroup.kill: {detail}")]
    KillFailed {
        /// Diagnostic failure detail.
        detail: String,
    },
    /// Reading `<leaf>/cgroup.procs` failed.
    #[error("failed to read cgroup.procs: {detail}")]
    ProbeFailed {
        /// Diagnostic failure detail.
        detail: String,
    },
    /// Contents of `<leaf>/cgroup.procs` were not valid positive PID lines.
    #[error("malformed cgroup.procs contents: {detail}")]
    MalformedProcs {
        /// Diagnostic failure detail.
        detail: String,
    },
    /// Removing the empty leaf cgroup directory failed.
    #[error("failed to remove cgroup v2 leaf directory: {detail}")]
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
///
/// Confined to `pub(crate)` with a private unit field and private constructor
/// so external crates and sibling modules cannot construct real-world cgroup
/// filesystem access outside [`crate::cgroup`].
#[cfg(any(target_os = "linux", test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct OsCgroupV2Fs(());

#[cfg(any(target_os = "linux", test))]
impl OsCgroupV2Fs {
    /// Construct the production [`OsCgroupV2Fs`] port.
    #[inline]
    #[must_use]
    const fn new() -> Self {
        Self(())
    }
}

#[cfg(any(target_os = "linux", test))]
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

fn remove_leaf_dir_checked<F: CgroupV2Fs>(fs: &F, leaf_dir: &Path) -> Result<(), CgroupV2Error> {
    match fs.remove_leaf_dir(leaf_dir) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(CgroupV2Error::CleanupFailed { detail: err.to_string() }),
    }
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
    attachment_timing: CgroupAttachmentTiming,
}

impl<F: CgroupV2Fs> fmt::Debug for CgroupV2Leaf<F> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CgroupV2Leaf")
            .field("leaf_dir", &self.leaf_dir)
            .field("state", &self.state)
            .field("attachment_timing", &self.attachment_timing)
            .finish_non_exhaustive()
    }
}

impl<F: CgroupV2Fs> PartialEq for CgroupV2Leaf<F> {
    fn eq(&self, other: &Self) -> bool {
        self.leaf_dir == other.leaf_dir
            && self.state == other.state
            && self.attachment_timing == other.attachment_timing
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
        self.leaf_dir
            .cmp(&other.leaf_dir)
            .then_with(|| self.state.cmp(&other.state))
            .then_with(|| self.attachment_timing.cmp(&other.attachment_timing))
    }
}

impl<F: CgroupV2Fs> Hash for CgroupV2Leaf<F> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.leaf_dir.hash(state);
        self.state.hash(state);
        self.attachment_timing.hash(state);
    }
}

impl<F: CgroupV2Fs> CgroupV2Leaf<F> {
    /// Create a fresh leaf cgroup directory under `root` and verify that both
    /// `cgroup.procs` and `cgroup.kill` exist before returning.
    ///
    /// If either control file is missing, attempts to remove the leaf directory
    /// and fails closed with [`CgroupV2Error::KillControlUnsupported`]. When
    /// removing the newly created leaf directory also fails with an error other
    /// than `NotFound`, the error detail reports the leftover leaf path and
    /// removal failure instead of discarding it.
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
            let detail = match remove_leaf_dir_checked(&fs, &leaf_dir) {
                Ok(()) => "leaf cgroup missing cgroup.procs or cgroup.kill".to_owned(),
                Err(cleanup_err) => format!(
                    "leaf cgroup missing cgroup.procs or cgroup.kill; leftover leaf `{}`: {cleanup_err}",
                    leaf_dir.display()
                ),
            };
            return Err(CgroupV2Error::KillControlUnsupported { detail });
        }
        Ok(Self {
            fs,
            leaf_dir,
            state: CgroupLeafState::Prepared,
            attachment_timing: CgroupAttachmentTiming::PostSpawn,
        })
    }

    fn attach_pid_with_timing(
        &mut self,
        pid: NonZeroU32,
        timing: CgroupAttachmentTiming,
    ) -> Result<(), CgroupV2Error> {
        if !self.state.can_attach() {
            return Err(CgroupV2Error::AttachFailed {
                detail: format!("cannot attach PID in state `{}`", self.state.as_str()),
            });
        }
        let payload = format!("{}\n", pid.get());
        if let Err(err) =
            self.fs.write_control_file(&self.leaf_dir, CgroupControlFile::Procs, payload.as_bytes())
        {
            let cleanup_result = remove_leaf_dir_checked(&self.fs, &self.leaf_dir);
            self.state = CgroupLeafState::after_attach_failure(cleanup_result.is_ok());
            let detail = match cleanup_result {
                Ok(()) => err.to_string(),
                Err(cleanup_err) => format!("{err}; {cleanup_err}"),
            };
            return Err(CgroupV2Error::AttachFailed { detail });
        }
        self.attachment_timing = timing;
        self.state = CgroupLeafState::Attached;
        Ok(())
    }

    /// Migrate an already-spawned child `pid` into `<leaf>/cgroup.procs`
    /// ([`CgroupAttachmentTiming::PostSpawn`]).
    ///
    /// Because the child was already executing before attachment completed, it
    /// could have forked or invoked `setsid()` outside this leaf; therefore
    /// [`Self::containment_tier`] honestly remains
    /// [`ContainmentTier::ProcessGroupOnly`] even while attached.
    ///
    /// On write failure, attempts to remove the leaf directory: transitions to
    /// [`CgroupLeafState::CleanedUp`] only when removal confirms the directory
    /// is gone, and otherwise transitions to [`CgroupLeafState::AttachFailed`]
    /// so re-attachment is refused while subsequent [`Self::cleanup_leaf`] and
    /// `Drop` calls retry removal.
    ///
    /// # Errors
    ///
    /// Returns [`CgroupV2Error::AttachFailed`] if the leaf is not in
    /// [`CgroupLeafState::Prepared`] or writing `cgroup.procs` fails.
    pub fn attach_pid(&mut self, pid: NonZeroU32) -> Result<(), CgroupV2Error> {
        self.attach_pid_with_timing(pid, CgroupAttachmentTiming::PostSpawn)
    }

    /// Attach a child `pid` that entered this leaf atomically before executing
    /// its first instruction ([`CgroupAttachmentTiming::PreExecAtomic`]).
    ///
    /// Callers must invoke this method ONLY when kernel/launcher placement (or
    /// an injected deterministic simulator seam) guarantees that zero child
    /// instructions ran before cgroup membership took effect. While active,
    /// [`Self::containment_tier`] reports [`ContainmentTier::FullContainment`].
    ///
    /// On write failure, attempts to remove the leaf directory: transitions to
    /// [`CgroupLeafState::CleanedUp`] only when removal confirms the directory
    /// is gone, and otherwise transitions to [`CgroupLeafState::AttachFailed`]
    /// so re-attachment is refused while subsequent [`Self::cleanup_leaf`] and
    /// `Drop` calls retry removal.
    ///
    /// # Errors
    ///
    /// Returns [`CgroupV2Error::AttachFailed`] if the leaf is not in
    /// [`CgroupLeafState::Prepared`] or writing `cgroup.procs` fails.
    pub fn attach_pre_exec_pid(&mut self, pid: NonZeroU32) -> Result<(), CgroupV2Error> {
        self.attach_pid_with_timing(pid, CgroupAttachmentTiming::PreExecAtomic)
    }

    /// Record that the child about to be spawned enters this leaf through the
    /// pre-exec launcher ([`CgroupAttachmentTiming::PreExecAtomic`]) instead of
    /// a parent-side `cgroup.procs` write.
    ///
    /// Call this only for a child whose launcher writes itself into
    /// [`Self::procs_path`], checks its membership, and refuses to `exec` the
    /// provider if either step fails. Every provider instruction then runs
    /// inside the leaf. Until the launcher enters, the launcher itself is the
    /// only process outside the leaf, and the child's process group covers it.
    ///
    /// # Errors
    ///
    /// Returns [`CgroupV2Error::AttachFailed`] if the leaf is not in
    /// [`CgroupLeafState::Prepared`].
    #[cfg(any(target_os = "linux", test))]
    pub(crate) fn enter_by_launcher(&mut self) -> Result<(), CgroupV2Error> {
        if !self.state.can_attach() {
            return Err(CgroupV2Error::AttachFailed {
                detail: format!("cannot launch into leaf in state `{}`", self.state.as_str()),
            });
        }
        self.attachment_timing = CgroupAttachmentTiming::PreExecAtomic;
        self.state = CgroupLeafState::Attached;
        Ok(())
    }

    /// Return the path of this leaf's `cgroup.procs` control file.
    #[cfg(any(target_os = "linux", test))]
    pub(crate) fn procs_path(&self) -> PathBuf {
        self.leaf_dir.join(CgroupControlFile::Procs.file_name())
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
        let result = remove_leaf_dir_checked(&self.fs, &self.leaf_dir);
        self.state = self.state.after_cleanup_attempt(result.is_ok());
        result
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

    /// Return the recorded [`CgroupAttachmentTiming`] for this leaf.
    #[inline]
    #[must_use]
    pub fn attachment_timing(&self) -> CgroupAttachmentTiming {
        self.attachment_timing
    }

    /// Return [`ContainmentTier::FullContainment`] if and only if a child PID
    /// entered this leaf atomically before execution
    /// ([`CgroupAttachmentTiming::PreExecAtomic`]) and remains actively
    /// contained; otherwise return [`ContainmentTier::ProcessGroupOnly`].
    #[inline]
    #[must_use]
    pub fn containment_tier(&self) -> ContainmentTier {
        self.attachment_timing.containment_tier_for_state_verified(self.state)
    }
}

#[cfg(all(target_os = "linux", test))]
impl CgroupV2Leaf<OsCgroupV2Fs> {
    /// Construct a prepared leaf backed by [`OsCgroupV2Fs`] for an already
    /// populated test directory on hosts without a delegated cgroup v2 mount.
    pub(crate) fn prepared_os_leaf_in_existing_dir(leaf_dir: PathBuf) -> Self {
        Self {
            fs: OsCgroupV2Fs::new(),
            leaf_dir,
            state: CgroupLeafState::Prepared,
            attachment_timing: CgroupAttachmentTiming::PostSpawn,
        }
    }
}

impl<F: CgroupV2Fs> Drop for CgroupV2Leaf<F> {
    fn drop(&mut self) {
        match self.state {
            CgroupLeafState::CleanedUp => {}
            CgroupLeafState::Prepared | CgroupLeafState::AttachFailed => {
                drop(self.cleanup_leaf());
            }
            CgroupLeafState::Attached | CgroupLeafState::KillSent => {
                drop(self.fs.write_control_file(&self.leaf_dir, CgroupControlFile::Kill, b"1\n"));
                drop(self.cleanup_leaf());
            }
        }
    }
}

/// Prepare a fresh delegated cgroup v2 leaf directory under `root` using an
/// injectable [`CgroupV2Fs`] and [`TempIdPort`], returning `None` when `root`
/// is not ready or leaf creation fails.
#[must_use]
pub fn prepare_cgroup_leaf_with_temp_id<F: CgroupV2Fs, T: TempIdPort>(
    root: &CgroupV2Root,
    fs: F,
    temp_id: &T,
) -> Option<CgroupV2Leaf<F>> {
    if !is_delegated_cgroup_v2_root_ready(root, &fs) {
        return None;
    }
    let leaf_name = CgroupLeafName::for_spawn(temp_id.owner_id(), temp_id.next_seq());
    CgroupV2Leaf::prepare(root, &leaf_name, fs).ok()
}

#[cfg(target_os = "linux")]
pub(crate) fn prepare_os_cgroup_leaf(
    root: &CgroupV2Root,
) -> io::Result<CgroupV2Leaf<OsCgroupV2Fs>> {
    prepare_cgroup_leaf_with_temp_id(root, OsCgroupV2Fs::new(), &OsTempIdPort::new()).ok_or_else(
        || {
            io::Error::other(format!(
                "cannot create a cgroup v2 leaf with cgroup.kill under `{root}`"
            ))
        },
    )
}

/// Return `true` when `root` exposes the control files of a delegated cgroup v2
/// root on this host.
#[cfg(target_os = "linux")]
pub(crate) fn is_os_cgroup_v2_root_ready(root: &CgroupV2Root) -> bool {
    is_delegated_cgroup_v2_root_ready(root, &OsCgroupV2Fs::new())
}

/// Mount point of the unified cgroup v2 hierarchy.
#[cfg(any(target_os = "linux", test))]
const CGROUP_V2_MOUNT: &str = "/sys/fs/cgroup";

/// Upper bound on the bytes read from `/proc/self/cgroup`: one maximum-length
/// unified path, its `0::` prefix, and the short cgroup v1 lines around it.
#[cfg(any(target_os = "linux", test))]
const MAX_PROC_SELF_CGROUP_BYTES: u64 = 16_384;

/// Parse the unified (`0::<path>`) entry of `/proc/self/cgroup` into the
/// cgroup v2 directory that holds the current process.
#[cfg(any(target_os = "linux", test))]
fn parse_own_cgroup_v2_root(proc_self_cgroup: &str) -> Option<CgroupV2Root> {
    let path = proc_self_cgroup.lines().find_map(|line| line.strip_prefix("0::/"))?;
    CgroupV2Root::try_new(format!("{CGROUP_V2_MOUNT}/{path}").trim_end_matches('/')).ok()
}

/// Read and parse a `/proc/self/cgroup`-formatted file into a candidate root.
#[cfg(any(target_os = "linux", test))]
fn read_cgroup_v2_root_from_path(path: &Path) -> Option<CgroupV2Root> {
    use std::io::Read as _;
    let mut contents = String::new();
    let file = std::fs::File::open(path).ok()?;
    let _read = file.take(MAX_PROC_SELF_CGROUP_BYTES).read_to_string(&mut contents).ok()?;
    parse_own_cgroup_v2_root(&contents)
}

/// Return the cgroup v2 directory that holds the current process, if any.
///
/// This is only a candidate root. The caller must still prove that it can
/// create, enter, kill, and remove a leaf there.
#[cfg(target_os = "linux")]
pub(crate) fn own_cgroup_v2_root() -> Option<CgroupV2Root> {
    read_cgroup_v2_root_from_path(Path::new("/proc/self/cgroup"))
}

#[cfg(test)]
#[path = "../tests/unit/cgroup.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/cgroup.rs"]
mod proptests;
