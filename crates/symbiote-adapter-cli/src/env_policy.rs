//! Typed, bounded child-process environment passthrough policy.
//!
//! Separates the minimal non-secret OS baseline from closed operational
//! profiles, validated non-secret operational keys, and explicit per-provider
//! opt-in secret variable names with Verus-verified isolation invariants.

use core::fmt;
use core::str::FromStr;

#[cfg(verus_keep_ghost)]
use vstd::prelude::{Seq, SpecBitAnd, SpecBitOr, View, int, seq};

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
            (out == 0) <==> (a@ =~= b@),
    {
        let min_len = if a.len() < b.len() { a.len() } else { b.len() };
        let mut i: usize = 0;
        while i < min_len
            invariant
                0 <= i <= min_len,
                min_len <= a@.len(),
                min_len <= b@.len(),
                min_len == if a@.len() < b@.len() { a@.len() } else { b@.len() },
                forall|k: int| 0 <= k < i ==> a@[k] == b@[k],
            decreases min_len - i,
        {
            if a[i] < b[i] {
                return -1;
            }
            if a[i] > b[i] {
                return 1;
            }
            i += 1;
        }
        if a.len() < b.len() {
            return -1;
        }
        if a.len() > b.len() {
            return 1;
        }
        0
    }

    fn insert_sorted_unique_operational(
        mut list: Vec<OperationalEnvVarName>,
        item: OperationalEnvVarName,
    ) -> (out: Vec<OperationalEnvVarName>)
        requires
            list@.len() < MAX_OPERATIONAL_ENV_VARS,
            forall|i: int|
                0 <= i < list@.len()
                    ==> spec_is_valid_posix_env_name((#[trigger] list@[i])@)
                        && !spec_is_secret_like_bytes(list@[i]@),
        ensures
            out@.len() <= list@.len() + 1,
            out@.len() <= MAX_OPERATIONAL_ENV_VARS,
            forall|i: int|
                0 <= i < out@.len()
                    ==> spec_is_valid_posix_env_name((#[trigger] out@[i])@)
                        && !spec_is_secret_like_bytes(out@[i]@),
    {
        proof {
            vstd::prelude::use_type_invariant(&item);
        }
        let mut idx: usize = 0;
        while idx < list.len()
            invariant
                0 <= idx <= list@.len(),
                list@.len() < MAX_OPERATIONAL_ENV_VARS,
                forall|i: int|
                    0 <= i < list@.len()
                        ==> spec_is_valid_posix_env_name((#[trigger] list@[i])@)
                            && !spec_is_secret_like_bytes(list@[i]@),
            decreases list@.len() - idx,
        {
            let ord = cmp_bytes_lex(list[idx].as_str().as_bytes(), item.as_str().as_bytes());
            if ord == 0 {
                return list;
            }
            if ord > 0 {
                break;
            }
            idx += 1;
        }
        list.insert(idx, item);
        list
    }

    fn insert_sorted_unique_secret(
        mut list: Vec<SecretEnvVarName>,
        item: SecretEnvVarName,
    ) -> (out: Vec<SecretEnvVarName>)
        requires
            list@.len() < MAX_SECRET_ENV_VARS,
            forall|i: int|
                0 <= i < list@.len() ==> spec_is_valid_posix_env_name((#[trigger] list@[i])@),
        ensures
            out@.len() <= list@.len() + 1,
            out@.len() <= MAX_SECRET_ENV_VARS,
            forall|i: int|
                0 <= i < out@.len() ==> spec_is_valid_posix_env_name((#[trigger] out@[i])@),
    {
        proof {
            vstd::prelude::use_type_invariant(&item);
        }
        let mut idx: usize = 0;
        while idx < list.len()
            invariant
                0 <= idx <= list@.len(),
                list@.len() < MAX_SECRET_ENV_VARS,
                forall|i: int|
                    0 <= i < list@.len() ==> spec_is_valid_posix_env_name((#[trigger] list@[i])@),
            decreases list@.len() - idx,
        {
            let ord = cmp_bytes_lex(list[idx].as_str().as_bytes(), item.as_str().as_bytes());
            if ord == 0 {
                return list;
            }
            if ord > 0 {
                break;
            }
            idx += 1;
        }
        list.insert(idx, item);
        list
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
    }

    #[cfg(verus_keep_ghost)]
    impl View for ChildEnvPolicy {
        type V = ChildEnvPolicyView;

        closed spec fn view(&self) -> ChildEnvPolicyView {
            ChildEnvPolicyView {
                profile_mask: self.profile_mask,
                operational_vars: self.operational_vars@.map_values(|v: OperationalEnvVarName| v@),
                secret_vars: self.secret_vars@.map_values(|v: SecretEnvVarName| v@),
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
    proof fn lemma_operational_only_forbids_secrets(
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

    /// Proves strict per-provider secret isolation: a secret-shaped variable
    /// explicitly declared on `provider_a` is allowed for `provider_a` and
    /// forbidden for any sibling `provider_b` that does not declare it.
    proof fn lemma_per_provider_secret_isolation(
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
        lemma_non_secret_layers_forbid_secret(provider_b, secret_name);
    }

    impl ChildEnvPolicy {
        #[verifier::type_invariant]
        closed spec fn inv(self) -> bool {
            &&& self.profile_mask <= PROFILE_MASK_ALL
            &&& self.operational_vars@.len() <= MAX_OPERATIONAL_ENV_VARS
            &&& self.secret_vars@.len() <= MAX_SECRET_ENV_VARS
            &&& forall|i: int|
                0 <= i < self.operational_vars@.len()
                    ==> spec_is_valid_posix_env_name((#[trigger] self.operational_vars@[i])@)
                        && !spec_is_secret_like_bytes(self.operational_vars@[i]@)
            &&& forall|i: int|
                0 <= i < self.secret_vars@.len()
                    ==> spec_is_valid_posix_env_name((#[trigger] self.secret_vars@[i])@)
        }

        /// Construct the minimal non-secret baseline policy (`0` profiles,
        /// `0` extra operational variables, `0` secrets).
        #[must_use]
        pub fn minimal() -> (out: Self)
            ensures
                out@.profile_mask == 0,
                out@.operational_vars.len() == 0,
                out@.secret_vars.len() == 0,
        {
            Self {
                profile_mask: 0,
                operational_vars: Vec::new(),
                secret_vars: Vec::new(),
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
        {
            Self {
                profile_mask: PROFILE_MASK_NETWORK_PROXY_AND_CA,
                operational_vars: Vec::new(),
                secret_vars: Vec::new(),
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
        {
            Self {
                profile_mask: PROFILE_MASK_ALL,
                operational_vars: Vec::new(),
                secret_vars: Vec::new(),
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
            }
            Self {
                profile_mask: mask,
                operational_vars: self.operational_vars,
                secret_vars: self.secret_vars,
            }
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
        {
            proof {
                vstd::prelude::use_type_invariant(self);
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
        {
            proof {
                vstd::prelude::use_type_invariant(self);
            }
            self.secret_vars.as_slice()
        }

        fn from_bounded_parts_verified(
            profiles: Vec<OperationalEnvProfile>,
            operational_vars: Vec<OperationalEnvVarName>,
            secret_vars: Vec<SecretEnvVarName>,
        ) -> (out: Self)
            requires
                profiles@.len() <= MAX_OPERATIONAL_ENV_PROFILES,
                operational_vars@.len() <= MAX_OPERATIONAL_ENV_VARS,
                secret_vars@.len() <= MAX_SECRET_ENV_VARS,
            ensures
                out@.profile_mask <= PROFILE_MASK_ALL,
                out@.operational_vars.len() <= MAX_OPERATIONAL_ENV_VARS,
                out@.secret_vars.len() <= MAX_SECRET_ENV_VARS,
        {
            let mut mask: u8 = 0;
            let mut p_idx: usize = 0;
            while p_idx < profiles.len()
                invariant
                    0 <= p_idx <= profiles@.len(),
                    mask <= PROFILE_MASK_ALL,
                decreases profiles@.len() - p_idx,
            {
                let bit = profile_bit(profiles[p_idx]);
                let next_mask = mask | bit;
                proof {
                    assert((mask | bit) <= PROFILE_MASK_ALL) by (bit_vector)
                        requires
                            mask <= PROFILE_MASK_ALL,
                            bit <= PROFILE_MASK_ALL,
                    ;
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
                    op_out@.len() + op_in@.len() <= MAX_OPERATIONAL_ENV_VARS,
                    forall|i: int|
                        0 <= i < op_out@.len()
                            ==> spec_is_valid_posix_env_name((#[trigger] op_out@[i])@)
                                && !spec_is_secret_like_bytes(op_out@[i]@),
                decreases op_in@.len(),
            {
                match op_in.pop() {
                    Some(var) => {
                        op_out = insert_sorted_unique_operational(op_out, var);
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
                    sec_out@.len() + sec_in@.len() <= MAX_SECRET_ENV_VARS,
                    forall|i: int|
                        0 <= i < sec_out@.len()
                            ==> spec_is_valid_posix_env_name((#[trigger] sec_out@[i])@),
                decreases sec_in@.len(),
            {
                match sec_in.pop() {
                    Some(var) => {
                        sec_out = insert_sorted_unique_secret(sec_out, var);
                    }
                    None => break,
                }
            }

            Self {
                profile_mask: mask,
                operational_vars: op_out,
                secret_vars: sec_out,
            }
        }

        fn try_new_verified(
            profiles: Vec<OperationalEnvProfile>,
            operational_vars: Vec<OperationalEnvVarName>,
            secret_vars: Vec<SecretEnvVarName>,
        ) -> (out: Result<Self, ChildEnvPolicyError>)
            ensures
                match out {
                    Ok(policy) => {
                        &&& policy@.profile_mask <= PROFILE_MASK_ALL
                        &&& policy@.operational_vars.len() <= MAX_OPERATIONAL_ENV_VARS
                        &&& policy@.secret_vars.len() <= MAX_SECRET_ENV_VARS
                    }
                    Err(ChildEnvPolicyError::TooManyProfiles { actual }) => {
                        actual == profiles@.len() && actual > MAX_OPERATIONAL_ENV_PROFILES
                    }
                    Err(ChildEnvPolicyError::TooManyOperationalVars { actual }) => {
                        actual == operational_vars@.len() && actual > MAX_OPERATIONAL_ENV_VARS
                    }
                    Err(ChildEnvPolicyError::TooManySecretVars { actual }) => {
                        actual == secret_vars@.len() && actual > MAX_SECRET_ENV_VARS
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
                        &&& policy@.operational_vars.len() <= MAX_OPERATIONAL_ENV_VARS
                    }
                    Err(ChildEnvPolicyError::TooManyOperationalVars { actual }) => {
                        actual == MAX_OPERATIONAL_ENV_VARS + 1
                    }
                    Err(_) => false,
                },
        {
            proof {
                vstd::prelude::use_type_invariant(&self);
                vstd::prelude::use_type_invariant(&var);
            }
            let Self { profile_mask, operational_vars: mut list, secret_vars } = self;
            let mut idx: usize = 0;
            while idx < list.len()
                invariant
                    0 <= idx <= list@.len(),
                    profile_mask == self@.profile_mask,
                    profile_mask <= PROFILE_MASK_ALL,
                    list@.len() <= MAX_OPERATIONAL_ENV_VARS,
                    secret_vars@.len() <= MAX_SECRET_ENV_VARS,
                    secret_vars@.map_values(|v: SecretEnvVarName| v@) == self@.secret_vars,
                    forall|i: int|
                        0 <= i < list@.len()
                            ==> spec_is_valid_posix_env_name((#[trigger] list@[i])@)
                                && !spec_is_secret_like_bytes(list@[i]@),
                    forall|i: int|
                        0 <= i < secret_vars@.len()
                            ==> spec_is_valid_posix_env_name((#[trigger] secret_vars@[i])@),
                decreases list@.len() - idx,
            {
                let ord = cmp_bytes_lex(list[idx].as_str().as_bytes(), var.as_str().as_bytes());
                if ord == 0 {
                    return Ok(Self {
                        profile_mask,
                        operational_vars: list,
                        secret_vars,
                    });
                }
                if ord > 0 {
                    break;
                }
                idx += 1;
            }
            if list.len() == MAX_OPERATIONAL_ENV_VARS {
                return Err(ChildEnvPolicyError::TooManyOperationalVars {
                    actual: MAX_OPERATIONAL_ENV_VARS + 1,
                });
            }
            list.insert(idx, var);
            Ok(Self { profile_mask, operational_vars: list, secret_vars })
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
                        &&& policy@.secret_vars.len() <= MAX_SECRET_ENV_VARS
                    }
                    Err(ChildEnvPolicyError::TooManySecretVars { actual }) => {
                        actual == MAX_SECRET_ENV_VARS + 1
                    }
                    Err(_) => false,
                },
        {
            proof {
                vstd::prelude::use_type_invariant(&self);
                vstd::prelude::use_type_invariant(&var);
            }
            let Self { profile_mask, operational_vars, secret_vars: mut list } = self;
            let mut idx: usize = 0;
            while idx < list.len()
                invariant
                    0 <= idx <= list@.len(),
                    profile_mask == self@.profile_mask,
                    profile_mask <= PROFILE_MASK_ALL,
                    operational_vars@.len() <= MAX_OPERATIONAL_ENV_VARS,
                    operational_vars@.map_values(|v: OperationalEnvVarName| v@)
                        == self@.operational_vars,
                    list@.len() <= MAX_SECRET_ENV_VARS,
                    forall|i: int|
                        0 <= i < operational_vars@.len()
                            ==> spec_is_valid_posix_env_name((#[trigger] operational_vars@[i])@)
                                && !spec_is_secret_like_bytes(operational_vars@[i]@),
                    forall|i: int|
                        0 <= i < list@.len()
                            ==> spec_is_valid_posix_env_name((#[trigger] list@[i])@),
                decreases list@.len() - idx,
            {
                let ord = cmp_bytes_lex(list[idx].as_str().as_bytes(), var.as_str().as_bytes());
                if ord == 0 {
                    return Ok(Self {
                        profile_mask,
                        operational_vars,
                        secret_vars: list,
                    });
                }
                if ord > 0 {
                    break;
                }
                idx += 1;
            }
            if list.len() == MAX_SECRET_ENV_VARS {
                return Err(ChildEnvPolicyError::TooManySecretVars {
                    actual: MAX_SECRET_ENV_VARS + 1,
                });
            }
            list.insert(idx, var);
            Ok(Self { profile_mask, operational_vars, secret_vars: list })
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
    pub fn try_new(
        profiles: Vec<OperationalEnvProfile>,
        operational_vars: Vec<OperationalEnvVarName>,
        secret_vars: Vec<SecretEnvVarName>,
    ) -> Result<Self, ChildEnvPolicyError> {
        Self::try_new_verified(profiles, operational_vars, secret_vars)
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
        self.allows_raw_name(name.as_str())
    }

    /// Return `true` when raw environment variable key `name` is permitted by
    /// this policy.
    #[must_use]
    pub(crate) fn allows_raw_name(&self, name: &str) -> bool {
        if BASE_ALLOWED_CHILD_ENV_EXACT.contains(&name) {
            return true;
        }
        for &profile in OperationalEnvProfile::members() {
            if self.has_profile(profile) && profile.env_vars().contains(&name) {
                return true;
            }
        }
        let bytes = name.as_bytes();
        self.contains_operational_bytes(bytes) || self.contains_secret_bytes(bytes)
    }
}

#[derive(serde::Serialize)]
struct ChildEnvPolicyWireRef<'a> {
    profiles: Vec<OperationalEnvProfile>,
    operational_vars: &'a [OperationalEnvVarName],
    secret_vars: &'a [SecretEnvVarName],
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
            wire.profiles,
            wire.operational_vars,
            wire.secret_vars,
        ))
    }
}

#[cfg(test)]
#[path = "../tests/unit/env_policy.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/env_policy.rs"]
mod proptests;
