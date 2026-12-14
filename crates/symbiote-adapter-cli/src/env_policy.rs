//! Typed, bounded child-process environment passthrough policy.
//!
//! Separates the minimal non-secret OS baseline from closed operational
//! profiles, validated non-secret operational keys, and explicit per-provider
//! opt-in secret variable names with Verus-verified isolation invariants.

use core::fmt;
use core::str::FromStr;

#[cfg(verus_keep_ghost)]
use vstd::prelude::{Seq, View, int, seq};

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

#[cfg(test)]
mod tests {
    use core::str::FromStr;

    use super::{
        BASE_ALLOWED_CHILD_ENV_EXACT, CA_BUNDLE_ENV_VARS, CODEX_CONFIG_ENV_VARS, EnvVarName,
        EnvVarNameError, MAX_ENV_VAR_NAME_BYTES, NETWORK_PROXY_ENV_VARS, OperationalEnvProfile,
    };

    mod operational_env_profile {
        use super::*;

        mod env_vars {
            use super::*;

            #[test]
            fn maps_every_closed_profile_to_valid_non_secret_names_and_round_trips_wire() {
                assert_eq!(OperationalEnvProfile::members().len(), 3);
                assert_eq!(OperationalEnvProfile::NetworkProxy.env_vars(), NETWORK_PROXY_ENV_VARS);
                assert_eq!(OperationalEnvProfile::CaBundle.env_vars(), CA_BUNDLE_ENV_VARS);
                assert_eq!(OperationalEnvProfile::CodexConfig.env_vars(), CODEX_CONFIG_ENV_VARS);

                for &key in BASE_ALLOWED_CHILD_ENV_EXACT {
                    assert_eq!(
                        EnvVarName::try_new(key).as_ref().map(EnvVarName::is_secret_like),
                        Ok(false),
                        "baseline key `{key}` must be valid and non-secret"
                    );
                }

                for (idx, &profile) in OperationalEnvProfile::members().iter().enumerate() {
                    let wire = profile.as_str();
                    assert_eq!(profile.to_string(), wire);
                    assert_eq!(OperationalEnvProfile::verus_from_index(idx), Some(profile));
                    assert_eq!(
                        OperationalEnvProfile::verus_parse_bytes(wire.as_bytes()),
                        Some(profile)
                    );
                    assert_eq!(OperationalEnvProfile::parse(wire), Ok(profile));
                    assert_eq!(OperationalEnvProfile::from_str(wire), Ok(profile));
                    let encoded = serde_json::to_string(&profile).ok();
                    assert_eq!(
                        encoded
                            .as_deref()
                            .and_then(|s| serde_json::from_str::<OperationalEnvProfile>(s).ok()),
                        Some(profile)
                    );
                    for &key in profile.env_vars() {
                        assert_eq!(
                            EnvVarName::try_new(key).as_ref().map(EnvVarName::is_secret_like),
                            Ok(false),
                            "profile key `{key}` must be valid and non-secret"
                        );
                    }
                }
                assert_eq!(OperationalEnvProfile::verus_from_index(3), None);
                assert_eq!(OperationalEnvProfile::verus_parse_bytes(b"unknown"), None);
                assert!(OperationalEnvProfile::parse("unknown").is_err());
                assert!(OperationalEnvProfile::from_str("unknown").is_err());
                assert!(serde_json::from_str::<OperationalEnvProfile>("\"unknown\"").is_err());
                assert!(serde_json::from_str::<OperationalEnvProfile>("123").is_err());
                assert!(schemars::schema_for!(OperationalEnvProfile).as_object().is_some());
            }
        }
    }

    mod env_var_name_error {
        use super::*;

        mod fmt {
            use super::*;

            mod display {
                use super::*;

                mod fmt {
                    use super::*;

                    #[test]
                    fn displays_every_variant_with_detail() {
                        let byte_len = EnvVarNameError::ByteLen { actual: 0 };
                        assert!(byte_len.to_string().contains('0'));
                        assert!(byte_len.to_string().contains("128"));

                        let invalid = EnvVarNameError::InvalidChar;
                        assert!(invalid.to_string().contains("ASCII"));

                        let leading = EnvVarNameError::LeadingDigit;
                        assert!(leading.to_string().contains("digit"));

                        for err in [byte_len, invalid, leading] {
                            let dyn_err: &dyn core::error::Error = &err;
                            assert_eq!(dyn_err.to_string(), err.to_string());
                        }
                    }
                }
            }
        }
    }

    mod env_var_name {
        use super::*;

        mod try_new {
            use super::*;

            #[test]
            fn accepts_valid_posix_names_and_rejects_invalid_inputs() {
                let upper = EnvVarName::try_new("OPENAI_API_KEY");
                assert_eq!(upper.as_ref().map(EnvVarName::as_str), Ok("OPENAI_API_KEY"));

                let lower = EnvVarName::try_new("https_proxy");
                assert_eq!(lower.as_ref().map(EnvVarName::as_str), Ok("https_proxy"));

                let underscore = EnvVarName::try_new("_PRIVATE_09_z");
                assert_eq!(underscore.as_ref().map(EnvVarName::as_str), Ok("_PRIVATE_09_z"));

                let max_len = "A".repeat(MAX_ENV_VAR_NAME_BYTES);
                assert_eq!(
                    EnvVarName::try_new(max_len.clone()).as_ref().map(EnvVarName::as_str),
                    Ok(max_len.as_str())
                );

                assert_eq!(EnvVarName::try_new(""), Err(EnvVarNameError::ByteLen { actual: 0 }));
                assert_eq!(
                    EnvVarName::try_new("A".repeat(MAX_ENV_VAR_NAME_BYTES + 1)),
                    Err(EnvVarNameError::ByteLen { actual: MAX_ENV_VAR_NAME_BYTES + 1 })
                );

                for leading_digit in ["0", "0ABC", "5_VAR", "9Z"] {
                    assert_eq!(
                        EnvVarName::try_new(leading_digit),
                        Err(EnvVarNameError::LeadingDigit)
                    );
                }

                for invalid in [
                    "FOO=BAR", "FOO BAR", " FOO", "FOO ", "FOO\0BAR", "FOO\nBAR", "FOO-BAR",
                    "FOO.BAR", "CAFÉ",
                ] {
                    assert_eq!(EnvVarName::try_new(invalid), Err(EnvVarNameError::InvalidChar));
                }
            }

            #[test]
            fn classifies_secret_tokens_case_insensitively_and_allows_operational_names() {
                for secret in [
                    "KEY",
                    "api_key",
                    "OPENAI_API_KEY",
                    "MY_SECRET_VAL",
                    "secret",
                    "GH_TOKEN",
                    "token_a",
                    "DB_PASSWORD",
                    "password",
                    "HTTP_PASSWD",
                    "passwd",
                    "GOOGLE_APPLICATION_CREDENTIALS",
                    "credential",
                    "PROXY_AUTH",
                    "auth",
                    "SESSION_COOKIE",
                    "cookie",
                    "RSA_PRIVATE_PEM",
                    "private",
                    "SSH_PASSPHRASE",
                    "passphrase",
                    "OPENRESPONSES_BEARER",
                    "bearer",
                    "a_z_key_0",
                ] {
                    let parsed = EnvVarName::try_new(secret).ok();
                    assert_eq!(
                        parsed.as_ref().map(EnvVarName::is_secret_like),
                        Some(true),
                        "expected secret-like classification for `{secret}`"
                    );
                }

                for non_secret in [
                    "A",
                    "PATH",
                    "HOME",
                    "HTTP_PROXY",
                    "https_proxy",
                    "ALL_PROXY",
                    "NO_PROXY",
                    "SSL_CERT_FILE",
                    "SSL_CERT_DIR",
                    "CURL_CA_BUNDLE",
                    "CODEX_HOME",
                    "XDG_CONFIG_HOME",
                    "Z_09_a",
                    "KE",
                    "PAS",
                ] {
                    let parsed = EnvVarName::try_new(non_secret).ok();
                    assert_eq!(
                        parsed.as_ref().map(EnvVarName::is_secret_like),
                        Some(false),
                        "expected non-secret classification for `{non_secret}`"
                    );
                }
            }
        }

        mod clone {
            use super::*;

            #[test]
            fn clones_preserving_exact_name() {
                let name = EnvVarName::try_new("CODEX_HOME").ok();
                let cloned = name.clone();
                assert_eq!(cloned, name);
                assert_eq!(cloned.as_ref().map(EnvVarName::as_str), Some("CODEX_HOME"));
            }
        }

        mod fmt {
            use super::*;

            mod display {
                use super::*;

                mod fmt {
                    use super::*;

                    #[test]
                    fn formats_inner_name() {
                        let name = EnvVarName::try_new("SSL_CERT_FILE").ok();
                        assert_eq!(
                            name.as_ref().map(ToString::to_string).as_deref(),
                            Some("SSL_CERT_FILE")
                        );
                    }
                }
            }
        }

        mod from_str {
            use super::*;

            #[test]
            fn parses_valid_and_rejects_invalid() {
                assert_eq!(
                    EnvVarName::from_str("CODEX_HOME").as_ref().map(EnvVarName::as_str),
                    Ok("CODEX_HOME")
                );
                assert_eq!(EnvVarName::from_str("9BAD"), Err(EnvVarNameError::LeadingDigit));
            }
        }

        mod try_from {
            use super::*;

            mod str {
                use super::*;

                #[test]
                fn converts_str_and_rejects_invalid() {
                    assert_eq!(
                        EnvVarName::try_from("SSL_CERT_FILE").as_ref().map(EnvVarName::as_str),
                        Ok("SSL_CERT_FILE")
                    );
                    assert_eq!(EnvVarName::try_from("BAD=1"), Err(EnvVarNameError::InvalidChar));
                }
            }
        }

        mod serde {
            use super::*;

            mod serialize {
                use super::*;

                #[test]
                fn serializes_as_json_string() {
                    let name = EnvVarName::try_new("OPENAI_API_KEY").ok();
                    let encoded = name.as_ref().and_then(|v| serde_json::to_string(v).ok());
                    assert_eq!(encoded.as_deref(), Some("\"OPENAI_API_KEY\""));
                }
            }

            mod deserialize {
                use super::*;

                #[test]
                fn deserializes_valid_and_rejects_invalid_json() {
                    let parsed = serde_json::from_str::<EnvVarName>("\"OPENAI_API_KEY\"");
                    assert_eq!(
                        parsed.as_ref().map(EnvVarName::as_str).ok(),
                        Some("OPENAI_API_KEY")
                    );
                    assert!(serde_json::from_str::<EnvVarName>("\"1BAD\"").is_err());
                    assert!(serde_json::from_str::<EnvVarName>("\"BAD=1\"").is_err());
                    assert!(serde_json::from_str::<EnvVarName>("123").is_err());
                }
            }
        }
    }
}

#[cfg(test)]
mod proptests {
    use core::str::FromStr;

    use proptest::prelude::*;

    use super::{
        CA_BUNDLE_ENV_VARS, CODEX_CONFIG_ENV_VARS, EnvVarName, EnvVarNameError,
        MAX_ENV_VAR_NAME_BYTES, NETWORK_PROXY_ENV_VARS, OperationalEnvProfile,
    };

    mod operational_env_profile {
        use super::*;

        mod env_vars {
            use super::*;

            proptest! {
                #[test]
                fn returns_expected_non_secret_slice_and_round_trips_wire(idx in 0usize..3) {
                    let profile = OperationalEnvProfile::members()[idx];
                    let expected = match profile {
                        OperationalEnvProfile::NetworkProxy => NETWORK_PROXY_ENV_VARS,
                        OperationalEnvProfile::CaBundle => CA_BUNDLE_ENV_VARS,
                        OperationalEnvProfile::CodexConfig => CODEX_CONFIG_ENV_VARS,
                    };
                    prop_assert_eq!(profile.env_vars(), expected);
                    prop_assert_eq!(OperationalEnvProfile::parse(profile.as_str()), Ok(profile));
                    for &key in profile.env_vars() {
                        let parsed = EnvVarName::try_new(key);
                        prop_assert_eq!(parsed.as_ref().map(EnvVarName::is_secret_like), Ok(false));
                    }
                }
            }
        }
    }

    fn valid_posix_env_strategy() -> impl Strategy<Value = String> {
        "[A-Za-z_][A-Za-z0-9_]{0,63}"
    }

    mod env_var_name_error {
        use super::*;

        mod fmt {
            use super::*;

            mod display {
                use super::*;

                mod fmt {
                    use super::*;

                    proptest! {
                        #[test]
                        fn displays_non_empty_reason_for_every_variant(actual in 0usize..=256) {
                            let byte_len = EnvVarNameError::ByteLen { actual };
                            prop_assert!(byte_len.to_string().contains(&actual.to_string()));
                            prop_assert!(EnvVarNameError::InvalidChar.to_string().contains("ASCII"));
                            prop_assert!(EnvVarNameError::LeadingDigit.to_string().contains("digit"));
                        }
                    }
                }
            }
        }
    }

    mod env_var_name {
        use super::*;

        mod try_new {
            use super::*;

            proptest! {
                #[test]
                fn validates_posix_grammar(
                    valid in valid_posix_env_strategy(),
                    digit in b'0'..=b'9',
                    suffix in "[A-Za-z0-9_]{0,16}",
                    bad_char in prop_oneof![Just('='), Just(' '), Just('-'), Just('.'), Just('\n'), Just('\0')],
                    extra_len in 1usize..=16,
                ) {
                    let parsed = EnvVarName::try_new(valid.clone());
                    prop_assert_eq!(parsed.as_ref().map(EnvVarName::as_str), Ok(valid.as_str()));

                    let leading_digit = format!("{}{}", char::from(digit), suffix);
                    prop_assert_eq!(
                        EnvVarName::try_new(leading_digit),
                        Err(EnvVarNameError::LeadingDigit)
                    );

                    let invalid_char = format!("A{bad_char}B");
                    prop_assert_eq!(
                        EnvVarName::try_new(invalid_char),
                        Err(EnvVarNameError::InvalidChar)
                    );

                    prop_assert_eq!(
                        EnvVarName::try_new(""),
                        Err(EnvVarNameError::ByteLen { actual: 0 })
                    );
                    let too_long = "A".repeat(MAX_ENV_VAR_NAME_BYTES + extra_len);
                    prop_assert_eq!(
                        EnvVarName::try_new(too_long),
                        Err(EnvVarNameError::ByteLen { actual: MAX_ENV_VAR_NAME_BYTES + extra_len })
                    );
                }

                #[test]
                fn detects_every_secret_token_case_insensitively_and_rejects_clean_names(
                    prefix in "[A-Za-z_][A-Za-z0-9_]{0,6}",
                    suffix in "[A-Za-z0-9_]{0,6}",
                    token_idx in 0usize..11,
                    lowercase in any::<bool>(),
                    clean_idx in 0usize..10,
                ) {
                    const TOKENS: [&str; 11] = [
                        "KEY",
                        "SECRET",
                        "TOKEN",
                        "PASSWORD",
                        "PASSWD",
                        "CREDENTIAL",
                        "AUTH",
                        "COOKIE",
                        "PRIVATE",
                        "PASSPHRASE",
                        "BEARER",
                    ];
                    const CLEAN: [&str; 10] = [
                        "A",
                        "PATH",
                        "HOME",
                        "HTTP_PROXY",
                        "https_proxy",
                        "NO_PROXY",
                        "SSL_CERT_FILE",
                        "SSL_CERT_DIR",
                        "CURL_CA_BUNDLE",
                        "CODEX_HOME",
                    ];

                    let tok = if lowercase {
                        TOKENS[token_idx].to_ascii_lowercase()
                    } else {
                        TOKENS[token_idx].to_owned()
                    };
                    let with_tok = format!("{prefix}_{tok}_{suffix}");
                    let parsed_secret = EnvVarName::try_new(with_tok);
                    prop_assert_eq!(parsed_secret.as_ref().map(EnvVarName::is_secret_like), Ok(true));

                    let parsed_clean = EnvVarName::try_new(CLEAN[clean_idx]);
                    prop_assert_eq!(parsed_clean.as_ref().map(EnvVarName::is_secret_like), Ok(false));
                }
            }
        }

        mod clone {
            use super::*;

            proptest! {
                #[test]
                fn clone_equals_original(valid in valid_posix_env_strategy()) {
                    if let Ok(name) = EnvVarName::try_new(valid) {
                        let cloned = name.clone();
                        prop_assert_eq!(cloned.as_str(), name.as_str());
                        prop_assert_eq!(cloned, name);
                    }
                }
            }
        }

        mod fmt {
            use super::*;

            mod display {
                use super::*;

                mod fmt {
                    use super::*;

                    proptest! {
                        #[test]
                        fn display_matches_as_str(valid in valid_posix_env_strategy()) {
                            if let Ok(name) = EnvVarName::try_new(valid.clone()) {
                                prop_assert_eq!(name.to_string(), valid);
                            }
                        }
                    }
                }
            }
        }

        mod from_str {
            use super::*;

            proptest! {
                #[test]
                fn agrees_with_try_new(valid in valid_posix_env_strategy(), digit in b'0'..=b'9') {
                    prop_assert_eq!(EnvVarName::from_str(&valid), EnvVarName::try_new(valid));
                    let bad = format!("{}X", char::from(digit));
                    prop_assert_eq!(EnvVarName::from_str(&bad), Err(EnvVarNameError::LeadingDigit));
                }
            }
        }

        mod try_from {
            use super::*;

            mod str {
                use super::*;

                proptest! {
                    #[test]
                    fn agrees_with_from_str(valid in valid_posix_env_strategy(), digit in b'0'..=b'9') {
                        prop_assert_eq!(EnvVarName::try_from(valid.as_str()), EnvVarName::from_str(&valid));
                        let bad = format!("{}Y", char::from(digit));
                        prop_assert_eq!(EnvVarName::try_from(bad.as_str()), Err(EnvVarNameError::LeadingDigit));
                    }
                }
            }
        }

        mod serde {
            use super::*;

            mod serialize {
                use super::*;

                proptest! {
                    #[test]
                    fn serializes_to_exact_json_string(valid in valid_posix_env_strategy()) {
                        if let Ok(name) = EnvVarName::try_new(valid.clone()) {
                            let encoded = serde_json::to_string(&name).ok();
                            prop_assert_eq!(encoded, Some(format!("\"{valid}\"")));
                        }
                    }
                }
            }

            mod deserialize {
                use super::*;

                proptest! {
                    #[test]
                    fn round_trips_valid_and_rejects_leading_digit(
                        valid in valid_posix_env_strategy(),
                        digit in b'0'..=b'9',
                    ) {
                        let json = format!("\"{valid}\"");
                        let decoded = serde_json::from_str::<EnvVarName>(&json).ok();
                        prop_assert_eq!(decoded.as_ref().map(EnvVarName::as_str), Some(valid.as_str()));

                        let bad = format!("\"{}Z\"", char::from(digit));
                        prop_assert!(serde_json::from_str::<EnvVarName>(&bad).is_err());
                    }
                }
            }
        }
    }
}
