//! Typed, bounded child-process environment passthrough policy.
//!
//! Separates the minimal non-secret OS baseline from closed operational
//! profiles, validated non-secret operational keys, and explicit per-provider
//! opt-in secret variable names with Verus-verified isolation invariants.

use core::fmt;
use core::str::FromStr;

#[cfg(verus_keep_ghost)]
use vstd::prelude::{Seq, SpecBitAnd, SpecBitOr, SpecNeg, View, int, old, seq};

use crate::runner::WorkingDir;

/// Maximum ASCII byte length permitted in [`EnvVarName`] (`128`).
pub const MAX_ENV_VAR_NAME_BYTES: usize = 128;

/// Minimal non-secret baseline OS environment variables forwarded to every
/// managed child process (`0` secrets).
pub const BASE_ALLOWED_CHILD_ENV_EXACT: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "TERM",
    "LANG",
    "TMPDIR",
    "CARGO_HOME",
    "RUSTUP_HOME",
    "LC_ALL",
    "LC_CTYPE",
    "LC_MESSAGES",
    "XDG_CONFIG_HOME",
    "XDG_CACHE_HOME",
    "XDG_DATA_HOME",
    "XDG_STATE_HOME",
    "XDG_RUNTIME_DIR",
];

/// Network proxy operational environment variable names forwarded when
/// [`OperationalEnvProfile::NetworkProxy`] is enabled.
pub const NETWORK_PROXY_ENV_VARS: &[&str] = &[
    "HTTP_PROXY",
    "http_proxy",
    "HTTPS_PROXY",
    "https_proxy",
    "ALL_PROXY",
    "all_proxy",
    "NO_PROXY",
    "no_proxy",
];

/// TLS CA bundle operational environment variable names forwarded when
/// [`OperationalEnvProfile::CaBundle`] is enabled.
pub const CA_BUNDLE_ENV_VARS: &[&str] = &["SSL_CERT_FILE", "SSL_CERT_DIR", "CURL_CA_BUNDLE"];

/// Non-secret Codex CLI configuration environment variable names forwarded when
/// [`OperationalEnvProfile::CodexConfig`] is enabled.
pub const CODEX_CONFIG_ENV_VARS: &[&str] = &["CODEX_HOME"];

/// Closed set of non-secret operational child-process environment profiles.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum OperationalEnvProfile {
    /// Network proxy variables (`HTTP_PROXY`, `HTTPS_PROXY`, `ALL_PROXY`,
    /// `NO_PROXY`, and lowercase variants).
    #[verin(wire = "network-proxy")]
    NetworkProxy,
    /// TLS CA bundle variables (`SSL_CERT_FILE`, `SSL_CERT_DIR`,
    /// `CURL_CA_BUNDLE`).
    #[verin(wire = "ca-bundle")]
    CaBundle,
    /// Non-secret Codex CLI home directory variable (`CODEX_HOME`).
    #[verin(wire = "codex-config")]
    CodexConfig,
}

impl OperationalEnvProfile {
    /// Return the static list of environment variable names permitted by this
    /// [`OperationalEnvProfile`].
    #[inline]
    #[must_use]
    pub const fn env_vars(self) -> &'static [&'static str] {
        match self {
            Self::NetworkProxy => NETWORK_PROXY_ENV_VARS,
            Self::CaBundle => CA_BUNDLE_ENV_VARS,
            Self::CodexConfig => CODEX_CONFIG_ENV_VARS,
        }
    }
}

/// Typed error returned when parsing a [`SharedBuildCacheMode`] fails.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SharedBuildCacheModeError {
    /// Mode token was outside `disabled`, `sccache`, or `target-dir:<DIR>`.
    #[error(
        "unsupported build cache mode `{0}` (expected `disabled`, `sccache`, or `target-dir:<DIR>`)"
    )]
    UnknownMode(String),
    /// Path supplied after `target-dir:` failed [`WorkingDir`] validation.
    #[error("invalid shared target directory path: {0}")]
    InvalidTargetDir(String),
}

verin::verus! {
    /// Closed configuration for shared Rust build caching across isolated worktrees.
    ///
    /// Injects at most one fixed non-secret build-cache environment variable
    /// (`CARGO_TARGET_DIR` or `RUSTC_WRAPPER=sccache`) into managed child processes
    /// without weakening [`ChildEnvPolicy`] secret isolation or allowing arbitrary
    /// `KEY=VALUE` injection.
    #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
    pub enum SharedBuildCacheMode {
        /// Disable shared Rust build cache environment injection (default).
        Disabled,
        /// Inject `CARGO_TARGET_DIR=<dir>` so isolated worktrees share a warm Cargo target directory.
        SharedTargetDir(WorkingDir),
        /// Inject `RUSTC_WRAPPER=sccache` so isolated worktrees share compiled Rust artifacts via `sccache`.
        Sccache,
    }
}

impl Default for SharedBuildCacheMode {
    #[inline]
    fn default() -> Self {
        Self::Disabled
    }
}

/// Alias naming the typed shared Rust build cache configuration.
pub type BuildCacheConfig = SharedBuildCacheMode;

impl SharedBuildCacheMode {
    /// Return `true` when build-cache injection is disabled.
    #[inline]
    #[must_use]
    pub const fn is_disabled(&self) -> bool {
        matches!(self, Self::Disabled)
    }

    /// Return `true` when a shared Rust build cache mode is active.
    #[inline]
    #[must_use]
    pub const fn is_enabled(&self) -> bool {
        !self.is_disabled()
    }

    /// Return the static mode identifier (`"disabled"`, `"target-dir"`, or `"sccache"`).
    #[inline]
    #[must_use]
    pub const fn mode_name(&self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::SharedTargetDir(_) => "target-dir",
            Self::Sccache => "sccache",
        }
    }

    /// Return the single fixed non-secret `(NAME, VALUE)` pair injected into a
    /// managed child process, or `None` when [`Self::Disabled`].
    #[inline]
    #[must_use]
    pub fn injected_env_var(&self) -> Option<(&'static str, &str)> {
        match self {
            Self::Disabled => None,
            Self::SharedTargetDir(dir) => Some(("CARGO_TARGET_DIR", dir.as_str())),
            Self::Sccache => Some(("RUSTC_WRAPPER", "sccache")),
        }
    }
}

impl fmt::Display for SharedBuildCacheMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Disabled => f.write_str("disabled"),
            Self::SharedTargetDir(dir) => write!(f, "target-dir:{}", dir.as_str()),
            Self::Sccache => f.write_str("sccache"),
        }
    }
}

impl FromStr for SharedBuildCacheMode {
    type Err = SharedBuildCacheModeError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let trimmed = raw.trim_ascii();
        if trimmed == "disabled" {
            return Ok(Self::Disabled);
        }
        if trimmed == "sccache" {
            return Ok(Self::Sccache);
        }
        if let Some(dir_raw) = trimmed.strip_prefix("target-dir:") {
            let dir = WorkingDir::try_new(dir_raw.to_owned())
                .map_err(|err| SharedBuildCacheModeError::InvalidTargetDir(err.to_string()))?;
            return Ok(Self::SharedTargetDir(dir));
        }
        Err(SharedBuildCacheModeError::UnknownMode(trimmed.to_owned()))
    }
}

impl serde::Serialize for SharedBuildCacheMode {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> serde::Deserialize<'de> for SharedBuildCacheMode {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        Self::from_str(&raw).map_err(serde::de::Error::custom)
    }
}

#[verin::domain(bytes(1..=128), each_char(ascii_alphanumeric | '_'), error_copy)]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct PosixEnvVarChars(String);

verin::verus! {
    /// Maximum number of [`OperationalEnvProfile`] entries accepted by
    /// [`ChildEnvPolicy::try_new`] (`3`).
    pub const MAX_OPERATIONAL_ENV_PROFILES: usize = 3;

    /// Maximum number of explicit [`OperationalEnvVarName`] entries permitted in a
    /// [`ChildEnvPolicy`] (`32`).
    pub const MAX_OPERATIONAL_ENV_VARS: usize = 32;

    /// Maximum number of explicit opt-in [`SecretEnvVarName`] entries permitted in
    /// a [`ChildEnvPolicy`] (`16`).
    pub const MAX_SECRET_ENV_VARS: usize = 16;

    const PROFILE_BIT_NETWORK_PROXY: u8 = 0b001;
    const PROFILE_BIT_CA_BUNDLE: u8 = 0b010;
    const PROFILE_BIT_CODEX_CONFIG: u8 = 0b100;
    const PROFILE_MASK_NETWORK_PROXY_AND_CA: u8 = 0b011;
    const PROFILE_MASK_ALL: u8 = 0b111;

    /// Typed error returned when constructing an [`EnvVarName`] fails POSIX validation.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub enum EnvVarNameError {
        /// Environment variable name was empty or exceeded 128 ASCII bytes.
        ByteLen {
            /// Actual UTF-8 byte length supplied by the caller.
            actual: usize,
        },
        /// Environment variable name contained a character outside `[A-Za-z0-9_]`.
        InvalidChar,
        /// Environment variable name started with an ASCII digit `0..=9`.
        LeadingDigit,
    }

    /// Specification predicate checking whether `b` is a valid POSIX environment
    /// variable start byte (`[A-Za-z_]`).
    pub open spec fn spec_is_posix_env_start_byte(b: u8) -> bool {
        (b'A' <= b && b <= b'Z') || (b'a' <= b && b <= b'z') || b == b'_'
    }

    /// Specification predicate checking whether `b` is a valid POSIX environment
    /// variable byte (`[A-Za-z0-9_]`).
    pub open spec fn spec_is_posix_env_char_byte(b: u8) -> bool {
        spec_is_posix_env_start_byte(b) || (b'0' <= b && b <= b'9')
    }

    /// Specification predicate checking whether `bytes` is a valid bounded POSIX
    /// environment variable name (`1..=128` bytes, `[A-Za-z_][A-Za-z0-9_]*`).
    pub open spec fn spec_is_valid_posix_env_name(bytes: Seq<u8>) -> bool {
        1 <= bytes.len()
            && bytes.len() <= 128
            && spec_is_posix_env_start_byte(bytes[0])
            && forall|i: int|
                0 <= i < bytes.len() ==> spec_is_posix_env_char_byte(#[trigger] bytes[i])
    }

    /// Specification helper converting an ASCII lowercase byte to uppercase.
    pub open spec fn spec_to_ascii_upper(b: u8) -> u8 {
        if b'a' <= b && b <= b'z' {
            (b - 32) as u8
        } else {
            b
        }
    }

    /// Specification predicate checking whether uppercase `needle` matches
    /// `haystack` ASCII case-insensitively at byte offset `start`.
    pub open spec fn spec_matches_at_ci(haystack: Seq<u8>, needle: Seq<u8>, start: int) -> bool {
        0 <= start
            && start + needle.len() <= haystack.len()
            && forall|j: int|
                0 <= j < needle.len()
                    ==> spec_to_ascii_upper(haystack[start + j]) == #[trigger] needle[j]
    }

    /// Specification predicate checking whether uppercase `needle` occurs
    /// ASCII case-insensitively anywhere inside `haystack`.
    pub open spec fn spec_contains_subseq_ci(haystack: Seq<u8>, needle: Seq<u8>) -> bool {
        exists|start: int|
            0 <= start
                && start + needle.len() <= haystack.len()
                && #[trigger] spec_matches_at_ci(haystack, needle, start)
    }

    /// Specification predicate classifying whether an environment variable name
    /// contains a secret-indicating token (ASCII case-insensitive).
    pub open spec fn spec_is_secret_like_bytes(bytes: Seq<u8>) -> bool {
        spec_contains_subseq_ci(bytes, seq![b'K', b'E', b'Y'])
            || spec_contains_subseq_ci(bytes, seq![b'S', b'E', b'C', b'R', b'E', b'T'])
            || spec_contains_subseq_ci(bytes, seq![b'T', b'O', b'K', b'E', b'N'])
            || spec_contains_subseq_ci(bytes, seq![b'P', b'A', b'S', b'S', b'W', b'O', b'R', b'D'])
            || spec_contains_subseq_ci(bytes, seq![b'P', b'A', b'S', b'S', b'W', b'D'])
            || spec_contains_subseq_ci(
                bytes,
                seq![b'C', b'R', b'E', b'D', b'E', b'N', b'T', b'I', b'A', b'L'],
            )
            || spec_contains_subseq_ci(bytes, seq![b'A', b'U', b'T', b'H'])
            || spec_contains_subseq_ci(bytes, seq![b'C', b'O', b'O', b'K', b'I', b'E'])
            || spec_contains_subseq_ci(bytes, seq![b'P', b'R', b'I', b'V', b'A', b'T', b'E'])
            || spec_contains_subseq_ci(
                bytes,
                seq![b'P', b'A', b'S', b'S', b'P', b'H', b'R', b'A', b'S', b'E'],
            )
            || spec_contains_subseq_ci(bytes, seq![b'B', b'E', b'A', b'R', b'E', b'R'])
    }

    /// Specification predicate checking whether `bytes` equals one of the 18
    /// baseline minimal OS environment variable names.
    pub open spec fn spec_is_base_env_name(bytes: Seq<u8>) -> bool {
        bytes =~= seq![b'P', b'A', b'T', b'H']
            || bytes =~= seq![b'H', b'O', b'M', b'E']
            || bytes =~= seq![b'U', b'S', b'E', b'R']
            || bytes =~= seq![b'L', b'O', b'G', b'N', b'A', b'M', b'E']
            || bytes =~= seq![b'S', b'H', b'E', b'L', b'L']
            || bytes =~= seq![b'T', b'E', b'R', b'M']
            || bytes =~= seq![b'L', b'A', b'N', b'G']
            || bytes =~= seq![b'T', b'M', b'P', b'D', b'I', b'R']
            || bytes =~= seq![b'C', b'A', b'R', b'G', b'O', b'_', b'H', b'O', b'M', b'E']
            || bytes =~= seq![b'R', b'U', b'S', b'T', b'U', b'P', b'_', b'H', b'O', b'M', b'E']
            || bytes =~= seq![b'L', b'C', b'_', b'A', b'L', b'L']
            || bytes =~= seq![b'L', b'C', b'_', b'C', b'T', b'Y', b'P', b'E']
            || bytes =~= seq![b'L', b'C', b'_', b'M', b'E', b'S', b'S', b'A', b'G', b'E', b'S']
            || bytes =~= seq![
                b'X', b'D', b'G', b'_', b'C', b'O', b'N', b'F', b'I', b'G', b'_', b'H', b'O',
                b'M', b'E',
            ]
            || bytes =~= seq![
                b'X', b'D', b'G', b'_', b'C', b'A', b'C', b'H', b'E', b'_', b'H', b'O', b'M',
                b'E',
            ]
            || bytes =~= seq![
                b'X', b'D', b'G', b'_', b'D', b'A', b'T', b'A', b'_', b'H', b'O', b'M', b'E',
            ]
            || bytes =~= seq![
                b'X', b'D', b'G', b'_', b'S', b'T', b'A', b'T', b'E', b'_', b'H', b'O', b'M',
                b'E',
            ]
            || bytes =~= seq![
                b'X', b'D', b'G', b'_', b'R', b'U', b'N', b'T', b'I', b'M', b'E', b'_', b'D',
                b'I', b'R',
            ]
    }

    /// Specification predicate checking whether `bytes` belongs to `profile`.
    pub open spec fn spec_is_profile_env_name(
        profile: OperationalEnvProfile,
        bytes: Seq<u8>,
    ) -> bool {
        match profile {
            OperationalEnvProfile::NetworkProxy => {
                bytes =~= seq![b'H', b'T', b'T', b'P', b'_', b'P', b'R', b'O', b'X', b'Y']
                    || bytes =~= seq![b'h', b't', b't', b'p', b'_', b'p', b'r', b'o', b'x', b'y']
                    || bytes =~= seq![
                        b'H', b'T', b'T', b'P', b'S', b'_', b'P', b'R', b'O', b'X', b'Y',
                    ]
                    || bytes =~= seq![
                        b'h', b't', b't', b'p', b's', b'_', b'p', b'r', b'o', b'x', b'y',
                    ]
                    || bytes =~= seq![b'A', b'L', b'L', b'_', b'P', b'R', b'O', b'X', b'Y']
                    || bytes =~= seq![b'a', b'l', b'l', b'_', b'p', b'r', b'o', b'x', b'y']
                    || bytes =~= seq![b'N', b'O', b'_', b'P', b'R', b'O', b'X', b'Y']
                    || bytes =~= seq![b'n', b'o', b'_', b'p', b'r', b'o', b'x', b'y']
            }
            OperationalEnvProfile::CaBundle => {
                bytes =~= seq![
                    b'S', b'S', b'L', b'_', b'C', b'E', b'R', b'T', b'_', b'F', b'I', b'L', b'E',
                ]
                    || bytes =~= seq![
                        b'S', b'S', b'L', b'_', b'C', b'E', b'R', b'T', b'_', b'D', b'I', b'R',
                    ]
                    || bytes =~= seq![
                        b'C', b'U', b'R', b'L', b'_', b'C', b'A', b'_', b'B', b'U', b'N', b'D',
                        b'L', b'E',
                    ]
            }
            OperationalEnvProfile::CodexConfig => {
                bytes =~= seq![b'C', b'O', b'D', b'E', b'X', b'_', b'H', b'O', b'M', b'E']
            }
        }
    }

    spec fn spec_check_matches_at_ci_from(
        haystack: Seq<u8>,
        needle: Seq<u8>,
        start: int,
        j: int,
    ) -> bool
        decreases needle.len() - j,
    {
        if j >= needle.len() {
            true
        } else if start < 0 || start + needle.len() > haystack.len() || j < 0 {
            false
        } else {
            spec_to_ascii_upper(haystack[start + j]) == needle[j]
                && spec_check_matches_at_ci_from(haystack, needle, start, j + 1)
        }
    }

    spec fn spec_check_contains_subseq_ci_from(
        haystack: Seq<u8>,
        needle: Seq<u8>,
        start: int,
    ) -> bool
        decreases (haystack.len() + 1) - start,
    {
        if start < 0 || start + needle.len() > haystack.len() {
            false
        } else {
            spec_check_matches_at_ci_from(haystack, needle, start, 0)
                || spec_check_contains_subseq_ci_from(haystack, needle, start + 1)
        }
    }

    spec fn spec_check_secret_like_bytes(bytes: Seq<u8>) -> bool {
        spec_check_contains_subseq_ci_from(bytes, seq![b'K', b'E', b'Y'], 0)
            || spec_check_contains_subseq_ci_from(bytes, seq![b'S', b'E', b'C', b'R', b'E', b'T'], 0)
            || spec_check_contains_subseq_ci_from(bytes, seq![b'T', b'O', b'K', b'E', b'N'], 0)
            || spec_check_contains_subseq_ci_from(
                bytes,
                seq![b'P', b'A', b'S', b'S', b'W', b'O', b'R', b'D'],
                0,
            )
            || spec_check_contains_subseq_ci_from(bytes, seq![b'P', b'A', b'S', b'S', b'W', b'D'], 0)
            || spec_check_contains_subseq_ci_from(
                bytes,
                seq![b'C', b'R', b'E', b'D', b'E', b'N', b'T', b'I', b'A', b'L'],
                0,
            )
            || spec_check_contains_subseq_ci_from(bytes, seq![b'A', b'U', b'T', b'H'], 0)
            || spec_check_contains_subseq_ci_from(bytes, seq![b'C', b'O', b'O', b'K', b'I', b'E'], 0)
            || spec_check_contains_subseq_ci_from(
                bytes,
                seq![b'P', b'R', b'I', b'V', b'A', b'T', b'E'],
                0,
            )
            || spec_check_contains_subseq_ci_from(
                bytes,
                seq![b'P', b'A', b'S', b'S', b'P', b'H', b'R', b'A', b'S', b'E'],
                0,
            )
            || spec_check_contains_subseq_ci_from(bytes, seq![b'B', b'E', b'A', b'R', b'E', b'R'], 0)
    }

    proof fn lemma_check_matches_at_ci_from_equiv(
        haystack: Seq<u8>,
        needle: Seq<u8>,
        start: int,
        j: int,
    )
        requires
            0 <= start,
            start + needle.len() <= haystack.len(),
            0 <= j <= needle.len(),
        ensures
            spec_check_matches_at_ci_from(haystack, needle, start, j) <==> forall|k: int|
                j <= k < needle.len()
                    ==> spec_to_ascii_upper(haystack[start + k]) == #[trigger] needle[k],
        decreases needle.len() - j,
    {
        if j < needle.len() {
            lemma_check_matches_at_ci_from_equiv(haystack, needle, start, j + 1);
        }
    }

    proof fn lemma_check_contains_subseq_ci_from_equiv(
        haystack: Seq<u8>,
        needle: Seq<u8>,
        start: int,
    )
        requires
            0 <= start,
            needle.len() > 0,
        ensures
            spec_check_contains_subseq_ci_from(haystack, needle, start) <==> exists|s: int|
                start <= s
                    && s + needle.len() <= haystack.len()
                    && #[trigger] spec_matches_at_ci(haystack, needle, s),
        decreases (haystack.len() + 1) - start,
    {
        if start + needle.len() <= haystack.len() {
            lemma_check_matches_at_ci_from_equiv(haystack, needle, start, 0);
            lemma_check_contains_subseq_ci_from_equiv(haystack, needle, start + 1);
            if spec_check_matches_at_ci_from(haystack, needle, start, 0) {
                assert(spec_matches_at_ci(haystack, needle, start));
            }
            if exists|s: int|
                start <= s
                    && s + needle.len() <= haystack.len()
                    && #[trigger] spec_matches_at_ci(haystack, needle, s)
            {
                let s = choose|s: int|
                    start <= s
                        && s + needle.len() <= haystack.len()
                        && #[trigger] spec_matches_at_ci(haystack, needle, s);
                if s == start {
                    assert(spec_check_matches_at_ci_from(haystack, needle, start, 0));
                } else {
                    assert(spec_matches_at_ci(haystack, needle, s));
                    assert(spec_check_contains_subseq_ci_from(haystack, needle, start + 1));
                }
            }
        }
    }

    proof fn lemma_check_secret_like_equiv(bytes: Seq<u8>)
        ensures
            spec_check_secret_like_bytes(bytes) <==> spec_is_secret_like_bytes(bytes),
    {
        lemma_check_contains_subseq_ci_from_equiv(bytes, seq![b'K', b'E', b'Y'], 0);
        lemma_check_contains_subseq_ci_from_equiv(bytes, seq![b'S', b'E', b'C', b'R', b'E', b'T'], 0);
        lemma_check_contains_subseq_ci_from_equiv(bytes, seq![b'T', b'O', b'K', b'E', b'N'], 0);
        lemma_check_contains_subseq_ci_from_equiv(
            bytes,
            seq![b'P', b'A', b'S', b'S', b'W', b'O', b'R', b'D'],
            0,
        );
        lemma_check_contains_subseq_ci_from_equiv(bytes, seq![b'P', b'A', b'S', b'S', b'W', b'D'], 0);
        lemma_check_contains_subseq_ci_from_equiv(
            bytes,
            seq![b'C', b'R', b'E', b'D', b'E', b'N', b'T', b'I', b'A', b'L'],
            0,
        );
        lemma_check_contains_subseq_ci_from_equiv(bytes, seq![b'A', b'U', b'T', b'H'], 0);
        lemma_check_contains_subseq_ci_from_equiv(bytes, seq![b'C', b'O', b'O', b'K', b'I', b'E'], 0);
        lemma_check_contains_subseq_ci_from_equiv(
            bytes,
            seq![b'P', b'R', b'I', b'V', b'A', b'T', b'E'],
            0,
        );
        lemma_check_contains_subseq_ci_from_equiv(
            bytes,
            seq![b'P', b'A', b'S', b'S', b'P', b'H', b'R', b'A', b'S', b'E'],
            0,
        );
        lemma_check_contains_subseq_ci_from_equiv(bytes, seq![b'B', b'E', b'A', b'R', b'E', b'R'], 0);
    }

    /// Proof that no baseline minimal OS environment variable name is secret-like.
    pub proof fn lemma_base_env_never_secret_like(bytes: Seq<u8>)
        requires
            spec_is_base_env_name(bytes),
        ensures
            !spec_is_secret_like_bytes(bytes),
    {
        lemma_check_secret_like_equiv(bytes);
        assert(!spec_check_secret_like_bytes(seq![b'P', b'A', b'T', b'H'])) by (compute_only);
        assert(!spec_check_secret_like_bytes(seq![b'H', b'O', b'M', b'E'])) by (compute_only);
        assert(!spec_check_secret_like_bytes(seq![b'U', b'S', b'E', b'R'])) by (compute_only);
        assert(!spec_check_secret_like_bytes(seq![b'L', b'O', b'G', b'N', b'A', b'M', b'E'])) by (compute_only);
        assert(!spec_check_secret_like_bytes(seq![b'S', b'H', b'E', b'L', b'L'])) by (compute_only);
        assert(!spec_check_secret_like_bytes(seq![b'T', b'E', b'R', b'M'])) by (compute_only);
        assert(!spec_check_secret_like_bytes(seq![b'L', b'A', b'N', b'G'])) by (compute_only);
        assert(!spec_check_secret_like_bytes(seq![b'T', b'M', b'P', b'D', b'I', b'R'])) by (compute_only);
        assert(!spec_check_secret_like_bytes(
            seq![b'C', b'A', b'R', b'G', b'O', b'_', b'H', b'O', b'M', b'E'],
        )) by (compute_only);
        assert(!spec_check_secret_like_bytes(
            seq![b'R', b'U', b'S', b'T', b'U', b'P', b'_', b'H', b'O', b'M', b'E'],
        )) by (compute_only);
        assert(!spec_check_secret_like_bytes(seq![b'L', b'C', b'_', b'A', b'L', b'L'])) by (compute_only);
        assert(!spec_check_secret_like_bytes(seq![b'L', b'C', b'_', b'C', b'T', b'Y', b'P', b'E'])) by (compute_only);
        assert(!spec_check_secret_like_bytes(
            seq![b'L', b'C', b'_', b'M', b'E', b'S', b'S', b'A', b'G', b'E', b'S'],
        )) by (compute_only);
        assert(!spec_check_secret_like_bytes(seq![
            b'X', b'D', b'G', b'_', b'C', b'O', b'N', b'F', b'I', b'G', b'_', b'H', b'O', b'M',
            b'E',
        ])) by (compute_only);
        assert(!spec_check_secret_like_bytes(seq![
            b'X', b'D', b'G', b'_', b'C', b'A', b'C', b'H', b'E', b'_', b'H', b'O', b'M', b'E',
        ])) by (compute_only);
        assert(!spec_check_secret_like_bytes(seq![
            b'X', b'D', b'G', b'_', b'D', b'A', b'T', b'A', b'_', b'H', b'O', b'M', b'E',
        ])) by (compute_only);
        assert(!spec_check_secret_like_bytes(seq![
            b'X', b'D', b'G', b'_', b'S', b'T', b'A', b'T', b'E', b'_', b'H', b'O', b'M', b'E',
        ])) by (compute_only);
        assert(!spec_check_secret_like_bytes(seq![
            b'X', b'D', b'G', b'_', b'R', b'U', b'N', b'T', b'I', b'M', b'E', b'_', b'D', b'I',
            b'R',
        ])) by (compute_only);
    }

    /// Proof that no [`OperationalEnvProfile`] variable name is secret-like.
    pub proof fn lemma_profile_env_never_secret_like(
        profile: OperationalEnvProfile,
        bytes: Seq<u8>,
    )
        requires
            spec_is_profile_env_name(profile, bytes),
        ensures
            !spec_is_secret_like_bytes(bytes),
    {
        lemma_check_secret_like_equiv(bytes);
        match profile {
            OperationalEnvProfile::NetworkProxy => {
                assert(!spec_check_secret_like_bytes(
                    seq![b'H', b'T', b'T', b'P', b'_', b'P', b'R', b'O', b'X', b'Y'],
                )) by (compute_only);
                assert(!spec_check_secret_like_bytes(
                    seq![b'h', b't', b't', b'p', b'_', b'p', b'r', b'o', b'x', b'y'],
                )) by (compute_only);
                assert(!spec_check_secret_like_bytes(seq![
                    b'H', b'T', b'T', b'P', b'S', b'_', b'P', b'R', b'O', b'X', b'Y',
                ])) by (compute_only);
                assert(!spec_check_secret_like_bytes(seq![
                    b'h', b't', b't', b'p', b's', b'_', b'p', b'r', b'o', b'x', b'y',
                ])) by (compute_only);
                assert(!spec_check_secret_like_bytes(
                    seq![b'A', b'L', b'L', b'_', b'P', b'R', b'O', b'X', b'Y'],
                )) by (compute_only);
                assert(!spec_check_secret_like_bytes(
                    seq![b'a', b'l', b'l', b'_', b'p', b'r', b'o', b'x', b'y'],
                )) by (compute_only);
                assert(!spec_check_secret_like_bytes(
                    seq![b'N', b'O', b'_', b'P', b'R', b'O', b'X', b'Y'],
                )) by (compute_only);
                assert(!spec_check_secret_like_bytes(
                    seq![b'n', b'o', b'_', b'p', b'r', b'o', b'x', b'y'],
                )) by (compute_only);
            }
            OperationalEnvProfile::CaBundle => {
                assert(!spec_check_secret_like_bytes(seq![
                    b'S', b'S', b'L', b'_', b'C', b'E', b'R', b'T', b'_', b'F', b'I', b'L', b'E',
                ])) by (compute_only);
                assert(!spec_check_secret_like_bytes(seq![
                    b'S', b'S', b'L', b'_', b'C', b'E', b'R', b'T', b'_', b'D', b'I', b'R',
                ])) by (compute_only);
                assert(!spec_check_secret_like_bytes(seq![
                    b'C', b'U', b'R', b'L', b'_', b'C', b'A', b'_', b'B', b'U', b'N', b'D', b'L',
                    b'E',
                ])) by (compute_only);
            }
            OperationalEnvProfile::CodexConfig => {
                assert(!spec_check_secret_like_bytes(
                    seq![b'C', b'O', b'D', b'E', b'X', b'_', b'H', b'O', b'M', b'E'],
                )) by (compute_only);
            }
        }
    }

    /// Specification predicate matching the two fixed shared Rust build-cache
    /// environment variable names (`CARGO_TARGET_DIR`, `RUSTC_WRAPPER`).
    pub open spec fn spec_is_build_cache_env_name(bytes: Seq<u8>) -> bool {
        bytes =~= seq![
            b'C', b'A', b'R', b'G', b'O', b'_', b'T', b'A', b'R', b'G', b'E', b'T', b'_', b'D',
            b'I', b'R',
        ]
            || bytes =~= seq![
                b'R', b'U', b'S', b'T', b'C', b'_', b'W', b'R', b'A', b'P', b'P', b'E', b'R',
            ]
    }

    /// Proof that neither fixed shared Rust build-cache environment variable
    /// (`CARGO_TARGET_DIR`, `RUSTC_WRAPPER`) is secret-like and both satisfy
    /// POSIX environment variable naming rules.
    pub proof fn lemma_build_cache_env_never_secret_like(bytes: Seq<u8>)
        requires
            spec_is_build_cache_env_name(bytes),
        ensures
            spec_is_valid_posix_env_name(bytes),
            !spec_is_secret_like_bytes(bytes),
    {
        lemma_check_secret_like_equiv(bytes);
        assert(!spec_check_secret_like_bytes(seq![
            b'C', b'A', b'R', b'G', b'O', b'_', b'T', b'A', b'R', b'G', b'E', b'T', b'_', b'D',
            b'I', b'R',
        ])) by (compute_only);
        assert(!spec_check_secret_like_bytes(seq![
            b'R', b'U', b'S', b'T', b'C', b'_', b'W', b'R', b'A', b'P', b'P', b'E', b'R',
        ])) by (compute_only);
        assert(spec_is_valid_posix_env_name(seq![
            b'C', b'A', b'R', b'G', b'O', b'_', b'T', b'A', b'R', b'G', b'E', b'T', b'_', b'D',
            b'I', b'R',
        ]));
        assert(spec_is_valid_posix_env_name(seq![
            b'R', b'U', b'S', b'T', b'C', b'_', b'W', b'R', b'A', b'P', b'P', b'E', b'R',
        ]));
    }

    #[inline]
    fn posix_byte_to_ascii_upper(b: u8) -> (out: u8)
        requires
            spec_is_posix_env_char_byte(b),
        ensures
            out == spec_to_ascii_upper(b),
    {
        if b >= b'a' {
            b - 32
        } else {
            b
        }
    }

    fn contains_subseq_ci(haystack: &[u8], needle: &[u8]) -> (out: bool)
        requires
            needle@.len() > 0,
            forall|i: int|
                0 <= i < haystack@.len() ==> spec_is_posix_env_char_byte(#[trigger] haystack@[i]),
        ensures
            out == spec_contains_subseq_ci(haystack@, needle@),
    {
        if haystack.len() < needle.len() {
            return false;
        }
        let limit = (haystack.len() - needle.len()) + 1;
        let mut start: usize = 0;
        while start < limit
            invariant
                needle@.len() > 0,
                needle@.len() <= haystack@.len(),
                haystack@.len() <= usize::MAX,
                limit == (haystack@.len() - needle@.len()) + 1,
                start <= limit,
                forall|i: int|
                    0 <= i < haystack@.len()
                        ==> spec_is_posix_env_char_byte(#[trigger] haystack@[i]),
                forall|s: int|
                    0 <= s < start ==> !#[trigger] spec_matches_at_ci(haystack@, needle@, s),
            decreases limit - start,
        {
            let mut j: usize = 0;
            let mut matched = true;
            while j < needle.len()
                invariant_except_break
                    matched,
                    forall|k: int|
                        0 <= k < j
                            ==> spec_to_ascii_upper(haystack@[start as int + k])
                                == #[trigger] needle@[k],
                invariant
                    needle@.len() > 0,
                    needle@.len() <= haystack@.len(),
                    haystack@.len() <= usize::MAX,
                    start < limit,
                    limit == (haystack@.len() - needle@.len()) + 1,
                    j <= needle@.len(),
                    forall|i: int|
                        0 <= i < haystack@.len()
                            ==> spec_is_posix_env_char_byte(#[trigger] haystack@[i]),
                ensures
                    matched ==> forall|k: int|
                        0 <= k < needle@.len()
                            ==> spec_to_ascii_upper(haystack@[start as int + k])
                                == #[trigger] needle@[k],
                    !matched ==> exists|k: int|
                        0 <= k < needle@.len()
                            && spec_to_ascii_upper(haystack@[start as int + k])
                                != #[trigger] needle@[k],
                decreases needle@.len() - j,
            {
                let h = haystack[start + j];
                if posix_byte_to_ascii_upper(h) != needle[j] {
                    matched = false;
                    proof {
                        assert(0 <= j as int && (j as int) < needle@.len());
                        assert(spec_to_ascii_upper(haystack@[start as int + j as int])
                            != needle@[j as int]);
                    }
                    break;
                }
                j += 1;
            }
            if matched {
                proof {
                    assert(spec_matches_at_ci(haystack@, needle@, start as int));
                }
                return true;
            }
            start += 1;
        }
        false
    }

    #[expect(
        clippy::byte_char_slices,
        reason = "Verus models explicit byte array literals transparently without opaque byte-str axioms"
    )]
    pub(crate) fn is_secret_like_posix_bytes(bytes: &[u8]) -> (out: bool)
        requires
            forall|i: int|
                0 <= i < bytes@.len() ==> spec_is_posix_env_char_byte(#[trigger] bytes@[i]),
        ensures
            out == spec_is_secret_like_bytes(bytes@),
    {
        let key: [u8; 3] = [b'K', b'E', b'Y'];
        let secret: [u8; 6] = [b'S', b'E', b'C', b'R', b'E', b'T'];
        let token: [u8; 5] = [b'T', b'O', b'K', b'E', b'N'];
        let password: [u8; 8] = [b'P', b'A', b'S', b'S', b'W', b'O', b'R', b'D'];
        let passwd: [u8; 6] = [b'P', b'A', b'S', b'S', b'W', b'D'];
        let credential: [u8; 10] = [b'C', b'R', b'E', b'D', b'E', b'N', b'T', b'I', b'A', b'L'];
        let auth: [u8; 4] = [b'A', b'U', b'T', b'H'];
        let cookie: [u8; 6] = [b'C', b'O', b'O', b'K', b'I', b'E'];
        let private: [u8; 7] = [b'P', b'R', b'I', b'V', b'A', b'T', b'E'];
        let passphrase: [u8; 10] = [b'P', b'A', b'S', b'S', b'P', b'H', b'R', b'A', b'S', b'E'];
        let bearer: [u8; 6] = [b'B', b'E', b'A', b'R', b'E', b'R'];

        proof {
            assert(key@ =~= seq![b'K', b'E', b'Y']);
            assert(secret@ =~= seq![b'S', b'E', b'C', b'R', b'E', b'T']);
            assert(token@ =~= seq![b'T', b'O', b'K', b'E', b'N']);
            assert(password@ =~= seq![b'P', b'A', b'S', b'S', b'W', b'O', b'R', b'D']);
            assert(passwd@ =~= seq![b'P', b'A', b'S', b'S', b'W', b'D']);
            assert(credential@ =~= seq![b'C', b'R', b'E', b'D', b'E', b'N', b'T', b'I', b'A', b'L']);
            assert(auth@ =~= seq![b'A', b'U', b'T', b'H']);
            assert(cookie@ =~= seq![b'C', b'O', b'O', b'K', b'I', b'E']);
            assert(private@ =~= seq![b'P', b'R', b'I', b'V', b'A', b'T', b'E']);
            assert(passphrase@ =~= seq![b'P', b'A', b'S', b'S', b'P', b'H', b'R', b'A', b'S', b'E']);
            assert(bearer@ =~= seq![b'B', b'E', b'A', b'R', b'E', b'R']);
        }

        contains_subseq_ci(bytes, &key)
            || contains_subseq_ci(bytes, &secret)
            || contains_subseq_ci(bytes, &token)
            || contains_subseq_ci(bytes, &password)
            || contains_subseq_ci(bytes, &passwd)
            || contains_subseq_ci(bytes, &credential)
            || contains_subseq_ci(bytes, &auth)
            || contains_subseq_ci(bytes, &cookie)
            || contains_subseq_ci(bytes, &private)
            || contains_subseq_ci(bytes, &passphrase)
            || contains_subseq_ci(bytes, &bearer)
    }

    /// Validated POSIX environment variable name (`1..=128` ASCII bytes matching
    /// `[A-Za-z_][A-Za-z0-9_]*`).
    ///
    /// Rejects empty strings, oversized names, leading ASCII digits, `=`, NUL,
    /// whitespace, control characters, and non-ASCII bytes at construction time.
    #[derive(Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
    pub struct EnvVarName {
        inner: PosixEnvVarChars,
    }

    #[cfg(verus_keep_ghost)]
    impl View for EnvVarName {
        type V = Seq<u8>;

        closed spec fn view(&self) -> Seq<u8> {
            self.inner@
        }
    }

    impl EnvVarName {
        #[verifier::type_invariant]
        closed spec fn inv(self) -> bool {
            spec_is_valid_posix_env_name(self.inner@)
        }

        fn from_chars_verified(chars: PosixEnvVarChars) -> (out: Result<Self, EnvVarNameError>)
            ensures
                match out {
                    Ok(name) => name@ == chars@ && spec_is_valid_posix_env_name(name@),
                    Err(_) => !spec_is_valid_posix_env_name(chars@),
                },
        {
            let first = chars.as_str().as_bytes()[0];
            if first <= b'9' {
                return Err(EnvVarNameError::LeadingDigit);
            }
            Ok(Self { inner: chars })
        }

        fn from_string_verified(raw: String) -> (out: Result<Self, EnvVarNameError>)
            ensures
                match out {
                    Ok(name) => name@ == vstd::utf8::encode_utf8(raw@)
                        && spec_is_valid_posix_env_name(name@),
                    Err(_) => !spec_is_valid_posix_env_name(vstd::utf8::encode_utf8(raw@)),
                },
        {
            let chars = match PosixEnvVarChars::try_new(raw) {
                Ok(valid) => valid,
                Err(PosixEnvVarCharsError::ByteLen { actual }) => {
                    return Err(EnvVarNameError::ByteLen { actual });
                }
                Err(PosixEnvVarCharsError::InvalidChar { .. }) => {
                    return Err(EnvVarNameError::InvalidChar);
                }
            };
            Self::from_chars_verified(chars)
        }

        /// Borrow the validated POSIX environment variable name as `&str`.
        #[inline]
        #[must_use]
        pub fn as_str(&self) -> (out: &str)
            ensures
                vstd::utf8::encode_utf8(out@) == self@,
                spec_is_valid_posix_env_name(self@),
        {
            proof {
                vstd::prelude::use_type_invariant(self);
            }
            self.inner.as_str()
        }

        /// Return `true` when this [`EnvVarName`] contains a secret-indicating
        /// token such as `KEY`, `SECRET`, `TOKEN`, `PASSWORD`, `AUTH`, or
        /// `CREDENTIAL` (ASCII case-insensitive).
        #[inline]
        #[must_use]
        pub fn is_secret_like(&self) -> (out: bool)
            ensures
                out == spec_is_secret_like_bytes(self@),
        {
            proof {
                vstd::prelude::use_type_invariant(self);
            }
            is_secret_like_posix_bytes(self.inner.as_str().as_bytes())
        }
    }

    /// Typed error returned when constructing an [`OperationalEnvVarName`] fails
    /// POSIX syntax validation or rejects a secret-shaped name.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub enum OperationalEnvVarNameError {
        /// Raw input was not a valid POSIX [`EnvVarName`].
        InvalidName(EnvVarNameError),
        /// Valid POSIX name matched a secret-indicating token and cannot be
        /// added to non-secret operational passthrough.
        SecretLikeName,
    }

    /// Validated non-secret operational environment variable name.
    ///
    /// Structurally rejects secret-shaped variable names (such as `*_API_KEY`,
    /// `*_SECRET`, `*_TOKEN`, `*_PASSWORD`, `*_AUTH`, `*_CREDENTIAL`) so
    /// operational passthrough cannot smuggle secret forwarding.
    #[derive(Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
    pub struct OperationalEnvVarName {
        inner: EnvVarName,
    }

    #[cfg(verus_keep_ghost)]
    impl View for OperationalEnvVarName {
        type V = Seq<u8>;

        closed spec fn view(&self) -> Seq<u8> {
            self.inner@
        }
    }

    impl OperationalEnvVarName {
        #[verifier::type_invariant]
        closed spec fn inv(self) -> bool {
            spec_is_valid_posix_env_name(self.inner@) && !spec_is_secret_like_bytes(self.inner@)
        }

        /// Validate that `name` is not secret-shaped and wrap it as an
        /// [`OperationalEnvVarName`].
        ///
        /// # Errors
        ///
        /// Returns [`OperationalEnvVarNameError::SecretLikeName`] when
        /// `name.is_secret_like()` is `true`.
        pub fn from_env_var_name(name: EnvVarName) -> (out: Result<
            Self,
            OperationalEnvVarNameError,
        >)
            ensures
                match out {
                    Ok(op) => op@ == name@
                        && spec_is_valid_posix_env_name(op@)
                        && !spec_is_secret_like_bytes(op@),
                    Err(OperationalEnvVarNameError::SecretLikeName) => spec_is_secret_like_bytes(
                        name@,
                    ),
                    Err(OperationalEnvVarNameError::InvalidName(_)) => false,
                },
        {
            proof {
                vstd::prelude::use_type_invariant(&name);
            }
            if name.is_secret_like() {
                return Err(OperationalEnvVarNameError::SecretLikeName);
            }
            Ok(Self { inner: name })
        }

        /// Borrow the validated non-secret environment variable name as `&str`.
        #[inline]
        #[must_use]
        pub fn as_str(&self) -> (out: &str)
            ensures
                vstd::utf8::encode_utf8(out@) == self@,
                spec_is_valid_posix_env_name(self@),
                !spec_is_secret_like_bytes(self@),
        {
            proof {
                vstd::prelude::use_type_invariant(self);
            }
            self.inner.as_str()
        }

        /// Borrow the underlying validated [`EnvVarName`].
        #[inline]
        #[must_use]
        pub fn as_env_var_name(&self) -> (out: &EnvVarName)
            ensures
                out@ == self@,
                spec_is_valid_posix_env_name(out@),
                !spec_is_secret_like_bytes(out@),
        {
            proof {
                vstd::prelude::use_type_invariant(self);
            }
            &self.inner
        }
    }

    /// Validated POSIX environment variable name nominated for explicit,
    /// scoped per-provider opt-in secret forwarding.
    ///
    /// Carries only the variable name — never its secret value — and remains
    /// nominally distinct from [`OperationalEnvVarName`] so operational and
    /// secret passthrough sets cannot be conflated.
    #[derive(Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
    pub struct SecretEnvVarName {
        inner: EnvVarName,
    }

    #[cfg(verus_keep_ghost)]
    impl View for SecretEnvVarName {
        type V = Seq<u8>;

        closed spec fn view(&self) -> Seq<u8> {
            self.inner@
        }
    }

    impl SecretEnvVarName {
        #[verifier::type_invariant]
        closed spec fn inv(self) -> bool {
            spec_is_valid_posix_env_name(self.inner@)
        }

        /// Wrap a validated [`EnvVarName`] as an explicit [`SecretEnvVarName`].
        #[inline]
        #[must_use]
        pub fn from_env_var_name(name: EnvVarName) -> (out: Self)
            ensures
                out@ == name@,
                spec_is_valid_posix_env_name(out@),
        {
            proof {
                vstd::prelude::use_type_invariant(&name);
            }
            Self { inner: name }
        }

        /// Borrow the validated secret environment variable name as `&str`.
        #[inline]
        #[must_use]
        pub fn as_str(&self) -> (out: &str)
            ensures
                vstd::utf8::encode_utf8(out@) == self@,
                spec_is_valid_posix_env_name(self@),
        {
            proof {
                vstd::prelude::use_type_invariant(self);
            }
            self.inner.as_str()
        }

        /// Borrow the underlying validated [`EnvVarName`].
        #[inline]
        #[must_use]
        pub fn as_env_var_name(&self) -> (out: &EnvVarName)
            ensures
                out@ == self@,
                spec_is_valid_posix_env_name(out@),
        {
            proof {
                vstd::prelude::use_type_invariant(self);
            }
            &self.inner
        }
    }

    /// Typed error returned when constructing or extending a [`ChildEnvPolicy`]
    /// exceeds bounded policy limits.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub enum ChildEnvPolicyError {
        /// More than `3` [`OperationalEnvProfile`] entries were supplied before
        /// deduplication.
        TooManyProfiles {
            /// Actual number of profiles supplied.
            actual: usize,
        },
        /// More than `32` explicit [`OperationalEnvVarName`] entries were
        /// supplied or would be exceeded.
        TooManyOperationalVars {
            /// Actual number of operational variable names.
            actual: usize,
        },
        /// More than `16` explicit opt-in [`SecretEnvVarName`] entries were
        /// supplied or would be exceeded.
        TooManySecretVars {
            /// Actual number of secret variable names.
            actual: usize,
        },
    }

    /// Spec-level bitmask bit for an [`OperationalEnvProfile`].
    pub open spec fn spec_profile_bit(profile: OperationalEnvProfile) -> u8 {
        match profile {
            OperationalEnvProfile::NetworkProxy => 1u8,
            OperationalEnvProfile::CaBundle => 2u8,
            OperationalEnvProfile::CodexConfig => 4u8,
        }
    }

    /// Spec-level check for whether `mask` enables `profile`.
    pub open spec fn spec_mask_has_profile(mask: u8, profile: OperationalEnvProfile) -> bool {
        (mask & spec_profile_bit(profile)) != 0
    }

    /// Spec-level membership check over a sequence of byte-slice variable names.
    pub open spec fn spec_seq_contains_bytes(list: Seq<Seq<u8>>, name: Seq<u8>) -> bool {
        exists|i: int| 0 <= i < list.len() && (#[trigger] list[i]) =~= name
    }

    /// Spec-level byte-sequence projection for [`OperationalEnvVarName`] lists.
    pub open spec fn spec_operational_var_views(
        list: Seq<OperationalEnvVarName>,
    ) -> Seq<Seq<u8>> {
        list.map_values(|v: OperationalEnvVarName| v@)
    }

    /// Spec-level byte-sequence projection for [`SecretEnvVarName`] lists.
    pub open spec fn spec_secret_var_views(list: Seq<SecretEnvVarName>) -> Seq<Seq<u8>> {
        list.map_values(|v: SecretEnvVarName| v@)
    }

    /// Spec-level membership check over a sequence of [`OperationalEnvProfile`] entries.
    pub open spec fn spec_profile_list_contains(
        profiles: Seq<OperationalEnvProfile>,
        target: OperationalEnvProfile,
    ) -> bool {
        exists|i: int| 0 <= i < profiles.len() && (#[trigger] profiles[i]) == target
    }

    /// Spec-level prefix equality over two byte sequences of length `len`.
    pub open spec fn spec_bytes_prefix_eq(a: Seq<u8>, b: Seq<u8>, len: int) -> bool {
        forall|k: int| 0 <= k < len ==> (#[trigger] a[k]) == b[k]
    }

    /// Spec-level witness that `a` is strictly lexicographically less than `b` at index `i`.
    pub open spec fn spec_bytes_diff_at(a: Seq<u8>, b: Seq<u8>, i: int) -> bool {
        0 <= i
            && i <= a.len()
            && i <= b.len()
            && spec_bytes_prefix_eq(a, b, i)
            && (
                (i < a.len() && i < b.len() && a[i] < b[i])
                    || (i == a.len() && i < b.len())
            )
    }

    /// Spec-level strict lexicographical ordering over byte sequences (`a < b`).
    pub open spec fn spec_bytes_lt(a: Seq<u8>, b: Seq<u8>) -> bool {
        exists|i: int| #[trigger] spec_bytes_diff_at(a, b, i)
    }

    /// Spec-level strict lexicographical sortedness over a sequence of byte-slice names.
    pub open spec fn spec_seq_strictly_sorted(list: Seq<Seq<u8>>) -> bool {
        forall|i: int, j: int|
            0 <= i < j < list.len() ==> spec_bytes_lt(#[trigger] list[i], #[trigger] list[j])
    }

    /// Spec-level duplicate-free predicate over a sequence of byte-slice names.
    pub open spec fn spec_seq_no_duplicates(list: Seq<Seq<u8>>) -> bool {
        forall|i: int, j: int|
            0 <= i < j < list.len() ==> !((#[trigger] list[i]) =~= (#[trigger] list[j]))
    }

    proof fn lemma_bytes_lt_irreflexive(a: Seq<u8>)
        ensures
            !spec_bytes_lt(a, a),
    {
        if spec_bytes_lt(a, a) {
            let i = choose|i: int| #[trigger] spec_bytes_diff_at(a, a, i);
            assert(spec_bytes_diff_at(a, a, i));
        }
    }

    proof fn lemma_bytes_lt_ne(a: Seq<u8>, b: Seq<u8>)
        requires
            spec_bytes_lt(a, b),
        ensures
            !(a =~= b),
    {
        if a =~= b {
            assert(spec_bytes_lt(a, a));
            lemma_bytes_lt_irreflexive(a);
        }
    }

    proof fn lemma_bytes_lt_asymmetric(a: Seq<u8>, b: Seq<u8>)
        requires
            spec_bytes_lt(a, b),
        ensures
            !spec_bytes_lt(b, a),
    {
        if spec_bytes_lt(b, a) {
            let i = choose|i: int| #[trigger] spec_bytes_diff_at(a, b, i);
            let j = choose|j: int| #[trigger] spec_bytes_diff_at(b, a, j);
            if i < j {
                assert(b[i] == a[i]);
            } else if j < i {
                assert(a[j] == b[j]);
            }
        }
    }

    proof fn lemma_bytes_lt_transitive(a: Seq<u8>, b: Seq<u8>, c: Seq<u8>)
        requires
            spec_bytes_lt(a, b),
            spec_bytes_lt(b, c),
        ensures
            spec_bytes_lt(a, c),
    {
        let i = choose|i: int| #[trigger] spec_bytes_diff_at(a, b, i);
        let j = choose|j: int| #[trigger] spec_bytes_diff_at(b, c, j);
        let m = if i <= j { i } else { j };
        assert forall|k: int| 0 <= k < m implies (#[trigger] a[k]) == c[k] by {
            assert(a[k] == b[k]);
            assert(b[k] == c[k]);
        };
        if i < j {
            if i < a.len() {
                assert(b[i] == c[i]);
            }
            assert(spec_bytes_diff_at(a, c, i));
        } else if j < i {
            assert(a[j] == b[j]);
            assert(spec_bytes_diff_at(a, c, j));
        } else {
            assert(spec_bytes_diff_at(a, c, i));
        }
    }

    proof fn lemma_strictly_sorted_implies_no_duplicates(list: Seq<Seq<u8>>)
        requires
            spec_seq_strictly_sorted(list),
        ensures
            spec_seq_no_duplicates(list),
    {
        assert forall|i: int, j: int|
            0 <= i < j < list.len() implies !((#[trigger] list[i]) =~= (#[trigger] list[j])) by {
            assert(spec_bytes_lt(list[i], list[j]));
            lemma_bytes_lt_ne(list[i], list[j]);
        };
    }

    /// Spec-level membership check against the minimal baseline OS allowlist.
    pub open spec fn spec_policy_allows_base(name: Seq<u8>) -> bool {
        spec_is_base_env_name(name)
    }

    /// Spec-level membership check against all active [`OperationalEnvProfile`]
    /// sets encoded in `mask`.
    pub open spec fn spec_policy_allows_profiles(mask: u8, name: Seq<u8>) -> bool {
        ||| (spec_mask_has_profile(mask, OperationalEnvProfile::NetworkProxy)
            && spec_is_profile_env_name(OperationalEnvProfile::NetworkProxy, name))
        ||| (spec_mask_has_profile(mask, OperationalEnvProfile::CaBundle)
            && spec_is_profile_env_name(OperationalEnvProfile::CaBundle, name))
        ||| (spec_mask_has_profile(mask, OperationalEnvProfile::CodexConfig)
            && spec_is_profile_env_name(OperationalEnvProfile::CodexConfig, name))
    }

    /// Ghost view of a [`ChildEnvPolicy`] used by formal policy theorems.
    pub ghost struct ChildEnvPolicyView {
        /// Bitmask of enabled [`OperationalEnvProfile`] entries (`0..=7`).
        pub profile_mask: u8,
        /// Explicit non-secret operational environment variable names.
        pub operational_vars: Seq<Seq<u8>>,
        /// Explicit per-provider opt-in secret environment variable names.
        pub secret_vars: Seq<Seq<u8>>,
    }

    /// Spec-level predicate returning `true` when `policy` allows forwarding
    /// environment variable `name`.
    pub open spec fn spec_policy_allows_name(policy: ChildEnvPolicyView, name: Seq<u8>) -> bool {
        ||| spec_policy_allows_base(name)
        ||| spec_policy_allows_profiles(policy.profile_mask, name)
        ||| spec_seq_contains_bytes(policy.operational_vars, name)
        ||| spec_seq_contains_bytes(policy.secret_vars, name)
    }

    fn profile_bit(profile: OperationalEnvProfile) -> (out: u8)
        ensures
            out == spec_profile_bit(profile),
            out <= PROFILE_MASK_ALL,
    {
        match profile {
            OperationalEnvProfile::NetworkProxy => PROFILE_BIT_NETWORK_PROXY,
            OperationalEnvProfile::CaBundle => PROFILE_BIT_CA_BUNDLE,
            OperationalEnvProfile::CodexConfig => PROFILE_BIT_CODEX_CONFIG,
        }
    }

    fn cmp_bytes_lex(a: &[u8], b: &[u8]) -> (out: i8)
        ensures
            out == -1i8 || out == 0i8 || out == 1i8,
            (out == -1i8) <==> spec_bytes_lt(a@, b@),
            (out == 0i8) <==> (a@ =~= b@),
            (out == 1i8) <==> spec_bytes_lt(b@, a@),
    {
        let min_len = if a.len() < b.len() { a.len() } else { b.len() };
        let mut i: usize = 0;
        while i < min_len
            invariant
                0 <= i <= min_len,
                min_len <= a@.len(),
                min_len <= b@.len(),
                min_len == if a@.len() < b@.len() { a@.len() } else { b@.len() },
                spec_bytes_prefix_eq(a@, b@, i as int),
            decreases min_len - i,
        {
            if a[i] < b[i] {
                proof {
                    assert(spec_bytes_diff_at(a@, b@, i as int));
                    assert(spec_bytes_lt(a@, b@));
                    lemma_bytes_lt_asymmetric(a@, b@);
                    lemma_bytes_lt_ne(a@, b@);
                }
                return -1;
            }
            if a[i] > b[i] {
                proof {
                    assert forall|k: int| 0 <= k < i as int implies (#[trigger] b@[k]) == a@[k] by {
                        assert(a@[k] == b@[k]);
                    };
                    assert(spec_bytes_diff_at(b@, a@, i as int));
                    assert(spec_bytes_lt(b@, a@));
                    lemma_bytes_lt_asymmetric(b@, a@);
                    lemma_bytes_lt_ne(b@, a@);
                }
                return 1;
            }
            i += 1;
        }
        if a.len() < b.len() {
            proof {
                assert(spec_bytes_diff_at(a@, b@, min_len as int));
                assert(spec_bytes_lt(a@, b@));
                lemma_bytes_lt_asymmetric(a@, b@);
                lemma_bytes_lt_ne(a@, b@);
            }
            return -1;
        }
        if a.len() > b.len() {
            proof {
                assert forall|k: int| 0 <= k < min_len as int implies (#[trigger] b@[k]) == a@[k] by {
                    assert(a@[k] == b@[k]);
                };
                assert(spec_bytes_diff_at(b@, a@, min_len as int));
                assert(spec_bytes_lt(b@, a@));
                lemma_bytes_lt_asymmetric(b@, a@);
                lemma_bytes_lt_ne(b@, a@);
            }
            return 1;
        }
        proof {
            assert(a@ =~= b@);
            lemma_bytes_lt_irreflexive(a@);
        }
        0
    }

    #[inline]
    fn bytes_eq(a: &[u8], b: &[u8]) -> (out: bool)
        ensures
            out == (a@ =~= b@),
    {
        cmp_bytes_lex(a, b) == 0
    }

    #[expect(
        clippy::byte_char_slices,
        reason = "Verus models explicit byte array literals transparently without opaque byte-str axioms"
    )]
    fn is_base_env_bytes(bytes: &[u8]) -> (out: bool)
        ensures
            out == spec_is_base_env_name(bytes@),
    {
        let b0: [u8; 4] = [b'P', b'A', b'T', b'H'];
        let b1: [u8; 4] = [b'H', b'O', b'M', b'E'];
        let b2: [u8; 4] = [b'U', b'S', b'E', b'R'];
        let b3: [u8; 7] = [b'L', b'O', b'G', b'N', b'A', b'M', b'E'];
        let b4: [u8; 5] = [b'S', b'H', b'E', b'L', b'L'];
        let b5: [u8; 4] = [b'T', b'E', b'R', b'M'];
        let b6: [u8; 4] = [b'L', b'A', b'N', b'G'];
        let b7: [u8; 6] = [b'T', b'M', b'P', b'D', b'I', b'R'];
        let b8: [u8; 10] = [b'C', b'A', b'R', b'G', b'O', b'_', b'H', b'O', b'M', b'E'];
        let b9: [u8; 11] = [b'R', b'U', b'S', b'T', b'U', b'P', b'_', b'H', b'O', b'M', b'E'];
        let b10: [u8; 6] = [b'L', b'C', b'_', b'A', b'L', b'L'];
        let b11: [u8; 8] = [b'L', b'C', b'_', b'C', b'T', b'Y', b'P', b'E'];
        let b12: [u8; 11] = [b'L', b'C', b'_', b'M', b'E', b'S', b'S', b'A', b'G', b'E', b'S'];
        let b13: [u8; 15] = [
            b'X', b'D', b'G', b'_', b'C', b'O', b'N', b'F', b'I', b'G', b'_', b'H', b'O', b'M',
            b'E',
        ];
        let b14: [u8; 14] = [
            b'X', b'D', b'G', b'_', b'C', b'A', b'C', b'H', b'E', b'_', b'H', b'O', b'M', b'E',
        ];
        let b15: [u8; 13] = [
            b'X', b'D', b'G', b'_', b'D', b'A', b'T', b'A', b'_', b'H', b'O', b'M', b'E',
        ];
        let b16: [u8; 14] = [
            b'X', b'D', b'G', b'_', b'S', b'T', b'A', b'T', b'E', b'_', b'H', b'O', b'M', b'E',
        ];
        let b17: [u8; 15] = [
            b'X', b'D', b'G', b'_', b'R', b'U', b'N', b'T', b'I', b'M', b'E', b'_', b'D', b'I',
            b'R',
        ];

        proof {
            assert(b0@ =~= seq![b'P', b'A', b'T', b'H']);
            assert(b1@ =~= seq![b'H', b'O', b'M', b'E']);
            assert(b2@ =~= seq![b'U', b'S', b'E', b'R']);
            assert(b3@ =~= seq![b'L', b'O', b'G', b'N', b'A', b'M', b'E']);
            assert(b4@ =~= seq![b'S', b'H', b'E', b'L', b'L']);
            assert(b5@ =~= seq![b'T', b'E', b'R', b'M']);
            assert(b6@ =~= seq![b'L', b'A', b'N', b'G']);
            assert(b7@ =~= seq![b'T', b'M', b'P', b'D', b'I', b'R']);
            assert(b8@ =~= seq![b'C', b'A', b'R', b'G', b'O', b'_', b'H', b'O', b'M', b'E']);
            assert(b9@ =~= seq![b'R', b'U', b'S', b'T', b'U', b'P', b'_', b'H', b'O', b'M', b'E']);
            assert(b10@ =~= seq![b'L', b'C', b'_', b'A', b'L', b'L']);
            assert(b11@ =~= seq![b'L', b'C', b'_', b'C', b'T', b'Y', b'P', b'E']);
            assert(b12@ =~= seq![b'L', b'C', b'_', b'M', b'E', b'S', b'S', b'A', b'G', b'E', b'S']);
            assert(b13@ =~= seq![
                b'X', b'D', b'G', b'_', b'C', b'O', b'N', b'F', b'I', b'G', b'_', b'H', b'O', b'M',
                b'E',
            ]);
            assert(b14@ =~= seq![
                b'X', b'D', b'G', b'_', b'C', b'A', b'C', b'H', b'E', b'_', b'H', b'O', b'M', b'E',
            ]);
            assert(b15@ =~= seq![
                b'X', b'D', b'G', b'_', b'D', b'A', b'T', b'A', b'_', b'H', b'O', b'M', b'E',
            ]);
            assert(b16@ =~= seq![
                b'X', b'D', b'G', b'_', b'S', b'T', b'A', b'T', b'E', b'_', b'H', b'O', b'M', b'E',
            ]);
            assert(b17@ =~= seq![
                b'X', b'D', b'G', b'_', b'R', b'U', b'N', b'T', b'I', b'M', b'E', b'_', b'D', b'I',
                b'R',
            ]);
        }

        bytes_eq(bytes, &b0)
            || bytes_eq(bytes, &b1)
            || bytes_eq(bytes, &b2)
            || bytes_eq(bytes, &b3)
            || bytes_eq(bytes, &b4)
            || bytes_eq(bytes, &b5)
            || bytes_eq(bytes, &b6)
            || bytes_eq(bytes, &b7)
            || bytes_eq(bytes, &b8)
            || bytes_eq(bytes, &b9)
            || bytes_eq(bytes, &b10)
            || bytes_eq(bytes, &b11)
            || bytes_eq(bytes, &b12)
            || bytes_eq(bytes, &b13)
            || bytes_eq(bytes, &b14)
            || bytes_eq(bytes, &b15)
            || bytes_eq(bytes, &b16)
            || bytes_eq(bytes, &b17)
    }

    #[expect(
        clippy::byte_char_slices,
        reason = "Verus models explicit byte array literals transparently without opaque byte-str axioms"
    )]
    fn is_profile_env_bytes(profile: OperationalEnvProfile, bytes: &[u8]) -> (out: bool)
        ensures
            out == spec_is_profile_env_name(profile, bytes@),
    {
        match profile {
            OperationalEnvProfile::NetworkProxy => {
                let p0: [u8; 10] = [b'H', b'T', b'T', b'P', b'_', b'P', b'R', b'O', b'X', b'Y'];
                let p1: [u8; 10] = [b'h', b't', b't', b'p', b'_', b'p', b'r', b'o', b'x', b'y'];
                let p2: [u8; 11] =
                    [b'H', b'T', b'T', b'P', b'S', b'_', b'P', b'R', b'O', b'X', b'Y'];
                let p3: [u8; 11] =
                    [b'h', b't', b't', b'p', b's', b'_', b'p', b'r', b'o', b'x', b'y'];
                let p4: [u8; 9] = [b'A', b'L', b'L', b'_', b'P', b'R', b'O', b'X', b'Y'];
                let p5: [u8; 9] = [b'a', b'l', b'l', b'_', b'p', b'r', b'o', b'x', b'y'];
                let p6: [u8; 8] = [b'N', b'O', b'_', b'P', b'R', b'O', b'X', b'Y'];
                let p7: [u8; 8] = [b'n', b'o', b'_', b'p', b'r', b'o', b'x', b'y'];
                proof {
                    assert(p0@ =~= seq![b'H', b'T', b'T', b'P', b'_', b'P', b'R', b'O', b'X', b'Y']);
                    assert(p1@ =~= seq![b'h', b't', b't', b'p', b'_', b'p', b'r', b'o', b'x', b'y']);
                    assert(p2@ =~= seq![
                        b'H', b'T', b'T', b'P', b'S', b'_', b'P', b'R', b'O', b'X', b'Y',
                    ]);
                    assert(p3@ =~= seq![
                        b'h', b't', b't', b'p', b's', b'_', b'p', b'r', b'o', b'x', b'y',
                    ]);
                    assert(p4@ =~= seq![b'A', b'L', b'L', b'_', b'P', b'R', b'O', b'X', b'Y']);
                    assert(p5@ =~= seq![b'a', b'l', b'l', b'_', b'p', b'r', b'o', b'x', b'y']);
                    assert(p6@ =~= seq![b'N', b'O', b'_', b'P', b'R', b'O', b'X', b'Y']);
                    assert(p7@ =~= seq![b'n', b'o', b'_', b'p', b'r', b'o', b'x', b'y']);
                }
                bytes_eq(bytes, &p0)
                    || bytes_eq(bytes, &p1)
                    || bytes_eq(bytes, &p2)
                    || bytes_eq(bytes, &p3)
                    || bytes_eq(bytes, &p4)
                    || bytes_eq(bytes, &p5)
                    || bytes_eq(bytes, &p6)
                    || bytes_eq(bytes, &p7)
            }
            OperationalEnvProfile::CaBundle => {
                let c0: [u8; 13] = [
                    b'S', b'S', b'L', b'_', b'C', b'E', b'R', b'T', b'_', b'F', b'I', b'L', b'E',
                ];
                let c1: [u8; 12] =
                    [b'S', b'S', b'L', b'_', b'C', b'E', b'R', b'T', b'_', b'D', b'I', b'R'];
                let c2: [u8; 14] = [
                    b'C', b'U', b'R', b'L', b'_', b'C', b'A', b'_', b'B', b'U', b'N', b'D', b'L',
                    b'E',
                ];
                proof {
                    assert(c0@ =~= seq![
                        b'S', b'S', b'L', b'_', b'C', b'E', b'R', b'T', b'_', b'F', b'I', b'L',
                        b'E',
                    ]);
                    assert(c1@ =~= seq![
                        b'S', b'S', b'L', b'_', b'C', b'E', b'R', b'T', b'_', b'D', b'I', b'R',
                    ]);
                    assert(c2@ =~= seq![
                        b'C', b'U', b'R', b'L', b'_', b'C', b'A', b'_', b'B', b'U', b'N', b'D',
                        b'L', b'E',
                    ]);
                }
                bytes_eq(bytes, &c0) || bytes_eq(bytes, &c1) || bytes_eq(bytes, &c2)
            }
            OperationalEnvProfile::CodexConfig => {
                let x0: [u8; 10] = [b'C', b'O', b'D', b'E', b'X', b'_', b'H', b'O', b'M', b'E'];
                proof {
                    assert(x0@ =~= seq![b'C', b'O', b'D', b'E', b'X', b'_', b'H', b'O', b'M', b'E']);
                }
                bytes_eq(bytes, &x0)
            }
        }
    }

    proof fn lemma_sorted_insert_preserves_order_and_membership(
        old_views: Seq<Seq<u8>>,
        new_views: Seq<Seq<u8>>,
        item: Seq<u8>,
        idx: int,
    )
        requires
            0 <= idx <= old_views.len(),
            new_views.len() == old_views.len() + 1,
            spec_seq_strictly_sorted(old_views),
            forall|i: int| 0 <= i < idx ==> spec_bytes_lt(#[trigger] old_views[i], item),
            idx < old_views.len() ==> spec_bytes_lt(item, old_views[idx]),
            new_views[idx] == item,
            forall|k: int| 0 <= k < idx ==> (#[trigger] new_views[k]) == old_views[k],
            forall|k: int| idx < k < new_views.len() ==> (#[trigger] new_views[k]) == old_views[k - 1],
        ensures
            !spec_seq_contains_bytes(old_views, item),
            spec_seq_strictly_sorted(new_views),
            spec_seq_no_duplicates(new_views),
            forall|x: Seq<u8>|
                #[trigger] spec_seq_contains_bytes(new_views, x)
                    <==> (spec_seq_contains_bytes(old_views, x) || x =~= item),
    {
        if spec_seq_contains_bytes(old_views, item) {
            let p = choose|p: int| 0 <= p < old_views.len() && (#[trigger] old_views[p]) =~= item;
            if p < idx {
                assert(spec_bytes_lt(old_views[p], item));
                lemma_bytes_lt_ne(old_views[p], item);
            } else if p == idx {
                assert(spec_bytes_lt(item, old_views[idx]));
                lemma_bytes_lt_ne(item, old_views[idx]);
            } else {
                assert(spec_bytes_lt(old_views[idx], old_views[p]));
                lemma_bytes_lt_transitive(item, old_views[idx], old_views[p]);
                lemma_bytes_lt_ne(item, old_views[p]);
            }
        }

        assert forall|i: int, j: int|
            0 <= i < j < new_views.len()
                implies spec_bytes_lt(#[trigger] new_views[i], #[trigger] new_views[j]) by {
            if j < idx {
                assert(new_views[i] == old_views[i]);
                assert(new_views[j] == old_views[j]);
            } else if j == idx {
                assert(new_views[i] == old_views[i]);
                assert(new_views[j] == item);
            } else if i == idx {
                assert(new_views[i] == item);
                assert(new_views[j] == old_views[j - 1]);
                if j - 1 > idx {
                    assert(spec_bytes_lt(old_views[idx], old_views[j - 1]));
                    lemma_bytes_lt_transitive(item, old_views[idx], old_views[j - 1]);
                }
            } else if i < idx {
                assert(new_views[i] == old_views[i]);
                assert(new_views[j] == old_views[j - 1]);
                assert(spec_bytes_lt(old_views[i], old_views[j - 1]));
            } else {
                assert(new_views[i] == old_views[i - 1]);
                assert(new_views[j] == old_views[j - 1]);
                assert(spec_bytes_lt(old_views[i - 1], old_views[j - 1]));
            }
        };
        lemma_strictly_sorted_implies_no_duplicates(new_views);

        assert forall|x: Seq<u8>|
            #[trigger] spec_seq_contains_bytes(new_views, x)
                <==> (spec_seq_contains_bytes(old_views, x) || x =~= item) by {
            if spec_seq_contains_bytes(new_views, x) {
                let p = choose|p: int| 0 <= p < new_views.len() && (#[trigger] new_views[p]) =~= x;
                if p < idx {
                    assert(old_views[p] =~= x);
                } else if p == idx {
                    assert(x =~= item);
                } else {
                    assert(old_views[p - 1] =~= x);
                }
            }
            if x =~= item {
                assert(new_views[idx] =~= x);
            } else if spec_seq_contains_bytes(old_views, x) {
                let p = choose|p: int| 0 <= p < old_views.len() && (#[trigger] old_views[p]) =~= x;
                if p < idx {
                    assert(new_views[p] =~= x);
                } else {
                    assert(new_views[p + 1] =~= x);
                }
            }
        };
    }

    proof fn lemma_sorted_absent_at_index(
        views: Seq<Seq<u8>>,
        item: Seq<u8>,
        idx: int,
    )
        requires
            0 <= idx <= views.len(),
            spec_seq_strictly_sorted(views),
            forall|i: int| 0 <= i < idx ==> spec_bytes_lt(#[trigger] views[i], item),
            idx < views.len() ==> spec_bytes_lt(item, views[idx]),
        ensures
            !spec_seq_contains_bytes(views, item),
    {
        if spec_seq_contains_bytes(views, item) {
            let p = choose|p: int| 0 <= p < views.len() && (#[trigger] views[p]) =~= item;
            if p < idx {
                assert(spec_bytes_lt(views[p], item));
                lemma_bytes_lt_ne(views[p], item);
            } else if p == idx {
                assert(spec_bytes_lt(item, views[idx]));
                lemma_bytes_lt_ne(item, views[idx]);
            } else {
                assert(spec_bytes_lt(views[idx], views[p]));
                lemma_bytes_lt_transitive(item, views[idx], views[p]);
                lemma_bytes_lt_ne(item, views[p]);
            }
        }
    }

    proof fn lemma_profile_bit_mask_update(
        prev_mask: u8,
        added: OperationalEnvProfile,
        probe: OperationalEnvProfile,
    )
        requires
            prev_mask <= PROFILE_MASK_ALL,
        ensures
            spec_mask_has_profile(prev_mask | spec_profile_bit(added), probe)
                <==> (spec_mask_has_profile(prev_mask, probe) || probe == added),
    {
        let bit = spec_profile_bit(added);
        let pbit = spec_profile_bit(probe);
        assert(((prev_mask | bit) & pbit) != 0 <==> ((prev_mask & pbit) != 0 || (bit & pbit) != 0))
            by (bit_vector);
        match (added, probe) {
            (OperationalEnvProfile::NetworkProxy, OperationalEnvProfile::NetworkProxy)
            | (OperationalEnvProfile::CaBundle, OperationalEnvProfile::CaBundle)
            | (OperationalEnvProfile::CodexConfig, OperationalEnvProfile::CodexConfig) => {
                assert((bit & pbit) != 0) by (bit_vector)
                    requires
                        bit == pbit,
                        bit == 1u8 || bit == 2u8 || bit == 4u8,
                ;
            }
            _ => {
                assert((bit & pbit) == 0) by (bit_vector)
                    requires
                        bit != pbit,
                        bit == 1u8 || bit == 2u8 || bit == 4u8,
                        pbit == 1u8 || pbit == 2u8 || pbit == 4u8,
                ;
            }
        }
    }

    fn insert_at_sorted_operational(
        list: &mut Vec<OperationalEnvVarName>,
        idx: usize,
        item: OperationalEnvVarName,
    )
        requires
            0 <= idx <= old(list)@.len(),
            old(list)@.len() < MAX_OPERATIONAL_ENV_VARS,
            spec_is_valid_posix_env_name(item@),
            !spec_is_secret_like_bytes(item@),
            spec_seq_strictly_sorted(spec_operational_var_views(old(list)@)),
            forall|i: int|
                0 <= i < idx
                    ==> spec_bytes_lt((#[trigger] old(list)@[i])@, item@),
            (idx as int) < old(list)@.len() ==> spec_bytes_lt(item@, old(list)@[idx as int]@),
            forall|i: int|
                0 <= i < old(list)@.len()
                    ==> spec_is_valid_posix_env_name((#[trigger] old(list)@[i])@)
                        && !spec_is_secret_like_bytes(old(list)@[i]@),
        ensures
            final(list)@.len() == old(list)@.len() + 1,
            final(list)@.len() <= MAX_OPERATIONAL_ENV_VARS,
            !spec_seq_contains_bytes(spec_operational_var_views(old(list)@), item@),
            spec_seq_strictly_sorted(spec_operational_var_views(final(list)@)),
            spec_seq_no_duplicates(spec_operational_var_views(final(list)@)),
            forall|x: Seq<u8>|
                #[trigger] spec_seq_contains_bytes(
                    spec_operational_var_views(final(list)@),
                    x,
                ) <==> (
                    spec_seq_contains_bytes(spec_operational_var_views(old(list)@), x)
                        || x =~= item@
                ),
            forall|i: int|
                0 <= i < final(list)@.len()
                    ==> spec_is_valid_posix_env_name((#[trigger] final(list)@[i])@)
                        && !spec_is_secret_like_bytes(final(list)@[i]@),
    {
        list.insert(idx, item);
        proof {
            let old_views = spec_operational_var_views(old(list)@);
            let new_views = spec_operational_var_views(list@);
            assert(new_views.len() == old_views.len() + 1);
            assert(new_views[idx as int] == item@);
            assert forall|i: int| 0 <= i < idx as int implies spec_bytes_lt(
                #[trigger] old_views[i],
                item@,
            ) by {
                assert(old_views[i] == old(list)@[i]@);
            };
            assert forall|k: int| 0 <= k < idx as int implies (#[trigger] new_views[k])
                == old_views[k] by {
                assert(list@[k] == old(list)@[k]);
            };
            assert forall|k: int| (idx as int) < k < new_views.len() implies (#[trigger] new_views[k])
                == old_views[k - 1] by {
                assert(list@[k] == old(list)@[k - 1]);
            };
            lemma_sorted_insert_preserves_order_and_membership(
                old_views,
                new_views,
                item@,
                idx as int,
            );
        }
    }

    fn insert_at_sorted_secret(
        list: &mut Vec<SecretEnvVarName>,
        idx: usize,
        item: SecretEnvVarName,
    )
        requires
            0 <= idx <= old(list)@.len(),
            old(list)@.len() < MAX_SECRET_ENV_VARS,
            spec_is_valid_posix_env_name(item@),
            spec_seq_strictly_sorted(spec_secret_var_views(old(list)@)),
            forall|i: int|
                0 <= i < idx
                    ==> spec_bytes_lt((#[trigger] old(list)@[i])@, item@),
            (idx as int) < old(list)@.len() ==> spec_bytes_lt(item@, old(list)@[idx as int]@),
            forall|i: int|
                0 <= i < old(list)@.len()
                    ==> spec_is_valid_posix_env_name((#[trigger] old(list)@[i])@),
        ensures
            final(list)@.len() == old(list)@.len() + 1,
            final(list)@.len() <= MAX_SECRET_ENV_VARS,
            !spec_seq_contains_bytes(spec_secret_var_views(old(list)@), item@),
            spec_seq_strictly_sorted(spec_secret_var_views(final(list)@)),
            spec_seq_no_duplicates(spec_secret_var_views(final(list)@)),
            forall|x: Seq<u8>|
                #[trigger] spec_seq_contains_bytes(spec_secret_var_views(final(list)@), x) <==> (
                    spec_seq_contains_bytes(spec_secret_var_views(old(list)@), x) || x =~= item@
                ),
            forall|i: int|
                0 <= i < final(list)@.len()
                    ==> spec_is_valid_posix_env_name((#[trigger] final(list)@[i])@),
    {
        list.insert(idx, item);
        proof {
            let old_views = spec_secret_var_views(old(list)@);
            let new_views = spec_secret_var_views(list@);
            assert(new_views.len() == old_views.len() + 1);
            assert(new_views[idx as int] == item@);
            assert forall|i: int| 0 <= i < idx as int implies spec_bytes_lt(
                #[trigger] old_views[i],
                item@,
            ) by {
                assert(old_views[i] == old(list)@[i]@);
            };
            assert forall|k: int| 0 <= k < idx as int implies (#[trigger] new_views[k])
                == old_views[k] by {
                assert(list@[k] == old(list)@[k]);
            };
            assert forall|k: int| (idx as int) < k < new_views.len() implies (#[trigger] new_views[k])
                == old_views[k - 1] by {
                assert(list@[k] == old(list)@[k - 1]);
            };
            lemma_sorted_insert_preserves_order_and_membership(
                old_views,
                new_views,
                item@,
                idx as int,
            );
        }
    }

    fn insert_sorted_unique_operational(
        list: &mut Vec<OperationalEnvVarName>,
        item: OperationalEnvVarName,
    )
        requires
            old(list)@.len() < MAX_OPERATIONAL_ENV_VARS,
            spec_seq_strictly_sorted(spec_operational_var_views(old(list)@)),
            forall|i: int|
                0 <= i < old(list)@.len()
                    ==> spec_is_valid_posix_env_name((#[trigger] old(list)@[i])@)
                        && !spec_is_secret_like_bytes(old(list)@[i]@),
        ensures
            final(list)@.len() <= old(list)@.len() + 1,
            final(list)@.len() <= MAX_OPERATIONAL_ENV_VARS,
            spec_seq_strictly_sorted(spec_operational_var_views(final(list)@)),
            spec_seq_no_duplicates(spec_operational_var_views(final(list)@)),
            forall|x: Seq<u8>|
                #[trigger] spec_seq_contains_bytes(
                    spec_operational_var_views(final(list)@),
                    x,
                ) <==> (
                    spec_seq_contains_bytes(spec_operational_var_views(old(list)@), x)
                        || x =~= item@
                ),
            spec_seq_contains_bytes(spec_operational_var_views(old(list)@), item@)
                ==> spec_operational_var_views(final(list)@)
                    =~= spec_operational_var_views(old(list)@),
            !spec_seq_contains_bytes(spec_operational_var_views(old(list)@), item@)
                ==> final(list)@.len() == old(list)@.len() + 1,
            forall|i: int|
                0 <= i < final(list)@.len()
                    ==> spec_is_valid_posix_env_name((#[trigger] final(list)@[i])@)
                        && !spec_is_secret_like_bytes(final(list)@[i]@),
    {
        proof {
            vstd::prelude::use_type_invariant(&item);
        }
        let mut idx: usize = 0;
        while idx < list.len()
            invariant
                0 <= idx <= list@.len(),
                list@ == old(list)@,
                list@.len() < MAX_OPERATIONAL_ENV_VARS,
                spec_seq_strictly_sorted(spec_operational_var_views(list@)),
                forall|i: int| 0 <= i < idx ==> spec_bytes_lt((#[trigger] list@[i])@, item@),
                forall|i: int|
                    0 <= i < list@.len()
                        ==> spec_is_valid_posix_env_name((#[trigger] list@[i])@)
                            && !spec_is_secret_like_bytes(list@[i]@),
            ensures
                (idx as int) < list@.len() ==> spec_bytes_lt(item@, list@[idx as int]@),
            decreases list@.len() - idx,
        {
            let entry_bytes = list[idx].as_str().as_bytes();
            let item_bytes = item.as_str().as_bytes();
            let ord = cmp_bytes_lex(entry_bytes, item_bytes);
            if ord == 0 {
                proof {
                    let views = spec_operational_var_views(list@);
                    assert(views[idx as int] =~= item@);
                    assert(spec_seq_contains_bytes(views, item@));
                    lemma_strictly_sorted_implies_no_duplicates(views);
                }
                return;
            }
            if ord > 0 {
                proof {
                    assert(spec_bytes_lt(item@, list@[idx as int]@));
                }
                break;
            }
            proof {
                assert(spec_bytes_lt(list@[idx as int]@, item@));
            }
            idx += 1;
        }
        insert_at_sorted_operational(list, idx, item);
    }

    fn insert_sorted_unique_secret(
        list: &mut Vec<SecretEnvVarName>,
        item: SecretEnvVarName,
    )
        requires
            old(list)@.len() < MAX_SECRET_ENV_VARS,
            spec_seq_strictly_sorted(spec_secret_var_views(old(list)@)),
            forall|i: int|
                0 <= i < old(list)@.len()
                    ==> spec_is_valid_posix_env_name((#[trigger] old(list)@[i])@),
        ensures
            final(list)@.len() <= old(list)@.len() + 1,
            final(list)@.len() <= MAX_SECRET_ENV_VARS,
            spec_seq_strictly_sorted(spec_secret_var_views(final(list)@)),
            spec_seq_no_duplicates(spec_secret_var_views(final(list)@)),
            forall|x: Seq<u8>|
                #[trigger] spec_seq_contains_bytes(spec_secret_var_views(final(list)@), x) <==> (
                    spec_seq_contains_bytes(spec_secret_var_views(old(list)@), x) || x =~= item@
                ),
            spec_seq_contains_bytes(spec_secret_var_views(old(list)@), item@)
                ==> spec_secret_var_views(final(list)@) =~= spec_secret_var_views(old(list)@),
            !spec_seq_contains_bytes(spec_secret_var_views(old(list)@), item@)
                ==> final(list)@.len() == old(list)@.len() + 1,
            forall|i: int|
                0 <= i < final(list)@.len()
                    ==> spec_is_valid_posix_env_name((#[trigger] final(list)@[i])@),
    {
        proof {
            vstd::prelude::use_type_invariant(&item);
        }
        let mut idx: usize = 0;
        while idx < list.len()
            invariant
                0 <= idx <= list@.len(),
                list@ == old(list)@,
                list@.len() < MAX_SECRET_ENV_VARS,
                spec_seq_strictly_sorted(spec_secret_var_views(list@)),
                forall|i: int| 0 <= i < idx ==> spec_bytes_lt((#[trigger] list@[i])@, item@),
                forall|i: int|
                    0 <= i < list@.len() ==> spec_is_valid_posix_env_name((#[trigger] list@[i])@),
            ensures
                (idx as int) < list@.len() ==> spec_bytes_lt(item@, list@[idx as int]@),
            decreases list@.len() - idx,
        {
            let entry_bytes = list[idx].as_str().as_bytes();
            let item_bytes = item.as_str().as_bytes();
            let ord = cmp_bytes_lex(entry_bytes, item_bytes);
            if ord == 0 {
                proof {
                    let views = spec_secret_var_views(list@);
                    assert(views[idx as int] =~= item@);
                    assert(spec_seq_contains_bytes(views, item@));
                    lemma_strictly_sorted_implies_no_duplicates(views);
                }
                return;
            }
            if ord > 0 {
                proof {
                    assert(spec_bytes_lt(item@, list@[idx as int]@));
                }
                break;
            }
            proof {
                assert(spec_bytes_lt(list@[idx as int]@, item@));
            }
            idx += 1;
        }
        insert_at_sorted_secret(list, idx, item);
    }

    /// Bounded, validated child-process environment passthrough policy.
    ///
    /// Separates:
    /// 1. The minimal non-secret OS baseline ([`BASE_ALLOWED_CHILD_ENV_EXACT`]).
    /// 2. Closed non-secret [`OperationalEnvProfile`] sets and validated
    ///    [`OperationalEnvVarName`] entries (never secret-shaped).
    /// 3. Explicit per-provider opt-in [`SecretEnvVarName`] entries (empty by
    ///    default; forwarded only to the declaring process scope).
    ///
    /// Stores only variable names — never parent environment values.
    #[derive(Debug, PartialEq, Eq, Hash)]
    pub struct ChildEnvPolicy {
        profile_mask: u8,
        operational_vars: Vec<OperationalEnvVarName>,
        secret_vars: Vec<SecretEnvVarName>,
        build_cache: SharedBuildCacheMode,
    }

    #[cfg(verus_keep_ghost)]
    impl View for ChildEnvPolicy {
        type V = ChildEnvPolicyView;

        closed spec fn view(&self) -> ChildEnvPolicyView {
            ChildEnvPolicyView {
                profile_mask: self.profile_mask,
                operational_vars: spec_operational_var_views(self.operational_vars@),
                secret_vars: spec_secret_var_views(self.secret_vars@),
            }
        }
    }

    proof fn lemma_non_secret_layers_forbid_secret(tracked policy: &ChildEnvPolicy, name: Seq<u8>)
        requires
            spec_is_secret_like_bytes(name),
        ensures
            !spec_policy_allows_base(name),
            !spec_policy_allows_profiles(policy@.profile_mask, name),
            !spec_seq_contains_bytes(policy@.operational_vars, name),
    {
        vstd::prelude::use_type_invariant(policy);
        if spec_is_base_env_name(name) {
            lemma_base_env_never_secret_like(name);
        }
        if spec_is_profile_env_name(OperationalEnvProfile::NetworkProxy, name) {
            lemma_profile_env_never_secret_like(OperationalEnvProfile::NetworkProxy, name);
        }
        if spec_is_profile_env_name(OperationalEnvProfile::CaBundle, name) {
            lemma_profile_env_never_secret_like(OperationalEnvProfile::CaBundle, name);
        }
        if spec_is_profile_env_name(OperationalEnvProfile::CodexConfig, name) {
            lemma_profile_env_never_secret_like(OperationalEnvProfile::CodexConfig, name);
        }
        if spec_seq_contains_bytes(policy@.operational_vars, name) {
            let i = choose|i: int|
                0 <= i < policy@.operational_vars.len()
                    && (#[trigger] policy@.operational_vars[i]) =~= name;
            assert(policy@.operational_vars[i] == policy.operational_vars@[i]@);
            assert(!spec_is_secret_like_bytes(policy.operational_vars@[i]@));
        }
    }

    /// Proves that any [`ChildEnvPolicy`] without explicit opt-in secrets never
    /// permits a secret-shaped environment variable name.
    pub proof fn lemma_operational_only_forbids_secrets(
        tracked policy: &ChildEnvPolicy,
        name: Seq<u8>,
    )
        requires
            policy@.secret_vars.len() == 0,
            spec_is_secret_like_bytes(name),
        ensures
            !spec_policy_allows_name(policy@, name),
    {
        lemma_non_secret_layers_forbid_secret(policy, name);
    }

    /// Proves strict per-provider secret isolation across the full admitted
    /// [`SecretEnvVarName`] domain (both secret-shaped and custom non-secret-shaped
    /// valid POSIX names): any admitted secret declared on `provider_a` is
    /// allowed for `provider_a` and forbidden for any sibling `provider_b` that
    /// does not independently allow it through baseline, enabled profiles,
    /// operational variables, or its own `secret_vars`.
    pub proof fn lemma_per_provider_secret_isolation_full_domain(
        tracked provider_a: &ChildEnvPolicy,
        tracked provider_b: &ChildEnvPolicy,
        secret_name: Seq<u8>,
    )
        requires
            spec_is_valid_posix_env_name(secret_name),
            spec_seq_contains_bytes(provider_a@.secret_vars, secret_name),
            !spec_policy_allows_base(secret_name),
            !spec_policy_allows_profiles(provider_b@.profile_mask, secret_name),
            !spec_seq_contains_bytes(provider_b@.operational_vars, secret_name),
            !spec_seq_contains_bytes(provider_b@.secret_vars, secret_name),
        ensures
            spec_policy_allows_name(provider_a@, secret_name),
            !spec_policy_allows_name(provider_b@, secret_name),
    {
    }

    /// Proves strict per-provider secret isolation directly over the typed
    /// [`SecretEnvVarName`] domain: declaring `secret` on `provider_a` allows it
    /// on `provider_a` and never admits it on a sibling `provider_b` unless
    /// `provider_b` independently allows `secret` in its own baseline, profiles,
    /// operational variables, or `secret_vars`.
    pub proof fn lemma_admitted_secret_non_interference(
        tracked provider_a: &ChildEnvPolicy,
        tracked provider_b: &ChildEnvPolicy,
        tracked secret: &SecretEnvVarName,
    )
        requires
            spec_seq_contains_bytes(provider_a@.secret_vars, secret@),
            !spec_policy_allows_base(secret@),
            !spec_policy_allows_profiles(provider_b@.profile_mask, secret@),
            !spec_seq_contains_bytes(provider_b@.operational_vars, secret@),
            !spec_seq_contains_bytes(provider_b@.secret_vars, secret@),
        ensures
            spec_policy_allows_name(provider_a@, secret@),
            !spec_policy_allows_name(provider_b@, secret@),
    {
        vstd::prelude::use_type_invariant(secret);
        lemma_per_provider_secret_isolation_full_domain(provider_a, provider_b, secret@);
    }

    /// Proves unconditional per-provider secret isolation for secret-shaped
    /// variables: because baseline, profiles, and operational variables can
    /// never match a secret-shaped name, declaring `secret_name` on `provider_a`
    /// allows it for `provider_a` and forbids it on any sibling `provider_b`
    /// whose `secret_vars` omits `secret_name`.
    pub proof fn lemma_per_provider_secret_isolation(
        tracked provider_a: &ChildEnvPolicy,
        tracked provider_b: &ChildEnvPolicy,
        secret_name: Seq<u8>,
    )
        requires
            spec_is_secret_like_bytes(secret_name),
            spec_seq_contains_bytes(provider_a@.secret_vars, secret_name),
            !spec_seq_contains_bytes(provider_b@.secret_vars, secret_name),
        ensures
            spec_policy_allows_name(provider_a@, secret_name),
            !spec_policy_allows_name(provider_b@, secret_name),
    {
        vstd::prelude::use_type_invariant(provider_a);
        let idx = choose|i: int|
            0 <= i < provider_a@.secret_vars.len()
                && (#[trigger] provider_a@.secret_vars[i]) =~= secret_name;
        assert(provider_a@.secret_vars[idx] == provider_a.secret_vars@[idx]@);
        assert(spec_is_valid_posix_env_name(secret_name));
        lemma_non_secret_layers_forbid_secret(provider_b, secret_name);
        lemma_per_provider_secret_isolation_full_domain(provider_a, provider_b, secret_name);
    }

    impl ChildEnvPolicy {
        #[verifier::type_invariant]
        closed spec fn inv(self) -> bool {
            &&& self.profile_mask <= PROFILE_MASK_ALL
            &&& self.operational_vars@.len() <= MAX_OPERATIONAL_ENV_VARS
            &&& self.secret_vars@.len() <= MAX_SECRET_ENV_VARS
            &&& spec_seq_strictly_sorted(
                self.operational_vars@.map_values(|v: OperationalEnvVarName| v@),
            )
            &&& spec_seq_strictly_sorted(
                self.secret_vars@.map_values(|v: SecretEnvVarName| v@),
            )
            &&& forall|i: int|
                0 <= i < self.operational_vars@.len()
                    ==> spec_is_valid_posix_env_name((#[trigger] self.operational_vars@[i])@)
                        && !spec_is_secret_like_bytes(self.operational_vars@[i]@)
            &&& forall|i: int|
                0 <= i < self.secret_vars@.len()
                    ==> spec_is_valid_posix_env_name((#[trigger] self.secret_vars@[i])@)
        }

        /// The build cache mode, which [`ChildEnvPolicyView`] leaves out.
        pub closed spec fn spec_build_cache(&self) -> SharedBuildCacheMode {
            self.build_cache
        }

        /// Construct the minimal non-secret baseline policy (`0` profiles,
        /// `0` extra operational variables, `0` secrets).
        #[must_use]
        pub fn minimal() -> (out: Self)
            ensures
                out@.profile_mask == 0,
                out@.operational_vars.len() == 0,
                out@.secret_vars.len() == 0,
                out.spec_build_cache() == SharedBuildCacheMode::Disabled,
        {
            Self {
                profile_mask: 0,
                operational_vars: Vec::new(),
                secret_vars: Vec::new(),
                build_cache: SharedBuildCacheMode::Disabled,
            }
        }

        /// Construct the operational policy enabling [`OperationalEnvProfile::NetworkProxy`]
        /// and [`OperationalEnvProfile::CaBundle`] with `0` secrets.
        #[must_use]
        pub fn network_proxy_and_ca() -> (out: Self)
            ensures
                out@.profile_mask == 3u8,
                out@.operational_vars.len() == 0,
                out@.secret_vars.len() == 0,
                out.spec_build_cache() == SharedBuildCacheMode::Disabled,
        {
            Self {
                profile_mask: PROFILE_MASK_NETWORK_PROXY_AND_CA,
                operational_vars: Vec::new(),
                secret_vars: Vec::new(),
                build_cache: SharedBuildCacheMode::Disabled,
            }
        }

        /// Construct the operational policy enabling network proxy, CA bundle,
        /// and Codex CLI configuration profiles with `0` secrets.
        #[must_use]
        pub fn codex_operational() -> (out: Self)
            ensures
                out@.profile_mask == 7u8,
                out@.operational_vars.len() == 0,
                out@.secret_vars.len() == 0,
                out.spec_build_cache() == SharedBuildCacheMode::Disabled,
        {
            Self {
                profile_mask: PROFILE_MASK_ALL,
                operational_vars: Vec::new(),
                secret_vars: Vec::new(),
                build_cache: SharedBuildCacheMode::Disabled,
            }
        }

        /// Enable an [`OperationalEnvProfile`] on this policy without adding
        /// any secret variables.
        #[must_use]
        pub fn with_profile(self, profile: OperationalEnvProfile) -> (out: Self)
            ensures
                out@.profile_mask == (self@.profile_mask | spec_profile_bit(profile)),
                out@.operational_vars == self@.operational_vars,
                out@.secret_vars == self@.secret_vars,
                out.spec_build_cache() == self.spec_build_cache(),
                forall|p: OperationalEnvProfile|
                    #[trigger] spec_mask_has_profile(out@.profile_mask, p)
                        <==> (spec_mask_has_profile(self@.profile_mask, p) || p == profile),
        {
            proof {
                vstd::prelude::use_type_invariant(&self);
            }
            let bit = profile_bit(profile);
            let mask = self.profile_mask | bit;
            proof {
                let prev = self.profile_mask;
                assert((prev | bit) <= PROFILE_MASK_ALL) by (bit_vector)
                    requires
                        prev <= PROFILE_MASK_ALL,
                        bit <= PROFILE_MASK_ALL,
                ;
                assert forall|p: OperationalEnvProfile|
                    #[trigger] spec_mask_has_profile(mask, p)
                        <==> (spec_mask_has_profile(prev, p) || p == profile) by {
                    lemma_profile_bit_mask_update(prev, profile, p);
                };
            }
            Self {
                profile_mask: mask,
                operational_vars: self.operational_vars,
                secret_vars: self.secret_vars,
                build_cache: self.build_cache,
            }
        }

        /// Configure the closed [`SharedBuildCacheMode`] injected into child
        /// processes without weakening secret isolation.
        #[must_use]
        pub fn with_build_cache(self, build_cache: SharedBuildCacheMode) -> (out: Self)
            ensures
                out@ == self@,
                out.spec_build_cache() == build_cache,
        {
            proof {
                vstd::prelude::use_type_invariant(&self);
            }
            Self {
                profile_mask: self.profile_mask,
                operational_vars: self.operational_vars,
                secret_vars: self.secret_vars,
                build_cache,
            }
        }

        /// Borrow the configured [`SharedBuildCacheMode`].
        #[inline]
        #[must_use]
        pub const fn build_cache(&self) -> (out: &SharedBuildCacheMode)
            ensures
                *out == self.spec_build_cache(),
        {
            &self.build_cache
        }

        /// Return `true` when `profile` is enabled on this policy.
        #[inline]
        #[must_use]
        pub fn has_profile(&self, profile: OperationalEnvProfile) -> (out: bool)
            ensures
                out == spec_mask_has_profile(self@.profile_mask, profile),
        {
            proof {
                vstd::prelude::use_type_invariant(self);
            }
            (self.profile_mask & profile_bit(profile)) != 0
        }

        /// Return `true` when this policy declares at least one explicit opt-in
        /// [`SecretEnvVarName`].
        #[inline]
        #[must_use]
        pub fn allows_any_secret(&self) -> (out: bool)
            ensures
                out == (self@.secret_vars.len() > 0),
        {
            proof {
                vstd::prelude::use_type_invariant(self);
            }
            !self.secret_vars.is_empty()
        }

        /// Borrow the canonical sorted slice of explicit [`OperationalEnvVarName`]
        /// entries.
        #[inline]
        #[must_use]
        pub fn operational_vars(&self) -> (out: &[OperationalEnvVarName])
            ensures
                out@.len() == self@.operational_vars.len(),
                out@.len() <= MAX_OPERATIONAL_ENV_VARS,
                out@.map_values(|v: OperationalEnvVarName| v@) =~= self@.operational_vars,
                spec_seq_strictly_sorted(out@.map_values(|v: OperationalEnvVarName| v@)),
                spec_seq_no_duplicates(out@.map_values(|v: OperationalEnvVarName| v@)),
        {
            proof {
                vstd::prelude::use_type_invariant(self);
                lemma_strictly_sorted_implies_no_duplicates(self@.operational_vars);
            }
            self.operational_vars.as_slice()
        }

        /// Borrow the canonical sorted slice of explicit opt-in
        /// [`SecretEnvVarName`] entries.
        #[inline]
        #[must_use]
        pub fn secret_vars(&self) -> (out: &[SecretEnvVarName])
            ensures
                out@.len() == self@.secret_vars.len(),
                out@.len() <= MAX_SECRET_ENV_VARS,
                out@.map_values(|v: SecretEnvVarName| v@) =~= self@.secret_vars,
                spec_seq_strictly_sorted(out@.map_values(|v: SecretEnvVarName| v@)),
                spec_seq_no_duplicates(out@.map_values(|v: SecretEnvVarName| v@)),
        {
            proof {
                vstd::prelude::use_type_invariant(self);
                lemma_strictly_sorted_implies_no_duplicates(self@.secret_vars);
            }
            self.secret_vars.as_slice()
        }

        #[expect(
            clippy::too_many_lines,
            reason = "Verus loop invariants and proof blocks expand the source line span"
        )]
        fn from_bounded_parts_verified(
            profiles: &[OperationalEnvProfile],
            operational_vars: Vec<OperationalEnvVarName>,
            secret_vars: Vec<SecretEnvVarName>,
        ) -> (out: Self)
            requires
                profiles@.len() <= MAX_OPERATIONAL_ENV_PROFILES,
                operational_vars@.len() <= MAX_OPERATIONAL_ENV_VARS,
                secret_vars@.len() <= MAX_SECRET_ENV_VARS,
            ensures
                out@.profile_mask <= PROFILE_MASK_ALL,
                out@.operational_vars.len() <= operational_vars@.len(),
                out@.operational_vars.len() <= MAX_OPERATIONAL_ENV_VARS,
                out@.secret_vars.len() <= secret_vars@.len(),
                out@.secret_vars.len() <= MAX_SECRET_ENV_VARS,
                spec_seq_strictly_sorted(out@.operational_vars),
                spec_seq_no_duplicates(out@.operational_vars),
                spec_seq_strictly_sorted(out@.secret_vars),
                spec_seq_no_duplicates(out@.secret_vars),
                forall|p: OperationalEnvProfile|
                    #[trigger] spec_mask_has_profile(out@.profile_mask, p)
                        <==> spec_profile_list_contains(profiles@, p),
                forall|x: Seq<u8>|
                    #[trigger] spec_seq_contains_bytes(out@.operational_vars, x)
                        <==> spec_seq_contains_bytes(
                            spec_operational_var_views(operational_vars@),
                            x,
                        ),
                forall|x: Seq<u8>|
                    #[trigger] spec_seq_contains_bytes(out@.secret_vars, x)
                        <==> spec_seq_contains_bytes(spec_secret_var_views(secret_vars@), x),
        {
            let mut mask: u8 = 0;
            let mut p_idx: usize = 0;
            proof {
                assert((0u8 & 1u8) == 0u8 && (0u8 & 2u8) == 0u8 && (0u8 & 4u8) == 0u8)
                    by (bit_vector);
                assert forall|p: OperationalEnvProfile|
                    !#[trigger] spec_mask_has_profile(0u8, p) by {
                    match p {
                        OperationalEnvProfile::NetworkProxy => {}
                        OperationalEnvProfile::CaBundle => {}
                        OperationalEnvProfile::CodexConfig => {}
                    }
                };
            }
            while p_idx < profiles.len()
                invariant
                    0 <= p_idx <= profiles@.len(),
                    mask <= PROFILE_MASK_ALL,
                    forall|p: OperationalEnvProfile|
                        #[trigger] spec_mask_has_profile(mask, p)
                            <==> exists|i: int| 0 <= i < p_idx && (#[trigger] profiles@[i]) == p,
                decreases profiles@.len() - p_idx,
            {
                let added = profiles[p_idx];
                let bit = profile_bit(added);
                let next_mask = mask | bit;
                proof {
                    assert((mask | bit) <= PROFILE_MASK_ALL) by (bit_vector)
                        requires
                            mask <= PROFILE_MASK_ALL,
                            bit <= PROFILE_MASK_ALL,
                    ;
                    assert forall|p: OperationalEnvProfile|
                        #[trigger] spec_mask_has_profile(next_mask, p)
                            <==> exists|i: int|
                                0 <= i < (p_idx + 1) && (#[trigger] profiles@[i]) == p by {
                        lemma_profile_bit_mask_update(mask, added, p);
                        if spec_mask_has_profile(next_mask, p) {
                            if p == added {
                                assert(profiles@[p_idx as int] == p);
                            } else {
                                let i = choose|i: int|
                                    0 <= i < p_idx && (#[trigger] profiles@[i]) == p;
                                assert(0 <= i < (p_idx + 1) && profiles@[i] == p);
                            }
                        }
                        if exists|i: int| 0 <= i < (p_idx + 1) && (#[trigger] profiles@[i]) == p {
                            let i = choose|i: int|
                                0 <= i < (p_idx + 1) && (#[trigger] profiles@[i]) == p;
                            if i == p_idx as int {
                                assert(p == added);
                            } else {
                                assert(0 <= i < p_idx && profiles@[i] == p);
                            }
                        }
                    };
                }
                mask = next_mask;
                p_idx += 1;
            }

            let mut op_out: Vec<OperationalEnvVarName> = Vec::new();
            let mut op_in = operational_vars;
            #[expect(
                clippy::while_let_loop,
                reason = "Verus loop invariants require explicit loop with match"
            )]
            loop
                invariant
                    op_in@.len() <= operational_vars@.len(),
                    op_in@ =~= operational_vars@.subrange(0, op_in@.len() as int),
                    op_out@.len() + op_in@.len() <= operational_vars@.len(),
                    operational_vars@.len() <= MAX_OPERATIONAL_ENV_VARS,
                    spec_seq_strictly_sorted(spec_operational_var_views(op_out@)),
                    forall|x: Seq<u8>|
                        #[trigger] spec_seq_contains_bytes(
                            spec_operational_var_views(op_out@),
                            x,
                        ) <==> spec_seq_contains_bytes(
                            spec_operational_var_views(
                                operational_vars@
                                    .subrange(op_in@.len() as int, operational_vars@.len() as int),
                            ),
                            x,
                        ),
                    forall|i: int|
                        0 <= i < op_out@.len()
                            ==> spec_is_valid_posix_env_name((#[trigger] op_out@[i])@)
                                && !spec_is_secret_like_bytes(op_out@[i]@),
                ensures
                    op_in@.len() == 0,
                decreases op_in@.len(),
            {
                match op_in.pop() {
                    Some(var) => {
                        insert_sorted_unique_operational(&mut op_out, var);
                        proof {
                            let rest_len = op_in@.len() as int;
                            let total_len = operational_vars@.len() as int;
                            let prev_suffix = operational_vars@
                                .subrange(rest_len + 1, total_len)
                                .map_values(|v: OperationalEnvVarName| v@);
                            let next_suffix = operational_vars@
                                .subrange(rest_len, total_len)
                                .map_values(|v: OperationalEnvVarName| v@);
                            assert(op_in@ =~= operational_vars@.subrange(0, rest_len));
                            assert(operational_vars@[rest_len] == var);
                            assert forall|x: Seq<u8>|
                                #[trigger] spec_seq_contains_bytes(next_suffix, x)
                                    <==> (spec_seq_contains_bytes(prev_suffix, x) || x =~= var@) by {
                                if spec_seq_contains_bytes(next_suffix, x) {
                                    let idx = choose|i: int|
                                        0 <= i < next_suffix.len()
                                            && (#[trigger] next_suffix[i]) =~= x;
                                    if idx == 0 {
                                        assert(x =~= var@);
                                    } else {
                                        assert(prev_suffix[idx - 1] =~= x);
                                    }
                                }
                                if x =~= var@ {
                                    assert(next_suffix[0] =~= x);
                                } else if spec_seq_contains_bytes(prev_suffix, x) {
                                    let idx = choose|i: int|
                                        0 <= i < prev_suffix.len()
                                            && (#[trigger] prev_suffix[i]) =~= x;
                                    assert(next_suffix[idx + 1] =~= x);
                                }
                            };
                        }
                    }
                    None => break,
                }
            }

            let mut sec_out: Vec<SecretEnvVarName> = Vec::new();
            let mut sec_in = secret_vars;
            #[expect(
                clippy::while_let_loop,
                reason = "Verus loop invariants require explicit loop with match"
            )]
            loop
                invariant
                    sec_in@.len() <= secret_vars@.len(),
                    sec_in@ =~= secret_vars@.subrange(0, sec_in@.len() as int),
                    sec_out@.len() + sec_in@.len() <= secret_vars@.len(),
                    secret_vars@.len() <= MAX_SECRET_ENV_VARS,
                    spec_seq_strictly_sorted(spec_secret_var_views(sec_out@)),
                    forall|x: Seq<u8>|
                        #[trigger] spec_seq_contains_bytes(
                            spec_secret_var_views(sec_out@),
                            x,
                        ) <==> spec_seq_contains_bytes(
                            spec_secret_var_views(
                                secret_vars@
                                    .subrange(sec_in@.len() as int, secret_vars@.len() as int),
                            ),
                            x,
                        ),
                    forall|i: int|
                        0 <= i < sec_out@.len()
                            ==> spec_is_valid_posix_env_name((#[trigger] sec_out@[i])@),
                ensures
                    sec_in@.len() == 0,
                decreases sec_in@.len(),
            {
                match sec_in.pop() {
                    Some(var) => {
                        insert_sorted_unique_secret(&mut sec_out, var);
                        proof {
                            let rest_len = sec_in@.len() as int;
                            let total_len = secret_vars@.len() as int;
                            let prev_suffix = secret_vars@
                                .subrange(rest_len + 1, total_len)
                                .map_values(|v: SecretEnvVarName| v@);
                            let next_suffix = secret_vars@
                                .subrange(rest_len, total_len)
                                .map_values(|v: SecretEnvVarName| v@);
                            assert(sec_in@ =~= secret_vars@.subrange(0, rest_len));
                            assert(secret_vars@[rest_len] == var);
                            assert forall|x: Seq<u8>|
                                #[trigger] spec_seq_contains_bytes(next_suffix, x)
                                    <==> (spec_seq_contains_bytes(prev_suffix, x) || x =~= var@) by {
                                if spec_seq_contains_bytes(next_suffix, x) {
                                    let idx = choose|i: int|
                                        0 <= i < next_suffix.len()
                                            && (#[trigger] next_suffix[i]) =~= x;
                                    if idx == 0 {
                                        assert(x =~= var@);
                                    } else {
                                        assert(prev_suffix[idx - 1] =~= x);
                                    }
                                }
                                if x =~= var@ {
                                    assert(next_suffix[0] =~= x);
                                } else if spec_seq_contains_bytes(prev_suffix, x) {
                                    let idx = choose|i: int|
                                        0 <= i < prev_suffix.len()
                                            && (#[trigger] prev_suffix[i]) =~= x;
                                    assert(next_suffix[idx + 1] =~= x);
                                }
                            };
                        }
                    }
                    None => break,
                }
            }

            proof {
                assert(
                    operational_vars@.subrange(0, operational_vars@.len() as int)
                        =~= operational_vars@
                );
                assert(
                    secret_vars@.subrange(0, secret_vars@.len() as int) =~= secret_vars@
                );
                let op_views = spec_operational_var_views(op_out@);
                let sec_views = spec_secret_var_views(sec_out@);
                assert forall|x: Seq<u8>|
                    #[trigger] spec_seq_contains_bytes(op_views, x)
                        <==> spec_seq_contains_bytes(
                            spec_operational_var_views(operational_vars@),
                            x,
                        ) by {
                    assert(
                        spec_operational_var_views(
                            operational_vars@.subrange(0, operational_vars@.len() as int),
                        ) =~= spec_operational_var_views(operational_vars@)
                    );
                };
                assert forall|x: Seq<u8>|
                    #[trigger] spec_seq_contains_bytes(sec_views, x)
                        <==> spec_seq_contains_bytes(spec_secret_var_views(secret_vars@), x) by {
                    assert(
                        spec_secret_var_views(
                            secret_vars@.subrange(0, secret_vars@.len() as int),
                        ) =~= spec_secret_var_views(secret_vars@)
                    );
                };
                lemma_strictly_sorted_implies_no_duplicates(op_views);
                lemma_strictly_sorted_implies_no_duplicates(sec_views);
            }

            Self {
                profile_mask: mask,
                operational_vars: op_out,
                secret_vars: sec_out,
                build_cache: SharedBuildCacheMode::Disabled,
            }
        }

        fn try_new_verified(
            profiles: &[OperationalEnvProfile],
            operational_vars: Vec<OperationalEnvVarName>,
            secret_vars: Vec<SecretEnvVarName>,
        ) -> (out: Result<Self, ChildEnvPolicyError>)
            ensures
                match out {
                    Ok(policy) => {
                        &&& profiles@.len() <= MAX_OPERATIONAL_ENV_PROFILES
                        &&& operational_vars@.len() <= MAX_OPERATIONAL_ENV_VARS
                        &&& secret_vars@.len() <= MAX_SECRET_ENV_VARS
                        &&& policy@.profile_mask <= PROFILE_MASK_ALL
                        &&& policy@.operational_vars.len() <= operational_vars@.len()
                        &&& policy@.operational_vars.len() <= MAX_OPERATIONAL_ENV_VARS
                        &&& policy@.secret_vars.len() <= secret_vars@.len()
                        &&& policy@.secret_vars.len() <= MAX_SECRET_ENV_VARS
                        &&& spec_seq_strictly_sorted(policy@.operational_vars)
                        &&& spec_seq_no_duplicates(policy@.operational_vars)
                        &&& spec_seq_strictly_sorted(policy@.secret_vars)
                        &&& spec_seq_no_duplicates(policy@.secret_vars)
                        &&& forall|p: OperationalEnvProfile|
                            #[trigger] spec_mask_has_profile(policy@.profile_mask, p)
                                <==> spec_profile_list_contains(profiles@, p)
                        &&& forall|x: Seq<u8>|
                            #[trigger] spec_seq_contains_bytes(policy@.operational_vars, x)
                                <==> spec_seq_contains_bytes(
                                    spec_operational_var_views(operational_vars@),
                                    x,
                                )
                        &&& forall|x: Seq<u8>|
                            #[trigger] spec_seq_contains_bytes(policy@.secret_vars, x)
                                <==> spec_seq_contains_bytes(
                                    spec_secret_var_views(secret_vars@),
                                    x,
                                )
                    }
                    Err(ChildEnvPolicyError::TooManyProfiles { actual }) => {
                        actual == profiles@.len() && actual > MAX_OPERATIONAL_ENV_PROFILES
                    }
                    Err(ChildEnvPolicyError::TooManyOperationalVars { actual }) => {
                        profiles@.len() <= MAX_OPERATIONAL_ENV_PROFILES
                            && actual == operational_vars@.len()
                            && actual > MAX_OPERATIONAL_ENV_VARS
                    }
                    Err(ChildEnvPolicyError::TooManySecretVars { actual }) => {
                        profiles@.len() <= MAX_OPERATIONAL_ENV_PROFILES
                            && operational_vars@.len() <= MAX_OPERATIONAL_ENV_VARS
                            && actual == secret_vars@.len()
                            && actual > MAX_SECRET_ENV_VARS
                    }
                },
        {
            if profiles.len() > MAX_OPERATIONAL_ENV_PROFILES {
                return Err(ChildEnvPolicyError::TooManyProfiles { actual: profiles.len() });
            }
            if operational_vars.len() > MAX_OPERATIONAL_ENV_VARS {
                return Err(ChildEnvPolicyError::TooManyOperationalVars {
                    actual: operational_vars.len(),
                });
            }
            if secret_vars.len() > MAX_SECRET_ENV_VARS {
                return Err(ChildEnvPolicyError::TooManySecretVars { actual: secret_vars.len() });
            }
            Ok(Self::from_bounded_parts_verified(profiles, operational_vars, secret_vars))
        }

        fn try_with_operational_var_verified(
            self,
            var: OperationalEnvVarName,
        ) -> (out: Result<Self, ChildEnvPolicyError>)
            ensures
                match out {
                    Ok(policy) => {
                        &&& policy@.profile_mask == self@.profile_mask
                        &&& policy@.secret_vars == self@.secret_vars
                        &&& policy.spec_build_cache() == self.spec_build_cache()
                        &&& policy@.operational_vars.len() <= MAX_OPERATIONAL_ENV_VARS
                        &&& spec_seq_strictly_sorted(policy@.operational_vars)
                        &&& spec_seq_no_duplicates(policy@.operational_vars)
                        &&& forall|x: Seq<u8>|
                            #[trigger] spec_seq_contains_bytes(policy@.operational_vars, x)
                                <==> (
                                    spec_seq_contains_bytes(self@.operational_vars, x)
                                        || x =~= var@
                                )
                        &&& spec_seq_contains_bytes(self@.operational_vars, var@)
                            ==> policy@.operational_vars =~= self@.operational_vars
                        &&& !spec_seq_contains_bytes(self@.operational_vars, var@)
                            ==> policy@.operational_vars.len() == self@.operational_vars.len() + 1
                    }
                    Err(ChildEnvPolicyError::TooManyOperationalVars { actual }) => {
                        actual == MAX_OPERATIONAL_ENV_VARS + 1
                            && self@.operational_vars.len() == MAX_OPERATIONAL_ENV_VARS
                            && !spec_seq_contains_bytes(self@.operational_vars, var@)
                    }
                    Err(_) => false,
                },
        {
            proof {
                vstd::prelude::use_type_invariant(&self);
                vstd::prelude::use_type_invariant(&var);
            }
            let Self { profile_mask, operational_vars: mut list, secret_vars, build_cache } = self;
            let mut idx: usize = 0;
            while idx < list.len()
                invariant
                    0 <= idx <= list@.len(),
                    profile_mask == self@.profile_mask,
                    build_cache == self.spec_build_cache(),
                    profile_mask <= PROFILE_MASK_ALL,
                    list@.len() <= MAX_OPERATIONAL_ENV_VARS,
                    list@.map_values(|v: OperationalEnvVarName| v@) == self@.operational_vars,
                    spec_seq_strictly_sorted(self@.operational_vars),
                    forall|i: int| 0 <= i < idx ==> spec_bytes_lt((#[trigger] list@[i])@, var@),
                    secret_vars@.len() <= MAX_SECRET_ENV_VARS,
                    secret_vars@.map_values(|v: SecretEnvVarName| v@) == self@.secret_vars,
                    spec_seq_strictly_sorted(secret_vars@.map_values(|v: SecretEnvVarName| v@)),
                    forall|i: int|
                        0 <= i < list@.len()
                            ==> spec_is_valid_posix_env_name((#[trigger] list@[i])@)
                                && !spec_is_secret_like_bytes(list@[i]@),
                    forall|i: int|
                        0 <= i < secret_vars@.len()
                            ==> spec_is_valid_posix_env_name((#[trigger] secret_vars@[i])@),
                ensures
                    (idx as int) < list@.len() ==> spec_bytes_lt(var@, list@[idx as int]@),
                decreases list@.len() - idx,
            {
                let entry_bytes = list[idx].as_str().as_bytes();
                let var_bytes = var.as_str().as_bytes();
                let ord = cmp_bytes_lex(entry_bytes, var_bytes);
                if ord == 0 {
                    proof {
                        assert(self@.operational_vars[idx as int] =~= var@);
                        assert(spec_seq_contains_bytes(self@.operational_vars, var@));
                        lemma_strictly_sorted_implies_no_duplicates(self@.operational_vars);
                    }
                    return Ok(Self {
                        profile_mask,
                        operational_vars: list,
                        secret_vars,
                        build_cache,
                    });
                }
                if ord > 0 {
                    proof {
                        assert(spec_bytes_lt(var@, list@[idx as int]@));
                    }
                    break;
                }
                proof {
                    assert(spec_bytes_lt(list@[idx as int]@, var@));
                }
                idx += 1;
            }
            proof {
                assert forall|i: int| 0 <= i < idx as int implies spec_bytes_lt(
                    #[trigger] self@.operational_vars[i],
                    var@,
                ) by {
                    assert(self@.operational_vars[i] == list@[i]@);
                };
                if (idx as int) < self@.operational_vars.len() {
                    assert(self@.operational_vars[idx as int] == list@[idx as int]@);
                }
                lemma_sorted_absent_at_index(self@.operational_vars, var@, idx as int);
            }
            if list.len() == MAX_OPERATIONAL_ENV_VARS {
                return Err(ChildEnvPolicyError::TooManyOperationalVars {
                    actual: MAX_OPERATIONAL_ENV_VARS + 1,
                });
            }
            insert_at_sorted_operational(&mut list, idx, var);
            Ok(Self { profile_mask, operational_vars: list, secret_vars, build_cache })
        }

        fn try_with_secret_var_verified(
            self,
            var: SecretEnvVarName,
        ) -> (out: Result<Self, ChildEnvPolicyError>)
            ensures
                match out {
                    Ok(policy) => {
                        &&& policy@.profile_mask == self@.profile_mask
                        &&& policy@.operational_vars == self@.operational_vars
                        &&& policy.spec_build_cache() == self.spec_build_cache()
                        &&& policy@.secret_vars.len() <= MAX_SECRET_ENV_VARS
                        &&& spec_seq_strictly_sorted(policy@.secret_vars)
                        &&& spec_seq_no_duplicates(policy@.secret_vars)
                        &&& forall|x: Seq<u8>|
                            #[trigger] spec_seq_contains_bytes(policy@.secret_vars, x)
                                <==> (
                                    spec_seq_contains_bytes(self@.secret_vars, x)
                                        || x =~= var@
                                )
                        &&& spec_seq_contains_bytes(self@.secret_vars, var@)
                            ==> policy@.secret_vars =~= self@.secret_vars
                        &&& !spec_seq_contains_bytes(self@.secret_vars, var@)
                            ==> policy@.secret_vars.len() == self@.secret_vars.len() + 1
                    }
                    Err(ChildEnvPolicyError::TooManySecretVars { actual }) => {
                        actual == MAX_SECRET_ENV_VARS + 1
                            && self@.secret_vars.len() == MAX_SECRET_ENV_VARS
                            && !spec_seq_contains_bytes(self@.secret_vars, var@)
                    }
                    Err(_) => false,
                },
        {
            proof {
                vstd::prelude::use_type_invariant(&self);
                vstd::prelude::use_type_invariant(&var);
            }
            let Self { profile_mask, operational_vars, secret_vars: mut list, build_cache } = self;
            let mut idx: usize = 0;
            while idx < list.len()
                invariant
                    0 <= idx <= list@.len(),
                    profile_mask == self@.profile_mask,
                    build_cache == self.spec_build_cache(),
                    profile_mask <= PROFILE_MASK_ALL,
                    operational_vars@.len() <= MAX_OPERATIONAL_ENV_VARS,
                    operational_vars@.map_values(|v: OperationalEnvVarName| v@)
                        == self@.operational_vars,
                    spec_seq_strictly_sorted(
                        operational_vars@.map_values(|v: OperationalEnvVarName| v@),
                    ),
                    list@.len() <= MAX_SECRET_ENV_VARS,
                    list@.map_values(|v: SecretEnvVarName| v@) == self@.secret_vars,
                    spec_seq_strictly_sorted(self@.secret_vars),
                    forall|i: int| 0 <= i < idx ==> spec_bytes_lt((#[trigger] list@[i])@, var@),
                    forall|i: int|
                        0 <= i < operational_vars@.len()
                            ==> spec_is_valid_posix_env_name((#[trigger] operational_vars@[i])@)
                                && !spec_is_secret_like_bytes(operational_vars@[i]@),
                    forall|i: int|
                        0 <= i < list@.len()
                            ==> spec_is_valid_posix_env_name((#[trigger] list@[i])@),
                ensures
                    (idx as int) < list@.len() ==> spec_bytes_lt(var@, list@[idx as int]@),
                decreases list@.len() - idx,
            {
                let entry_bytes = list[idx].as_str().as_bytes();
                let var_bytes = var.as_str().as_bytes();
                let ord = cmp_bytes_lex(entry_bytes, var_bytes);
                if ord == 0 {
                    proof {
                        assert(self@.secret_vars[idx as int] =~= var@);
                        assert(spec_seq_contains_bytes(self@.secret_vars, var@));
                        lemma_strictly_sorted_implies_no_duplicates(self@.secret_vars);
                    }
                    return Ok(Self {
                        profile_mask,
                        operational_vars,
                        secret_vars: list,
                        build_cache,
                    });
                }
                if ord > 0 {
                    proof {
                        assert(spec_bytes_lt(var@, list@[idx as int]@));
                    }
                    break;
                }
                proof {
                    assert(spec_bytes_lt(list@[idx as int]@, var@));
                }
                idx += 1;
            }
            proof {
                assert forall|i: int| 0 <= i < idx as int implies spec_bytes_lt(
                    #[trigger] self@.secret_vars[i],
                    var@,
                ) by {
                    assert(self@.secret_vars[i] == list@[i]@);
                };
                if (idx as int) < self@.secret_vars.len() {
                    assert(self@.secret_vars[idx as int] == list@[idx as int]@);
                }
                lemma_sorted_absent_at_index(self@.secret_vars, var@, idx as int);
            }
            if list.len() == MAX_SECRET_ENV_VARS {
                return Err(ChildEnvPolicyError::TooManySecretVars {
                    actual: MAX_SECRET_ENV_VARS + 1,
                });
            }
            insert_at_sorted_secret(&mut list, idx, var);
            Ok(Self { profile_mask, operational_vars, secret_vars: list, build_cache })
        }

        fn contains_operational_bytes(&self, target: &[u8]) -> (out: bool)
            ensures
                out == spec_seq_contains_bytes(self@.operational_vars, target@),
        {
            proof {
                vstd::prelude::use_type_invariant(self);
            }
            let mut idx: usize = 0;
            while idx < self.operational_vars.len()
                invariant
                    0 <= idx <= self.operational_vars@.len(),
                    forall|i: int|
                        0 <= i < idx
                            ==> !((#[trigger] self@.operational_vars[i]) =~= target@),
                decreases self.operational_vars@.len() - idx,
            {
                let entry_bytes = self.operational_vars[idx].as_str().as_bytes();
                proof {
                    assert(self@.operational_vars[idx as int] == entry_bytes@);
                }
                if cmp_bytes_lex(entry_bytes, target) == 0 {
                    proof {
                        assert(self@.operational_vars[idx as int] =~= target@);
                    }
                    return true;
                }
                idx += 1;
            }
            false
        }

        fn contains_secret_bytes(&self, target: &[u8]) -> (out: bool)
            ensures
                out == spec_seq_contains_bytes(self@.secret_vars, target@),
        {
            proof {
                vstd::prelude::use_type_invariant(self);
            }
            let mut idx: usize = 0;
            while idx < self.secret_vars.len()
                invariant
                    0 <= idx <= self.secret_vars@.len(),
                    forall|i: int|
                        0 <= i < idx
                            ==> !((#[trigger] self@.secret_vars[i]) =~= target@),
                decreases self.secret_vars@.len() - idx,
            {
                let entry_bytes = self.secret_vars[idx].as_str().as_bytes();
                proof {
                    assert(self@.secret_vars[idx as int] == entry_bytes@);
                }
                if cmp_bytes_lex(entry_bytes, target) == 0 {
                    proof {
                        assert(self@.secret_vars[idx as int] =~= target@);
                    }
                    return true;
                }
                idx += 1;
            }
            false
        }

        fn allows_bytes(&self, bytes: &[u8]) -> (out: bool)
            ensures
                out == spec_policy_allows_name(self@, bytes@),
        {
            if is_base_env_bytes(bytes) {
                return true;
            }
            if self.has_profile(OperationalEnvProfile::NetworkProxy)
                && is_profile_env_bytes(OperationalEnvProfile::NetworkProxy, bytes)
            {
                return true;
            }
            if self.has_profile(OperationalEnvProfile::CaBundle)
                && is_profile_env_bytes(OperationalEnvProfile::CaBundle, bytes)
            {
                return true;
            }
            if self.has_profile(OperationalEnvProfile::CodexConfig)
                && is_profile_env_bytes(OperationalEnvProfile::CodexConfig, bytes)
            {
                return true;
            }
            self.contains_operational_bytes(bytes) || self.contains_secret_bytes(bytes)
        }

        fn allows_env_var_verified(&self, name: &EnvVarName) -> (out: bool)
            ensures
                out == spec_policy_allows_name(self@, name@),
        {
            let bytes = name.as_str().as_bytes();
            proof {
                assert(bytes@ == name@);
            }
            self.allows_bytes(bytes)
        }

        fn allows_raw_name_verified(&self, name: &str) -> (out: bool)
            ensures
                out == spec_policy_allows_name(self@, vstd::utf8::encode_utf8(name@)),
        {
            self.allows_bytes(name.as_bytes())
        }
    }
}

impl fmt::Display for EnvVarNameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ByteLen { actual } => write!(
                f,
                "environment variable name byte length {actual} is outside 1..={MAX_ENV_VAR_NAME_BYTES}"
            ),
            Self::InvalidChar => {
                f.write_str("environment variable name must contain only ASCII [A-Za-z0-9_]")
            }
            Self::LeadingDigit => {
                f.write_str("environment variable name must not start with an ASCII digit")
            }
        }
    }
}

impl core::error::Error for EnvVarNameError {}

impl Clone for EnvVarName {
    fn clone(&self) -> Self {
        Self { inner: self.inner.clone() }
    }
}

impl EnvVarName {
    /// Validate `raw` against POSIX environment variable syntax and construct an
    /// [`EnvVarName`].
    ///
    /// # Errors
    ///
    /// Returns [`EnvVarNameError`] if `raw` is empty, exceeds `128` bytes,
    /// contains any byte outside `[A-Za-z0-9_]`, or starts with an ASCII digit.
    pub fn try_new(raw: impl Into<String>) -> Result<Self, EnvVarNameError> {
        Self::from_string_verified(raw.into())
    }
}

impl fmt::Display for EnvVarName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for EnvVarName {
    type Err = EnvVarNameError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::try_new(s.to_owned())
    }
}

impl TryFrom<&str> for EnvVarName {
    type Error = EnvVarNameError;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        Self::from_str(value)
    }
}

impl serde::Serialize for EnvVarName {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        self.inner.serialize(serializer)
    }
}

impl<'de> serde::Deserialize<'de> for EnvVarName {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let chars = PosixEnvVarChars::deserialize(deserializer)?;
        Self::from_chars_verified(chars).map_err(serde::de::Error::custom)
    }
}

impl fmt::Display for OperationalEnvVarNameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidName(err) => err.fmt(f),
            Self::SecretLikeName => f.write_str(
                "secret-shaped environment variable name must use explicit secret forwarding",
            ),
        }
    }
}

impl core::error::Error for OperationalEnvVarNameError {}

impl Clone for OperationalEnvVarName {
    fn clone(&self) -> Self {
        Self { inner: self.inner.clone() }
    }
}

impl OperationalEnvVarName {
    /// Validate `raw` as a non-secret POSIX environment variable name and
    /// construct an [`OperationalEnvVarName`].
    ///
    /// # Errors
    ///
    /// Returns [`OperationalEnvVarNameError::InvalidName`] when `raw` fails
    /// POSIX [`EnvVarName`] validation, or
    /// [`OperationalEnvVarNameError::SecretLikeName`] when `raw` contains a
    /// secret-indicating token.
    pub fn try_new(raw: impl Into<String>) -> Result<Self, OperationalEnvVarNameError> {
        let name = EnvVarName::try_new(raw).map_err(OperationalEnvVarNameError::InvalidName)?;
        Self::from_env_var_name(name)
    }
}

impl fmt::Display for OperationalEnvVarName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for OperationalEnvVarName {
    type Err = OperationalEnvVarNameError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::try_new(s.to_owned())
    }
}

impl TryFrom<&str> for OperationalEnvVarName {
    type Error = OperationalEnvVarNameError;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        Self::from_str(value)
    }
}

impl serde::Serialize for OperationalEnvVarName {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        self.inner.serialize(serializer)
    }
}

impl<'de> serde::Deserialize<'de> for OperationalEnvVarName {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let name = EnvVarName::deserialize(deserializer)?;
        Self::from_env_var_name(name).map_err(serde::de::Error::custom)
    }
}

impl Clone for SecretEnvVarName {
    fn clone(&self) -> Self {
        Self { inner: self.inner.clone() }
    }
}

impl SecretEnvVarName {
    /// Validate `raw` against POSIX environment variable syntax and construct a
    /// [`SecretEnvVarName`] for explicit opt-in forwarding.
    ///
    /// # Errors
    ///
    /// Returns [`EnvVarNameError`] if `raw` fails POSIX [`EnvVarName`]
    /// validation.
    pub fn try_new(raw: impl Into<String>) -> Result<Self, EnvVarNameError> {
        EnvVarName::try_new(raw).map(Self::from_env_var_name)
    }
}

impl fmt::Display for SecretEnvVarName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for SecretEnvVarName {
    type Err = EnvVarNameError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::try_new(s.to_owned())
    }
}

impl TryFrom<&str> for SecretEnvVarName {
    type Error = EnvVarNameError;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        Self::from_str(value)
    }
}

impl serde::Serialize for SecretEnvVarName {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        self.inner.serialize(serializer)
    }
}

impl<'de> serde::Deserialize<'de> for SecretEnvVarName {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        EnvVarName::deserialize(deserializer).map(Self::from_env_var_name)
    }
}

impl fmt::Display for ChildEnvPolicyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooManyProfiles { actual } => write!(
                f,
                "operational environment profile count {actual} exceeds maximum {MAX_OPERATIONAL_ENV_PROFILES}"
            ),
            Self::TooManyOperationalVars { actual } => write!(
                f,
                "operational environment variable count {actual} exceeds maximum {MAX_OPERATIONAL_ENV_VARS}"
            ),
            Self::TooManySecretVars { actual } => write!(
                f,
                "secret environment variable count {actual} exceeds maximum {MAX_SECRET_ENV_VARS}"
            ),
        }
    }
}

impl core::error::Error for ChildEnvPolicyError {}

impl Default for ChildEnvPolicy {
    #[inline]
    fn default() -> Self {
        Self::minimal()
    }
}

impl Clone for ChildEnvPolicy {
    fn clone(&self) -> Self {
        Self {
            profile_mask: self.profile_mask,
            operational_vars: self.operational_vars.clone(),
            secret_vars: self.secret_vars.clone(),
            build_cache: self.build_cache.clone(),
        }
    }
}

impl ChildEnvPolicy {
    /// Construct a validated, canonicalized [`ChildEnvPolicy`].
    ///
    /// Rejects oversized raw inputs before deduplication to prevent unbounded
    /// work, then deduplicates profiles and stores explicit operational and
    /// secret variable names in canonical sorted order.
    ///
    /// # Errors
    ///
    /// Returns [`ChildEnvPolicyError`] when raw `profiles.len() > 3`,
    /// `operational_vars.len() > 32`, or `secret_vars.len() > 16`.
    #[expect(
        clippy::needless_pass_by_value,
        reason = "public constructor accepts owned Vec<OperationalEnvProfile> alongside operational_vars and secret_vars"
    )]
    pub fn try_new(
        profiles: Vec<OperationalEnvProfile>,
        operational_vars: Vec<OperationalEnvVarName>,
        secret_vars: Vec<SecretEnvVarName>,
    ) -> Result<Self, ChildEnvPolicyError> {
        Self::try_new_verified(&profiles, operational_vars, secret_vars)
    }

    /// Add one validated [`OperationalEnvVarName`] to this policy in canonical
    /// sorted order, deduplicating idempotently if already present.
    ///
    /// # Errors
    ///
    /// Returns [`ChildEnvPolicyError::TooManyOperationalVars`] when adding a
    /// distinct entry would exceed [`MAX_OPERATIONAL_ENV_VARS`].
    pub fn try_with_operational_var(
        self,
        var: OperationalEnvVarName,
    ) -> Result<Self, ChildEnvPolicyError> {
        self.try_with_operational_var_verified(var)
    }

    /// Add one explicit opt-in [`SecretEnvVarName`] to this policy in canonical
    /// sorted order, deduplicating idempotently if already present.
    ///
    /// # Errors
    ///
    /// Returns [`ChildEnvPolicyError::TooManySecretVars`] when adding a
    /// distinct entry would exceed [`MAX_SECRET_ENV_VARS`].
    pub fn try_with_secret_var(self, var: SecretEnvVarName) -> Result<Self, ChildEnvPolicyError> {
        self.try_with_secret_var_verified(var)
    }

    /// Return the enabled [`OperationalEnvProfile`] entries in canonical enum
    /// order.
    #[must_use]
    pub fn profiles(&self) -> Vec<OperationalEnvProfile> {
        let mut out = Vec::new();
        for &profile in OperationalEnvProfile::members() {
            if self.has_profile(profile) {
                out.push(profile);
            }
        }
        out
    }

    /// Return `true` when `name` is permitted by this policy (minimal baseline,
    /// enabled operational profiles, explicit operational variables, or
    /// explicit opt-in secret variables).
    #[must_use]
    pub fn allows_env_var(&self, name: &EnvVarName) -> bool {
        self.allows_env_var_verified(name)
    }

    /// Return `true` when raw environment variable key `name` is permitted by
    /// this policy.
    #[must_use]
    pub(crate) fn allows_raw_name(&self, name: &str) -> bool {
        self.allows_raw_name_verified(name)
    }
}

#[derive(serde::Serialize)]
struct ChildEnvPolicyWireRef<'a> {
    profiles: Vec<OperationalEnvProfile>,
    operational_vars: &'a [OperationalEnvVarName],
    secret_vars: &'a [SecretEnvVarName],
    #[serde(skip_serializing_if = "SharedBuildCacheMode::is_disabled")]
    build_cache: &'a SharedBuildCacheMode,
}

fn deserialize_bounded_seq<'de, D, T>(
    deserializer: D,
    max: usize,
    label: &'static str,
    overflow_error: ChildEnvPolicyError,
) -> Result<Vec<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::Deserialize<'de>,
{
    struct RejectExcessSeqElement {
        error: ChildEnvPolicyError,
    }

    impl<'de> serde::de::DeserializeSeed<'de> for RejectExcessSeqElement {
        type Value = ();

        fn deserialize<D2>(self, _deserializer: D2) -> Result<Self::Value, D2::Error>
        where
            D2: serde::Deserializer<'de>,
        {
            Err(serde::de::Error::custom(self.error))
        }
    }

    struct BoundedSeqVisitor<T> {
        max: usize,
        label: &'static str,
        overflow_error: ChildEnvPolicyError,
        _marker: core::marker::PhantomData<T>,
    }

    impl<'de, T> serde::de::Visitor<'de> for BoundedSeqVisitor<T>
    where
        T: serde::Deserialize<'de>,
    {
        type Value = Vec<T>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(formatter, "a sequence of at most {} {}", self.max, self.label)
        }

        fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
        where
            A: serde::de::SeqAccess<'de>,
        {
            let initial_cap = seq.size_hint().unwrap_or(0).min(self.max);
            let mut items = Vec::with_capacity(initial_cap);
            loop {
                if items.len() >= self.max {
                    let _ = seq
                        .next_element_seed(RejectExcessSeqElement { error: self.overflow_error })?;
                    break;
                }
                let Some(item) = seq.next_element::<T>()? else {
                    break;
                };
                items.push(item);
            }
            Ok(items)
        }
    }

    deserializer.deserialize_seq(BoundedSeqVisitor {
        max,
        label,
        overflow_error,
        _marker: core::marker::PhantomData,
    })
}

fn deserialize_bounded_profiles<'de, D>(
    deserializer: D,
) -> Result<Vec<OperationalEnvProfile>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    deserialize_bounded_seq(
        deserializer,
        MAX_OPERATIONAL_ENV_PROFILES,
        "operational environment profiles",
        ChildEnvPolicyError::TooManyProfiles { actual: MAX_OPERATIONAL_ENV_PROFILES + 1 },
    )
}

fn deserialize_bounded_operational_vars<'de, D>(
    deserializer: D,
) -> Result<Vec<OperationalEnvVarName>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    deserialize_bounded_seq(
        deserializer,
        MAX_OPERATIONAL_ENV_VARS,
        "operational environment variables",
        ChildEnvPolicyError::TooManyOperationalVars { actual: MAX_OPERATIONAL_ENV_VARS + 1 },
    )
}

fn deserialize_bounded_secret_vars<'de, D>(
    deserializer: D,
) -> Result<Vec<SecretEnvVarName>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    deserialize_bounded_seq(
        deserializer,
        MAX_SECRET_ENV_VARS,
        "secret environment variables",
        ChildEnvPolicyError::TooManySecretVars { actual: MAX_SECRET_ENV_VARS + 1 },
    )
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ChildEnvPolicyWire {
    #[serde(default, deserialize_with = "deserialize_bounded_profiles")]
    profiles: Vec<OperationalEnvProfile>,
    #[serde(default, deserialize_with = "deserialize_bounded_operational_vars")]
    operational_vars: Vec<OperationalEnvVarName>,
    #[serde(default, deserialize_with = "deserialize_bounded_secret_vars")]
    secret_vars: Vec<SecretEnvVarName>,
    #[serde(default)]
    build_cache: SharedBuildCacheMode,
}

impl serde::Serialize for ChildEnvPolicy {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        ChildEnvPolicyWireRef {
            profiles: self.profiles(),
            operational_vars: self.operational_vars(),
            secret_vars: self.secret_vars(),
            build_cache: self.build_cache(),
        }
        .serialize(serializer)
    }
}

impl<'de> serde::Deserialize<'de> for ChildEnvPolicy {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let wire = ChildEnvPolicyWire::deserialize(deserializer)?;
        Ok(Self::from_bounded_parts_verified(
            &wire.profiles,
            wire.operational_vars,
            wire.secret_vars,
        )
        .with_build_cache(wire.build_cache))
    }
}

#[cfg(test)]
#[path = "../tests/unit/env_policy.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/env_policy.rs"]
mod proptests;
