//! Strict, zero-dependency pure-Rust `dag-chart` `plan.yaml` parser.

use alloc::borrow::ToOwned;
use alloc::collections::BTreeSet;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::str::FromStr;

#[cfg(verus_keep_ghost)]
use vstd::prelude::{Seq, SpecBitOr, SpecShl, int, nat};

use symbiote_kernel::is_safe_unicode_line;
#[cfg(verus_keep_ghost)]
use symbiote_kernel::{spec_chars_safe_unicode_line, spec_is_safe_unicode_scalar};

use crate::domain::{
    MAX_DEPENDS_PER_TASK, MAX_PLAN_TASKS, MAX_PLAN_YAML_BYTES, PlanTask, PlanYaml,
    SafeUnicodeLineError, TaskAssignee, TaskBranch, TaskDescription, TaskId, TaskStatus, TaskTitle,
    TaskWorktreePath,
};
use crate::graph::{TaskGraph, TaskGraphError};

/// Rejection returned when parsing a `dag-chart` [`PlanYaml`] fails syntax, schema, or DAG checks.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PlanParseError {
    /// Raw YAML text violated [`PlanYaml`] byte bounds.
    #[error("invalid plan YAML document: {0}")]
    InvalidYamlDocument(String),
    /// YAML syntax error at a 1-based line number.
    #[error("YAML syntax error on line {line}: {detail}")]
    YamlSyntax {
        /// 1-based line number where the syntax error occurred.
        line: usize,
        /// Human-readable syntax diagnostic.
        detail: String,
    },
    /// Document did not declare a top-level `tasks:` section.
    #[error("plan YAML must declare a top-level `tasks:` section")]
    MissingTasksSection,
    /// Document declared an unrecognized top-level YAML key.
    #[error("unknown top-level YAML key `{key}` on line {line}")]
    UnknownTopLevelKey {
        /// 1-based line number of the unrecognized key.
        line: usize,
        /// Unrecognized key text.
        key: String,
    },
    /// Document declared a known `dag-chart` top-level YAML key that `symbiote-plan` does not support.
    #[error(
        "unsupported `dag-chart` top-level YAML key `{key}` on line {line}: `symbiote-plan` does not support this key"
    )]
    UnsupportedTopLevelKey {
        /// 1-based line number of the unsupported key.
        line: usize,
        /// Known unsupported `dag-chart` top-level key name.
        key: &'static str,
    },
    /// Document declared a top-level YAML key more than once.
    #[error("duplicate top-level YAML key `{key}` on line {line}")]
    DuplicateTopLevelKey {
        /// 1-based line number of the duplicate key.
        line: usize,
        /// Duplicated top-level key text.
        key: String,
    },
    /// A task mapping declared an unrecognized field outside the `dag-chart` schema.
    #[error("unknown task field `{field}` on line {line}")]
    UnknownTaskField {
        /// 1-based line number of the unrecognized field.
        line: usize,
        /// Unrecognized field name.
        field: String,
    },
    /// A task mapping declared a known `dag-chart` field that `symbiote-plan` does not support.
    #[error(
        "unsupported `dag-chart` task field `{field}` on line {line}: `symbiote-plan` does not support this field"
    )]
    UnsupportedTaskField {
        /// 1-based line number of the unsupported field.
        line: usize,
        /// Known unsupported `dag-chart` task field name.
        field: &'static str,
    },
    /// A task mapping declared the same field more than once.
    #[error("duplicate task field `{field}` on line {line}")]
    DuplicateField {
        /// 1-based line number of the duplicate field.
        line: usize,
        /// Duplicated field name.
        field: String,
    },
    /// A task mapping omitted a required field (`id`, `title`, or `status`).
    #[error("task starting on line {line} is missing required field `{field}`")]
    MissingRequiredField {
        /// 1-based line number where the task began.
        line: usize,
        /// Required field name.
        field: &'static str,
    },
    /// A task field value failed domain validation.
    #[error("invalid value for `{field}` on line {line}: {detail}")]
    InvalidFieldValue {
        /// 1-based line number of the field.
        line: usize,
        /// Field name.
        field: &'static str,
        /// Domain validation diagnostic.
        detail: String,
    },
    /// Parsed tasks violated [`TaskGraph`] bounds, references, or acyclicity.
    #[error("task plan validation failed: {0}")]
    InvalidGraph(#[from] TaskGraphError),
}

impl TaskGraph {
    /// Parse a validated [`PlanYaml`] document into a canonically ordered [`TaskGraph`].
    ///
    /// # Errors
    ///
    /// Returns [`PlanParseError`] when YAML syntax, schema fields, domain
    /// bounds, or `TaskGraph` acyclicity checks fail.
    pub fn from_yaml(yaml: &PlanYaml) -> Result<Self, PlanParseError> {
        parse_plan_yaml(yaml)
    }
}

impl FromStr for TaskGraph {
    type Err = PlanParseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if s.is_empty() {
            return Err(PlanParseError::InvalidYamlDocument(
                "plan YAML document must not be empty".to_owned(),
            ));
        }
        if s.len() > MAX_PLAN_YAML_BYTES {
            return Err(PlanParseError::InvalidYamlDocument(alloc::format!(
                "plan YAML document is {} bytes, exceeding maximum {MAX_PLAN_YAML_BYTES}",
                s.len()
            )));
        }
        parse_plan_yaml_str(s)
    }
}

/// Parse a bounded `dag-chart` [`PlanYaml`] document into a validated [`TaskGraph`].
///
/// Enforces strict fail-closed parsing over the `dag-chart` `tasks:` schema:
/// supports plain, single-quoted (`''`), double-quoted (full YAML 1.2 escape
/// set), and block (`|` / `>`) scalars, inline and block `depends_on` sequences, and auxiliary `dag-chart`
/// metadata (`decision`, `error`, `evidence`, `evidence_waived`,
/// `qualification_evidence`, `gh_pull_request`, `git_base_revision`,
/// `git_head_revision`, and `git_prerequisites`) while rejecting known
/// unsupported `dag-chart` top-level keys and task fields (`baseline`,
/// `baseline_gates`, `functional_checkpoint`, `scope`, `instructions`, and
/// sibling `dag-chart` declarations) with explicit unsupported-field errors,
/// and rejecting unknown keys, duplicate fields, missing required fields,
/// malformed syntax, and task or dependency overflows.
/// Execution fields are retained on each [`PlanTask`]; auxiliary audit fields
/// are validated and not carried into `WorkflowNet` execution.
///
/// # Errors
///
/// Returns [`PlanParseError`] when syntax, schema, domain, or DAG validation fails.
pub fn parse_plan_yaml(yaml: &PlanYaml) -> Result<TaskGraph, PlanParseError> {
    parse_plan_yaml_str(yaml.as_str())
}

#[inline]
const fn is_yaml_ws_byte(b: u8) -> bool {
    b == b' ' || b == b'\t'
}

#[inline]
fn trim_yaml_ws_start(s: &str) -> &str {
    s.trim_start_matches([' ', '\t'])
}

#[inline]
fn trim_yaml_ws_end(s: &str) -> &str {
    s.trim_end_matches([' ', '\t'])
}

#[inline]
fn trim_yaml_ws(s: &str) -> &str {
    trim_yaml_ws_end(trim_yaml_ws_start(s))
}

fn is_doc_marker(line: &str, marker: &str) -> bool {
    let Some(rest) = line.strip_prefix(marker) else {
        return false;
    };
    rest.is_empty()
        || (rest.as_bytes().first().is_some_and(|&b| is_yaml_ws_byte(b))
            && strip_inline_comment(rest).is_empty())
}

verin::verus! {
    /// Whether a scanned YAML input line ended with a line break or reached EOF
    /// without a trailing line break.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum LineTermination {
        /// Line ended with a YAML 1.2 line break (`\n`, `\r\n`, or `\r`).
        LineBreak,
        /// Final line reached end of input without a trailing line break.
        EndOfInput,
    }

    /// YAML 1.2 §8.1.1.2 block scalar chomping indicator.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum BlockChomp {
        /// Strip (`-`): remove the final line break and trailing empty lines.
        Strip,
        /// Clip (default): keep the final line break when present and drop trailing empty lines.
        Clip,
        /// Keep (`+`): keep the final line break when present and every trailing empty-line break.
        Keep,
    }

    /// Specification count of trailing `\n` breaks emitted after non-empty block
    /// scalar content under YAML 1.2 §8.1.1.2, never inventing a line break when
    /// the final content line reached EOF without one.
    spec fn spec_block_scalar_trailing_newlines(
        chomp: BlockChomp,
        last_content: LineTermination,
        trailing_blank_breaks: usize,
    ) -> nat {
        match (chomp, last_content) {
            (BlockChomp::Strip, _) | (_, LineTermination::EndOfInput) => 0,
            (BlockChomp::Clip, LineTermination::LineBreak) => 1,
            (BlockChomp::Keep, LineTermination::LineBreak) => (trailing_blank_breaks as nat) + 1,
        }
    }

    /// Compute the exact number of trailing `\n` breaks to append after non-empty
    /// block scalar content under YAML 1.2 §8.1.1.2.
    #[inline]
    #[must_use]
    const fn block_scalar_trailing_newlines(
        chomp: BlockChomp,
        last_content: LineTermination,
        trailing_blank_breaks: usize,
    ) -> (out: usize)
        requires
            trailing_blank_breaks < usize::MAX,
        ensures
            out as nat == spec_block_scalar_trailing_newlines(
                chomp,
                last_content,
                trailing_blank_breaks,
            ),
            matches!(last_content, LineTermination::EndOfInput) ==> out == 0,
            matches!(chomp, BlockChomp::Strip) ==> out == 0,
    {
        match (chomp, last_content) {
            (BlockChomp::Strip, _) | (_, LineTermination::EndOfInput) => 0,
            (BlockChomp::Clip, LineTermination::LineBreak) => 1,
            (BlockChomp::Keep, LineTermination::LineBreak) => trailing_blank_breaks + 1,
        }
    }

    /// Proof that YAML 1.2 §8.1.1.2 chomping never fabricates a trailing line
    /// break at EOF (`LineTermination::EndOfInput`) and partitions all six
    /// `(BlockChomp, LineTermination)` pairs into exact newline counts.
    proof fn lemma_block_scalar_chomp_partition(
        chomp: BlockChomp,
        last_content: LineTermination,
        trailing_blank_breaks: usize,
    )
        ensures
            spec_block_scalar_trailing_newlines(chomp, last_content, trailing_blank_breaks) == 0
                <==> (matches!(chomp, BlockChomp::Strip)
                    || matches!(last_content, LineTermination::EndOfInput)),
            matches!((chomp, last_content), (BlockChomp::Clip, LineTermination::LineBreak))
                ==> spec_block_scalar_trailing_newlines(
                    chomp,
                    last_content,
                    trailing_blank_breaks,
                ) == 1,
            matches!((chomp, last_content), (BlockChomp::Keep, LineTermination::LineBreak))
                ==> spec_block_scalar_trailing_newlines(
                    chomp,
                    last_content,
                    trailing_blank_breaks,
                ) == (trailing_blank_breaks as nat) + 1,
    {
    }

    /// Closed classification of a YAML 1.2 §5.7 fixed-width hexadecimal Unicode
    /// scalar escape (`\xNN`, `\uNNNN`, or `\UNNNNNNNN`).
    enum YamlHexEscapeWidth {
        /// `\xNN`: 2 hexadecimal digits (`U+0000..=U+00FF`).
        Two,
        /// `\uNNNN`: 4 hexadecimal digits (`U+0000..=U+FFFF`, excluding surrogates).
        Four,
        /// `\UNNNNNNNN`: 8 hexadecimal digits (`U+0000..=U+10FFFF`, excluding surrogates).
        Eight,
    }

    impl YamlHexEscapeWidth {
        /// Exact hexadecimal digit count required by this YAML 1.2 hex escape width.
        #[inline]
        #[must_use]
        const fn hex_digits(self) -> (out: usize)
            ensures
                out == match self {
                    Self::Two => 2usize,
                    Self::Four => 4usize,
                    Self::Eight => 8usize,
                },
                out == 2 || out == 4 || out == 8,
        {
            match self {
                Self::Two => 2,
                Self::Four => 4,
                Self::Eight => 8,
            }
        }
    }

    /// Closed classification of a YAML 1.2 §5.7 (`c-ns-esc-char`) escape
    /// indicator following `\` inside a double-quoted scalar.
    enum YamlDoubleQuotedEscape {
        /// Fixed single-character escape decoding directly to a Unicode scalar.
        Single(char),
        /// Fixed-width hexadecimal Unicode scalar escape (`\xNN`, `\uNNNN`, `\UNNNNNNNN`).
        Hex(YamlHexEscapeWidth),
    }

    /// Specification classifier for YAML 1.2 §5.7 (`c-ns-esc-char`) double-quoted
    /// escape indicators: maps all 21 valid indicators (`0`, `a`, `b`, `t`,
    /// literal HTAB, `n`, `v`, `f`, `r`, `e`, literal space, `"`, `/`, `\`, `N`,
    /// `_`, `L`, `P`, `x`, `u`, `U`) to their exact decoded scalar or hex width,
    /// and fails closed (`None`) on every other character.
    spec fn spec_classify_yaml_double_quoted_escape(
        indicator: char,
    ) -> Option<YamlDoubleQuotedEscape> {
        match indicator {
            '0' => Some(YamlDoubleQuotedEscape::Single('\0')),
            'a' => Some(YamlDoubleQuotedEscape::Single('\x07')),
            'b' => Some(YamlDoubleQuotedEscape::Single('\x08')),
            't' | '\t' => Some(YamlDoubleQuotedEscape::Single('\t')),
            'n' => Some(YamlDoubleQuotedEscape::Single('\n')),
            'v' => Some(YamlDoubleQuotedEscape::Single('\x0B')),
            'f' => Some(YamlDoubleQuotedEscape::Single('\x0C')),
            'r' => Some(YamlDoubleQuotedEscape::Single('\r')),
            'e' => Some(YamlDoubleQuotedEscape::Single('\x1B')),
            ' ' => Some(YamlDoubleQuotedEscape::Single(' ')),
            '"' => Some(YamlDoubleQuotedEscape::Single('"')),
            '/' => Some(YamlDoubleQuotedEscape::Single('/')),
            '\\' => Some(YamlDoubleQuotedEscape::Single('\\')),
            'N' => Some(YamlDoubleQuotedEscape::Single('\u{0085}')),
            '_' => Some(YamlDoubleQuotedEscape::Single('\u{00A0}')),
            'L' => Some(YamlDoubleQuotedEscape::Single('\u{2028}')),
            'P' => Some(YamlDoubleQuotedEscape::Single('\u{2029}')),
            'x' => Some(YamlDoubleQuotedEscape::Hex(YamlHexEscapeWidth::Two)),
            'u' => Some(YamlDoubleQuotedEscape::Hex(YamlHexEscapeWidth::Four)),
            'U' => Some(YamlDoubleQuotedEscape::Hex(YamlHexEscapeWidth::Eight)),
            _ => None,
        }
    }

    /// Classify one YAML 1.2 §5.7 (`c-ns-esc-char`) escape indicator inside a
    /// double-quoted scalar, failing closed (`None`) on unrecognized escapes.
    #[inline]
    #[must_use]
    const fn classify_yaml_double_quoted_escape(
        indicator: char,
    ) -> (out: Option<YamlDoubleQuotedEscape>)
        ensures
            out == spec_classify_yaml_double_quoted_escape(indicator),
    {
        match indicator {
            '0' => Some(YamlDoubleQuotedEscape::Single('\0')),
            'a' => Some(YamlDoubleQuotedEscape::Single('\x07')),
            'b' => Some(YamlDoubleQuotedEscape::Single('\x08')),
            't' | '\t' => Some(YamlDoubleQuotedEscape::Single('\t')),
            'n' => Some(YamlDoubleQuotedEscape::Single('\n')),
            'v' => Some(YamlDoubleQuotedEscape::Single('\x0B')),
            'f' => Some(YamlDoubleQuotedEscape::Single('\x0C')),
            'r' => Some(YamlDoubleQuotedEscape::Single('\r')),
            'e' => Some(YamlDoubleQuotedEscape::Single('\x1B')),
            ' ' => Some(YamlDoubleQuotedEscape::Single(' ')),
            '"' => Some(YamlDoubleQuotedEscape::Single('"')),
            '/' => Some(YamlDoubleQuotedEscape::Single('/')),
            '\\' => Some(YamlDoubleQuotedEscape::Single('\\')),
            'N' => Some(YamlDoubleQuotedEscape::Single('\u{0085}')),
            '_' => Some(YamlDoubleQuotedEscape::Single('\u{00A0}')),
            'L' => Some(YamlDoubleQuotedEscape::Single('\u{2028}')),
            'P' => Some(YamlDoubleQuotedEscape::Single('\u{2029}')),
            'x' => Some(YamlDoubleQuotedEscape::Hex(YamlHexEscapeWidth::Two)),
            'u' => Some(YamlDoubleQuotedEscape::Hex(YamlHexEscapeWidth::Four)),
            'U' => Some(YamlDoubleQuotedEscape::Hex(YamlHexEscapeWidth::Eight)),
            _ => None,
        }
    }

    /// Specification helper: decode one ASCII hexadecimal digit `ch` (`0-9`,
    /// `a-f`, `A-F`) to its numeric nibble (`0..=15`), or `None` otherwise.
    spec fn spec_yaml_hex_nibble(ch: char) -> Option<u32> {
        let cp = ch as u32;
        if 0x30 <= cp && cp <= 0x39 {
            Some((cp - 0x30) as u32)
        } else if 0x61 <= cp && cp <= 0x66 {
            Some((cp - 0x61 + 10) as u32)
        } else if 0x41 <= cp && cp <= 0x46 {
            Some((cp - 0x41 + 10) as u32)
        } else {
            None
        }
    }

    /// Decode one ASCII hexadecimal digit `ch` (`0-9`, `a-f`, `A-F`) to its
    /// numeric nibble (`0..=15`), failing closed (`None`) on any other scalar.
    #[inline]
    #[must_use]
    const fn yaml_hex_nibble(ch: char) -> (out: Option<u32>)
        ensures
            out == spec_yaml_hex_nibble(ch),
            out matches Some(n) ==> n < 16,
    {
        let cp = ch as u32;
        match cp {
            0x30..=0x39 => Some(cp - 0x30),
            0x61..=0x66 => Some(cp - 0x61 + 10),
            0x41..=0x46 => Some(cp - 0x41 + 10),
            _ => None,
        }
    }

    /// Proof that any valid two-digit `\xNN` hexadecimal escape decodes to a
    /// valid Unicode scalar value in `U+0000..=U+00FF` (never a surrogate or
    /// out-of-range codepoint).
    proof fn lemma_yaml_eight_bit_hex_always_valid_scalar(hi: char, lo: char)
        ensures
            match (spec_yaml_hex_nibble(hi), spec_yaml_hex_nibble(lo)) {
                (Some(h), Some(l)) => {
                    ((h << 4) | l) <= 0xFFu32 && vstd::utf8::is_scalar((h << 4) | l)
                }
                _ => true,
            },
    {
        if let (Some(h), Some(l)) = (spec_yaml_hex_nibble(hi), spec_yaml_hex_nibble(lo)) {
            assert(((h << 4) | l) <= 0xFFu32) by (bit_vector)
                requires
                    h < 16u32,
                    l < 16u32;
        }
    }

    /// Proof that every single-character YAML 1.2 escape partitions cleanly
    /// against [`spec_is_safe_unicode_scalar`]: control and line-separator
    /// escapes (`\0`, `\a`, `\b`, `\t`, `\<TAB>`, `\n`, `\v`, `\f`, `\r`, `\e`,
    /// `\N`, `\L`, `\P`) always decode to unsafe scalars rejected at every
    /// position (leading, interior, and trailing) by the parser's pre-trim
    /// [`is_safe_unicode_line`] admission check before single-line plan domain
    /// normalization (`TaskTitle`, `TaskBranch`, `TaskAssignee`,
    /// `TaskWorktreePath`), whereas `\ `, `\"`, `\/`, `\\`, and `\_` decode to
    /// safe scalars.
    proof fn lemma_yaml_single_escape_safety_partition(indicator: char)
        ensures
            spec_classify_yaml_double_quoted_escape(indicator)
                matches Some(YamlDoubleQuotedEscape::Single(decoded)) ==> (
                spec_is_safe_unicode_scalar(decoded as u32)
                    <==> matches!(indicator, ' ' | '"' | '/' | '\\' | '_')
            ),
    {
    }

    /// Proof that any decoded scalar containing an unsafe single-character YAML
    /// 1.2 escape at any position `idx` (leading, interior, or trailing) fails
    /// [`spec_chars_safe_unicode_line`] — and therefore fails the parser's
    /// pre-trim [`is_safe_unicode_line`] admission check before `trim_ascii()`
    /// runs inside single-line domain constructors.
    proof fn lemma_yaml_unsafe_escape_rejected_at_any_position(
        chars: Seq<char>,
        idx: int,
        indicator: char,
    )
        requires
            0 <= idx < chars.len(),
            spec_classify_yaml_double_quoted_escape(indicator)
                == Some(YamlDoubleQuotedEscape::Single(chars[idx])),
            !matches!(indicator, ' ' | '"' | '/' | '\\' | '_'),
        ensures
            !spec_chars_safe_unicode_line(chars),
    {
        lemma_yaml_single_escape_safety_partition(indicator);
        assert(!spec_is_safe_unicode_scalar(chars[idx] as u32));
    }

    /// Proof that for any 8-bit `\xNN` codepoint (`cp <= 0xFF`),
    /// [`spec_is_safe_unicode_scalar`] rejects every C0 control (`0x00..=0x1F`),
    /// DEL (`0x7F`), and C1 control (`0x80..=0x9F`, including `U+0085`),
    /// accepting strictly printable ASCII (`0x20..=0x7E`) and Latin-1
    /// non-control scalars (`0xA0..=0xFF`).
    proof fn lemma_yaml_eight_bit_hex_control_rejection(cp: u32)
        requires
            cp <= 0xFF,
        ensures
            spec_is_safe_unicode_scalar(cp)
                <==> ((0x20 <= cp && cp <= 0x7E) || (0xA0 <= cp && cp <= 0xFF)),
    {
    }

    /// Proof that [`spec_classify_yaml_double_quoted_escape`] accepts strictly
    /// the 21 YAML 1.2 §5.7 (`c-ns-esc-char`) escape indicators and fails
    /// closed (`None`) on every other Unicode scalar.
    proof fn lemma_yaml_double_quoted_escape_domain(indicator: char)
        ensures
            spec_classify_yaml_double_quoted_escape(indicator).is_some()
                <==> matches!(
                    indicator,
                    '0'
                        | 'a'
                        | 'b'
                        | 't'
                        | '\t'
                        | 'n'
                        | 'v'
                        | 'f'
                        | 'r'
                        | 'e'
                        | ' '
                        | '"'
                        | '/'
                        | '\\'
                        | 'N'
                        | '_'
                        | 'L'
                        | 'P'
                        | 'x'
                        | 'u'
                        | 'U'
                ),
    {
    }

    /// Maximum UTF-8 byte length permitted in a `dag-chart` `gh_pull_request`
    /// reference (`owner/repository#number`).
    const MAX_GH_PULL_REQUEST_BYTES: usize = 256;

    /// Specification predicate: `true` when `b` is an ASCII byte permitted in a
    /// GitHub owner or repository slug (`[A-Za-z0-9._-]`).
    spec fn spec_is_gh_slug_byte(b: u8) -> bool {
        (b'a' <= b && b <= b'z')
            || (b'A' <= b && b <= b'Z')
            || (b'0' <= b && b <= b'9')
            || b == b'-'
            || b == b'.'
            || b == b'_'
    }

    /// Specification predicate: `true` when `bytes[lo..hi]` is a valid non-empty
    /// GitHub owner or repository slug (not `"."` or `".."`, every byte in
    /// `[A-Za-z0-9._-]`).
    spec fn spec_is_gh_slug(bytes: Seq<u8>, lo: int, hi: int) -> bool {
        0 <= lo
            && lo < hi
            && hi <= bytes.len()
            && !(hi - lo == 1 && bytes[lo] == b'.')
            && !(hi - lo == 2 && bytes[lo] == b'.' && bytes[lo + 1] == b'.')
            && forall|i: int| lo <= i < hi ==> spec_is_gh_slug_byte(#[trigger] bytes[i])
    }

    /// Specification predicate: `true` when `bytes[lo..hi]` is a positive decimal
    /// ASCII pull-request number (non-empty ASCII digits with at least one
    /// non-zero digit).
    spec fn spec_is_positive_ascii_digits(bytes: Seq<u8>, lo: int, hi: int) -> bool {
        0 <= lo
            && lo < hi
            && hi <= bytes.len()
            && (forall|i: int| lo <= i < hi ==> (b'0' <= #[trigger] bytes[i] && bytes[i] <= b'9'))
            && (exists|i: int| lo <= i < hi && #[trigger] bytes[i] != b'0')
    }

    /// Specification predicate: `true` when `bytes` splits cleanly at `(slash, hash)`
    /// into `owner/repository#number`.
    spec fn spec_valid_gh_pull_request_at(
        bytes: Seq<u8>,
        slash: int,
        hash: int,
    ) -> bool {
        0 < slash
            && slash + 1 < hash
            && hash + 1 < bytes.len()
            && bytes[slash] == b'/'
            && bytes[hash] == b'#'
            && spec_is_gh_slug(bytes, 0, slash)
            && spec_is_gh_slug(bytes, slash + 1, hash)
            && spec_is_positive_ascii_digits(bytes, hash + 1, bytes.len() as int)
    }

    /// Specification predicate: `true` when `bytes` is a bounded (`<= 256` bytes)
    /// `owner/repository#number` GitHub pull-request reference matching `dag-chart`.
    spec fn spec_valid_gh_pull_request(bytes: Seq<u8>) -> bool {
        bytes.len() <= MAX_GH_PULL_REQUEST_BYTES
            && exists|slash: int, hash: int|
                #[trigger] spec_valid_gh_pull_request_at(bytes, slash, hash)
    }

    /// Executable byte predicate matching [`spec_is_gh_slug_byte`].
    #[inline]
    const fn is_gh_slug_byte(b: u8) -> (out: bool)
        ensures
            out == spec_is_gh_slug_byte(b),
    {
        (b'a' <= b && b <= b'z')
            || (b'A' <= b && b <= b'Z')
            || (b'0' <= b && b <= b'9')
            || b == b'-'
            || b == b'.'
            || b == b'_'
    }

    /// Validate that `bytes[lo..hi]` (already proven to contain only slug bytes)
    /// is non-empty and neither `"."` nor `".."`.
    #[inline]
    fn is_valid_gh_slug_slice(bytes: &[u8], lo: usize, hi: usize) -> (out: bool)
        requires
            lo <= hi <= bytes@.len(),
            forall|i: int| lo <= i < hi ==> spec_is_gh_slug_byte(#[trigger] bytes@[i]),
        ensures
            out == spec_is_gh_slug(bytes@, lo as int, hi as int),
    {
        let len = hi - lo;
        if len == 0 {
            return false;
        }
        if len == 1 && bytes[lo] == b'.' {
            return false;
        }
        if len == 2 && bytes[lo] == b'.' && bytes[lo + 1] == b'.' {
            return false;
        }
        true
    }

    /// Validate a bounded (`<= 256` bytes) `dag-chart` `gh_pull_request` byte
    /// slice matching `owner/repository#number` with a positive decimal number.
    #[must_use]
    #[expect(
        clippy::too_many_lines,
        reason = "Verus proof blocks establishing exact biconditional equivalence expand the line span"
    )]
    #[expect(
        clippy::manual_range_contains,
        reason = "Verus exec proof uses direct byte range comparisons instead of RangeInclusive::contains"
    )]
    fn is_valid_gh_pull_request_bytes(bytes: &[u8]) -> (out: bool)
        ensures
            out == spec_valid_gh_pull_request(bytes@),
    {
        if bytes.len() > MAX_GH_PULL_REQUEST_BYTES {
            return false;
        }

        let mut slash: usize = 0;
        while slash < bytes.len() && is_gh_slug_byte(bytes[slash])
            invariant
                slash <= bytes@.len(),
                forall|i: int| 0 <= i < slash ==> spec_is_gh_slug_byte(#[trigger] bytes@[i]),
            decreases bytes@.len() - slash,
        {
            slash += 1;
        }

        if slash == bytes.len() || bytes[slash] != b'/' {
            proof {
                assert forall|s: int, h: int|
                    !#[trigger] spec_valid_gh_pull_request_at(bytes@, s, h) by {
                    if spec_valid_gh_pull_request_at(bytes@, s, h) {
                        if s < slash as int {
                            assert(spec_is_gh_slug_byte(bytes@[s]));
                        } else if s > slash as int {
                            assert(spec_is_gh_slug_byte(bytes@[slash as int]));
                        }
                    }
                };
            }
            return false;
        }

        if !is_valid_gh_slug_slice(bytes, 0, slash) {
            proof {
                assert forall|s: int, h: int|
                    !#[trigger] spec_valid_gh_pull_request_at(bytes@, s, h) by {
                    if spec_valid_gh_pull_request_at(bytes@, s, h) {
                        if s < slash as int {
                            assert(spec_is_gh_slug_byte(bytes@[s]));
                        } else if s > slash as int {
                            assert(spec_is_gh_slug_byte(bytes@[slash as int]));
                        }
                    }
                };
            }
            return false;
        }

        let mut hash: usize = slash + 1;
        while hash < bytes.len() && is_gh_slug_byte(bytes[hash])
            invariant
                slash < bytes@.len(),
                slash + 1 <= hash <= bytes@.len(),
                bytes@[slash as int] == b'/',
                spec_is_gh_slug(bytes@, 0, slash as int),
                forall|i: int| (slash + 1) <= i < hash ==> spec_is_gh_slug_byte(#[trigger] bytes@[i]),
            decreases bytes@.len() - hash,
        {
            hash += 1;
        }

        if hash == bytes.len() || bytes[hash] != b'#' {
            proof {
                assert forall|s: int, h: int|
                    !#[trigger] spec_valid_gh_pull_request_at(bytes@, s, h) by {
                    if spec_valid_gh_pull_request_at(bytes@, s, h) {
                        if s < slash as int {
                            assert(spec_is_gh_slug_byte(bytes@[s]));
                        } else if s > slash as int {
                            assert(spec_is_gh_slug_byte(bytes@[slash as int]));
                        } else if h < hash as int {
                            assert(spec_is_gh_slug_byte(bytes@[h]));
                        } else if h > hash as int {
                            assert(spec_is_gh_slug_byte(bytes@[hash as int]));
                        }
                    }
                };
            }
            return false;
        }

        if !is_valid_gh_slug_slice(bytes, slash + 1, hash) {
            proof {
                assert forall|s: int, h: int|
                    !#[trigger] spec_valid_gh_pull_request_at(bytes@, s, h) by {
                    if spec_valid_gh_pull_request_at(bytes@, s, h) {
                        if s < slash as int {
                            assert(spec_is_gh_slug_byte(bytes@[s]));
                        } else if s > slash as int {
                            assert(spec_is_gh_slug_byte(bytes@[slash as int]));
                        } else if h < hash as int {
                            assert(spec_is_gh_slug_byte(bytes@[h]));
                        } else if h > hash as int {
                            assert(spec_is_gh_slug_byte(bytes@[hash as int]));
                        }
                    }
                };
            }
            return false;
        }

        let mut k: usize = hash + 1;
        let mut has_nonzero = false;
        while k < bytes.len()
            invariant
                slash < hash < bytes@.len(),
                hash + 1 <= k <= bytes@.len(),
                bytes@[slash as int] == b'/',
                bytes@[hash as int] == b'#',
                spec_is_gh_slug(bytes@, 0, slash as int),
                spec_is_gh_slug(bytes@, slash as int + 1, hash as int),
                forall|i: int| (hash + 1) <= i < k ==> (b'0' <= #[trigger] bytes@[i] && bytes@[i] <= b'9'),
                has_nonzero <==> (exists|i: int| (hash + 1) <= i < k && #[trigger] bytes@[i] != b'0'),
            decreases bytes@.len() - k,
        {
            let b = bytes[k];
            if b < b'0' || b > b'9' {
                proof {
                    assert forall|s: int, h: int|
                        !#[trigger] spec_valid_gh_pull_request_at(bytes@, s, h) by {
                        if spec_valid_gh_pull_request_at(bytes@, s, h) {
                            if s < slash as int {
                                assert(spec_is_gh_slug_byte(bytes@[s]));
                            } else if s > slash as int {
                                assert(spec_is_gh_slug_byte(bytes@[slash as int]));
                            } else if h < hash as int {
                                assert(spec_is_gh_slug_byte(bytes@[h]));
                            } else if h > hash as int {
                                assert(spec_is_gh_slug_byte(bytes@[hash as int]));
                            } else {
                                assert(b'0' <= bytes@[k as int] && bytes@[k as int] <= b'9');
                            }
                        }
                    };
                }
                return false;
            }
            if b != b'0' {
                has_nonzero = true;
            }
            k += 1;
        }

        if !has_nonzero {
            proof {
                assert forall|s: int, h: int|
                    !#[trigger] spec_valid_gh_pull_request_at(bytes@, s, h) by {
                    if spec_valid_gh_pull_request_at(bytes@, s, h) {
                        if s < slash as int {
                            assert(spec_is_gh_slug_byte(bytes@[s]));
                        } else if s > slash as int {
                            assert(spec_is_gh_slug_byte(bytes@[slash as int]));
                        } else if h < hash as int {
                            assert(spec_is_gh_slug_byte(bytes@[h]));
                        } else if h > hash as int {
                            assert(spec_is_gh_slug_byte(bytes@[hash as int]));
                        } else {
                            let nz = choose|i: int|
                                (hash + 1) <= i < bytes@.len() && #[trigger] bytes@[i] != b'0';
                            assert((hash + 1) <= nz < k && bytes@[nz] != b'0');
                        }
                    }
                };
            }
            return false;
        }

        proof {
            assert(spec_valid_gh_pull_request_at(bytes@, slash as int, hash as int));
        }
        true
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct YamlLine<'a> {
    text: &'a str,
    termination: LineTermination,
}

fn split_yaml_lines(raw: &str) -> Result<Vec<YamlLine<'_>>, PlanParseError> {
    let mut lines = Vec::new();
    let bytes = raw.as_bytes();
    let mut start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'\n' => {
                lines.push(YamlLine {
                    text: &raw[start..i],
                    termination: LineTermination::LineBreak,
                });
                i += 1;
                start = i;
            }
            b'\r' => {
                lines.push(YamlLine {
                    text: &raw[start..i],
                    termination: LineTermination::LineBreak,
                });
                if bytes.get(i + 1) == Some(&b'\n') {
                    i += 2;
                } else {
                    i += 1;
                }
                start = i;
            }
            0x00..=0x08 | 0x0B | 0x0C | 0x0E..=0x1F | 0x7F => {
                return Err(PlanParseError::YamlSyntax {
                    line: lines.len() + 1,
                    detail: alloc::format!(
                        "raw control character U+{:04X} is not permitted in YAML",
                        bytes[i]
                    ),
                });
            }
            0xC2 if bytes.get(i + 1) == Some(&0x85) => {
                return Err(PlanParseError::YamlSyntax {
                    line: lines.len() + 1,
                    detail: "raw Unicode line separator U+0085 is not permitted in YAML".to_owned(),
                });
            }
            0xC2 if matches!(bytes.get(i + 1), Some(0x80..=0x9F)) => {
                return Err(PlanParseError::YamlSyntax {
                    line: lines.len() + 1,
                    detail: alloc::format!(
                        "raw control character U+{:04X} is not permitted in YAML",
                        bytes[i + 1]
                    ),
                });
            }
            0xE2 if bytes.get(i + 1) == Some(&0x80)
                && matches!(bytes.get(i + 2), Some(0xA8 | 0xA9)) =>
            {
                let code = if bytes[i + 2] == 0xA8 { "U+2028" } else { "U+2029" };
                return Err(PlanParseError::YamlSyntax {
                    line: lines.len() + 1,
                    detail: alloc::format!(
                        "raw Unicode line separator {code} is not permitted in YAML"
                    ),
                });
            }
            _ => {
                i += 1;
            }
        }
    }
    if start < bytes.len() {
        lines.push(YamlLine { text: &raw[start..], termination: LineTermination::EndOfInput });
    }
    Ok(lines)
}

enum TopLevelKeyClass {
    Tasks,
    Unsupported(&'static str),
    Unknown,
}

fn classify_top_level_key(key: &str) -> TopLevelKeyClass {
    match key {
        "tasks" => TopLevelKeyClass::Tasks,
        "baseline" => TopLevelKeyClass::Unsupported("baseline"),
        "baseline_links" => TopLevelKeyClass::Unsupported("baseline_links"),
        "conditional_scenarios" => TopLevelKeyClass::Unsupported("conditional_scenarios"),
        "evidence_policy" => TopLevelKeyClass::Unsupported("evidence_policy"),
        "instructions" => TopLevelKeyClass::Unsupported("instructions"),
        "open_dependency_questions" => TopLevelKeyClass::Unsupported("open_dependency_questions"),
        "presentation_links" => TopLevelKeyClass::Unsupported("presentation_links"),
        "pull_requests" => TopLevelKeyClass::Unsupported("pull_requests"),
        "resolved_dependency_questions" => {
            TopLevelKeyClass::Unsupported("resolved_dependency_questions")
        }
        "scope" => TopLevelKeyClass::Unsupported("scope"),
        "status" => TopLevelKeyClass::Unsupported("status"),
        "status_vocabulary" => TopLevelKeyClass::Unsupported("status_vocabulary"),
        "title" => TopLevelKeyClass::Unsupported("title"),
        "working_rules" => TopLevelKeyClass::Unsupported("working_rules"),
        _ => TopLevelKeyClass::Unknown,
    }
}

fn reject_extra_top_level_key(line: usize, key: &str) -> PlanParseError {
    match classify_top_level_key(key) {
        TopLevelKeyClass::Tasks => {
            PlanParseError::DuplicateTopLevelKey { line, key: key.to_owned() }
        }
        TopLevelKeyClass::Unsupported(known) => {
            PlanParseError::UnsupportedTopLevelKey { line, key: known }
        }
        TopLevelKeyClass::Unknown => {
            PlanParseError::UnknownTopLevelKey { line, key: key.to_owned() }
        }
    }
}

fn parse_plan_yaml_str(raw: &str) -> Result<TaskGraph, PlanParseError> {
    let raw = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    let lines = split_yaml_lines(raw)?;
    let mut cursor = LineCursor { lines, pos: 0 };

    cursor.skip_ignorable();
    if let Some((line_no, text)) = cursor.peek()
        && is_doc_marker(text, "---")
    {
        let _ = line_no;
        cursor.advance();
        cursor.skip_ignorable();
    }

    let Some((line_no, first_line)) = cursor.peek() else {
        return Err(PlanParseError::MissingTasksSection);
    };

    let top_indent = leading_spaces(first_line, line_no)?;
    if top_indent != 0 {
        return Err(PlanParseError::YamlSyntax {
            line: line_no,
            detail: "top-level key must start at column 0".to_owned(),
        });
    }

    let (top_key, top_rest) = split_key_value(first_line, line_no)?;
    match classify_top_level_key(top_key) {
        TopLevelKeyClass::Tasks => {}
        TopLevelKeyClass::Unsupported(key) => {
            return Err(PlanParseError::UnsupportedTopLevelKey { line: line_no, key });
        }
        TopLevelKeyClass::Unknown => {
            return Err(PlanParseError::UnknownTopLevelKey {
                line: line_no,
                key: top_key.to_owned(),
            });
        }
    }
    cursor.advance();

    let tasks = parse_tasks_body(&mut cursor, line_no, top_rest)?;

    cursor.skip_ignorable();
    if let Some((end_line, text)) = cursor.peek() {
        if is_doc_marker(text, "...") {
            cursor.advance();
            cursor.skip_ignorable();
        } else {
            let _ = end_line;
        }
    }

    if let Some((extra_line, extra_text)) = cursor.peek() {
        let indent = leading_spaces(extra_text, extra_line)?;
        if indent == 0 {
            let (key, _) = split_key_value(extra_text, extra_line)?;
            return Err(reject_extra_top_level_key(extra_line, key));
        }
        return Err(PlanParseError::YamlSyntax {
            line: extra_line,
            detail: "unexpected trailing indented content".to_owned(),
        });
    }

    Ok(TaskGraph::try_new(tasks)?)
}

struct LineCursor<'a> {
    lines: Vec<YamlLine<'a>>,
    pos: usize,
}

impl<'a> LineCursor<'a> {
    fn peek_line(&self) -> Option<(usize, YamlLine<'a>)> {
        self.lines.get(self.pos).map(|&line| (self.pos + 1, line))
    }

    fn peek(&self) -> Option<(usize, &'a str)> {
        self.peek_line().map(|(line_no, line)| (line_no, line.text))
    }

    fn advance(&mut self) {
        self.pos = self.pos.saturating_add(1).min(self.lines.len());
    }

    fn skip_ignorable(&mut self) {
        while let Some((_, line)) = self.peek() {
            let trimmed = trim_yaml_ws(line);
            if trimmed.is_empty() || trimmed.starts_with('#') {
                self.advance();
            } else {
                break;
            }
        }
    }
}

fn leading_spaces(line: &str, line_no: usize) -> Result<usize, PlanParseError> {
    let mut count = 0usize;
    for b in line.bytes() {
        if b == b' ' {
            count += 1;
        } else if b == b'\t' {
            return Err(PlanParseError::YamlSyntax {
                line: line_no,
                detail: "tab indentation is not permitted in YAML".to_owned(),
            });
        } else {
            break;
        }
    }
    Ok(count)
}

fn strip_seq_dash(content: &str) -> Option<&str> {
    let rest = content.strip_prefix('-')?;
    if rest.is_empty() || rest.as_bytes().first().is_some_and(|&b| is_yaml_ws_byte(b)) {
        Some(rest)
    } else {
        None
    }
}

fn inline_mapping_after_dash(
    after_dash: &str,
    seq_indent: usize,
    line_no: usize,
) -> Result<Option<(usize, &str)>, PlanParseError> {
    let first_inline = trim_yaml_ws_start(after_dash);
    if first_inline.is_empty() || first_inline.starts_with('#') {
        return Ok(None);
    }
    let spaces_after_dash = leading_spaces(after_dash, line_no)?;
    Ok(Some((seq_indent + 1 + spaces_after_dash, &after_dash[spaces_after_dash..])))
}

fn split_key_value(content: &str, line_no: usize) -> Result<(&str, &str), PlanParseError> {
    let Some(colon_idx) = content.find(':') else {
        return Err(PlanParseError::YamlSyntax {
            line: line_no,
            detail: "expected `key: value` mapping entry".to_owned(),
        });
    };
    let key = trim_yaml_ws(&content[..colon_idx]);
    if key.is_empty() {
        return Err(PlanParseError::YamlSyntax {
            line: line_no,
            detail: "mapping key must not be empty".to_owned(),
        });
    }
    let after_colon = &content[colon_idx + 1..];
    if !after_colon.is_empty() && !after_colon.starts_with(' ') && !after_colon.starts_with('\t') {
        return Err(PlanParseError::YamlSyntax {
            line: line_no,
            detail: "expected whitespace after `:`".to_owned(),
        });
    }
    Ok((key, trim_yaml_ws_start(after_colon)))
}

fn parse_tasks_body(
    cursor: &mut LineCursor<'_>,
    tasks_line: usize,
    top_rest: &str,
) -> Result<Vec<PlanTask>, PlanParseError> {
    let inline = strip_inline_comment(top_rest);
    if inline == "[]" {
        return Ok(Vec::new());
    }
    if !inline.is_empty() {
        return Err(PlanParseError::YamlSyntax {
            line: tasks_line,
            detail: "expected block sequence or `[]` under `tasks:`".to_owned(),
        });
    }

    cursor.skip_ignorable();
    let Some((first_item_line, first_item_text)) = cursor.peek() else {
        return Ok(Vec::new());
    };
    if is_doc_marker(first_item_text, "...") {
        return Ok(Vec::new());
    }

    let list_indent = leading_spaces(first_item_text, first_item_line)?;
    let trimmed = &first_item_text[list_indent..];
    if strip_seq_dash(trimmed).is_none() {
        if list_indent == 0 && trimmed.contains(':') {
            let (key, _) = split_key_value(trimmed, first_item_line)?;
            return Err(reject_extra_top_level_key(first_item_line, key));
        }
        return Err(PlanParseError::YamlSyntax {
            line: first_item_line,
            detail: "expected `- ` task item under `tasks:`".to_owned(),
        });
    }

    let mut tasks = Vec::new();
    while let Some((line_no, line_text)) = cursor.peek() {
        if is_doc_marker(line_text, "...") {
            break;
        }
        // Tab indentation on this line was already rejected on the first item
        // above or by `parse_single_task` before returning to this loop.
        let indent = line_text.bytes().take_while(|&b| b == b' ').count();
        let content = &line_text[indent..];
        if indent != list_indent {
            break;
        }
        let Some(after_dash) = strip_seq_dash(content) else {
            break;
        };

        if tasks.len() >= MAX_PLAN_TASKS {
            return Err(PlanParseError::InvalidGraph(TaskGraphError::TooManyTasks {
                count: tasks.len() + 1,
                max: MAX_PLAN_TASKS,
            }));
        }

        cursor.advance();
        tasks.push(parse_single_task(cursor, line_no, after_dash, list_indent)?);
        cursor.skip_ignorable();
    }

    Ok(tasks)
}

#[derive(Default)]
struct RawTaskBuilder {
    id: Option<TaskId>,
    title: Option<TaskTitle>,
    description: Option<TaskDescription>,
    status: Option<TaskStatus>,
    depends_on: Vec<TaskId>,
    git_branch: Option<TaskBranch>,
    git_worktree_path: Option<TaskWorktreePath>,
    assignee: Option<TaskAssignee>,
}

fn parse_single_task(
    cursor: &mut LineCursor<'_>,
    start_line: usize,
    after_dash: &str,
    list_indent: usize,
) -> Result<PlanTask, PlanParseError> {
    let mut builder = RawTaskBuilder::default();
    let mut seen_fields: BTreeSet<SupportedTaskField> = BTreeSet::new();
    let mut field_indent: Option<usize> = None;

    if let Some((inline_field_indent, first_inline)) =
        inline_mapping_after_dash(after_dash, list_indent, start_line)?
    {
        field_indent = Some(inline_field_indent);
        parse_task_field(
            cursor,
            start_line,
            first_inline,
            inline_field_indent,
            &mut builder,
            &mut seen_fields,
        )?;
    }

    loop {
        cursor.skip_ignorable();
        let Some((line_no, line_text)) = cursor.peek() else {
            break;
        };
        if is_doc_marker(line_text, "...") {
            break;
        }
        let indent = leading_spaces(line_text, line_no)?;
        let content = &line_text[indent..];
        if indent <= list_indent {
            break;
        }
        let expected_indent = if let Some(fi) = field_indent {
            fi
        } else {
            field_indent = Some(indent);
            indent
        };
        if indent != expected_indent {
            return Err(PlanParseError::YamlSyntax {
                line: line_no,
                detail: "inconsistent indentation inside task mapping".to_owned(),
            });
        }
        cursor.advance();
        parse_task_field(
            cursor,
            line_no,
            content,
            expected_indent,
            &mut builder,
            &mut seen_fields,
        )?;
    }

    let id =
        builder.id.ok_or(PlanParseError::MissingRequiredField { line: start_line, field: "id" })?;
    let title = builder
        .title
        .ok_or(PlanParseError::MissingRequiredField { line: start_line, field: "title" })?;
    let status = builder
        .status
        .ok_or(PlanParseError::MissingRequiredField { line: start_line, field: "status" })?;

    let mut task = PlanTask::new(id, title, status).with_depends_on(builder.depends_on);
    if let Some(desc) = builder.description {
        task = task.with_description(desc);
    }
    if let Some(branch) = builder.git_branch {
        task = task.with_git_branch(branch);
    }
    if let Some(wt) = builder.git_worktree_path {
        task = task.with_git_worktree_path(wt);
    }
    if let Some(assignee) = builder.assignee {
        task = task.with_assignee(assignee);
    }
    Ok(task)
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum OptionalScalarField {
    Description,
    GitBranch,
    GitWorktreePath,
    Assignee,
    Error,
    Evidence,
    EvidenceWaived,
    QualificationEvidence,
    GhPullRequest,
    GitBaseRevision,
    GitHeadRevision,
}

impl OptionalScalarField {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Description => "description",
            Self::GitBranch => "git_branch",
            Self::GitWorktreePath => "git_worktree_path",
            Self::Assignee => "assignee",
            Self::Error => "error",
            Self::Evidence => "evidence",
            Self::EvidenceWaived => "evidence_waived",
            Self::QualificationEvidence => "qualification_evidence",
            Self::GhPullRequest => "gh_pull_request",
            Self::GitBaseRevision => "git_base_revision",
            Self::GitHeadRevision => "git_head_revision",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum SupportedTaskField {
    Id,
    Title,
    Status,
    DependsOn,
    Decision,
    GitPrerequisites,
    OptionalScalar(OptionalScalarField),
}

impl SupportedTaskField {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Id => "id",
            Self::Title => "title",
            Self::Status => "status",
            Self::DependsOn => "depends_on",
            Self::Decision => "decision",
            Self::GitPrerequisites => "git_prerequisites",
            Self::OptionalScalar(opt) => opt.as_str(),
        }
    }
}

enum TaskKeyClass {
    Supported(SupportedTaskField),
    Unsupported(&'static str),
    Unknown,
}

fn classify_task_key(key: &str) -> TaskKeyClass {
    match key {
        "id" => TaskKeyClass::Supported(SupportedTaskField::Id),
        "title" => TaskKeyClass::Supported(SupportedTaskField::Title),
        "description" => TaskKeyClass::Supported(SupportedTaskField::OptionalScalar(
            OptionalScalarField::Description,
        )),
        "status" => TaskKeyClass::Supported(SupportedTaskField::Status),
        "depends_on" => TaskKeyClass::Supported(SupportedTaskField::DependsOn),
        "git_branch" => TaskKeyClass::Supported(SupportedTaskField::OptionalScalar(
            OptionalScalarField::GitBranch,
        )),
        "git_worktree_path" => TaskKeyClass::Supported(SupportedTaskField::OptionalScalar(
            OptionalScalarField::GitWorktreePath,
        )),
        "assignee" => TaskKeyClass::Supported(SupportedTaskField::OptionalScalar(
            OptionalScalarField::Assignee,
        )),
        "decision" => TaskKeyClass::Supported(SupportedTaskField::Decision),
        "error" => {
            TaskKeyClass::Supported(SupportedTaskField::OptionalScalar(OptionalScalarField::Error))
        }
        "evidence" => TaskKeyClass::Supported(SupportedTaskField::OptionalScalar(
            OptionalScalarField::Evidence,
        )),
        "evidence_waived" => TaskKeyClass::Supported(SupportedTaskField::OptionalScalar(
            OptionalScalarField::EvidenceWaived,
        )),
        "qualification_evidence" => TaskKeyClass::Supported(SupportedTaskField::OptionalScalar(
            OptionalScalarField::QualificationEvidence,
        )),
        "gh_pull_request" => TaskKeyClass::Supported(SupportedTaskField::OptionalScalar(
            OptionalScalarField::GhPullRequest,
        )),
        "git_base_revision" => TaskKeyClass::Supported(SupportedTaskField::OptionalScalar(
            OptionalScalarField::GitBaseRevision,
        )),
        "git_head_revision" => TaskKeyClass::Supported(SupportedTaskField::OptionalScalar(
            OptionalScalarField::GitHeadRevision,
        )),
        "git_prerequisites" => TaskKeyClass::Supported(SupportedTaskField::GitPrerequisites),
        "baseline_gates" => TaskKeyClass::Unsupported("baseline_gates"),
        "edge_decision" => TaskKeyClass::Unsupported("edge_decision"),
        "functional_checkpoint" => TaskKeyClass::Unsupported("functional_checkpoint"),
        "provisional_prerequisite" => TaskKeyClass::Unsupported("provisional_prerequisite"),
        _ => TaskKeyClass::Unknown,
    }
}

fn ensure_safe_single_line_yaml_scalar(
    value: &str,
    line_no: usize,
    field: &'static str,
) -> Result<(), PlanParseError> {
    if !is_safe_unicode_line(value) {
        return Err(PlanParseError::InvalidFieldValue {
            line: line_no,
            field,
            detail: SafeUnicodeLineError::UnsafeCharacter.to_string(),
        });
    }
    Ok(())
}

fn parse_optional_scalar_field(
    cursor: &mut LineCursor<'_>,
    line_no: usize,
    raw_val: &str,
    field_indent: usize,
    field: OptionalScalarField,
    builder: &mut RawTaskBuilder,
) -> Result<(), PlanParseError> {
    let ParsedScalar::String(val) = parse_scalar(cursor, line_no, raw_val, field_indent)? else {
        return Ok(());
    };
    let field_name = field.as_str();
    let map_err = |err: alloc::string::String| PlanParseError::InvalidFieldValue {
        line: line_no,
        field: field_name,
        detail: err,
    };
    match field {
        OptionalScalarField::Description => {
            builder.description =
                Some(TaskDescription::try_new(val).map_err(|e| map_err(e.to_string()))?);
        }
        OptionalScalarField::GitBranch => {
            ensure_safe_single_line_yaml_scalar(&val, line_no, field_name)?;
            builder.git_branch =
                Some(TaskBranch::try_new(val).map_err(|e| map_err(e.to_string()))?);
        }
        OptionalScalarField::GitWorktreePath => {
            ensure_safe_single_line_yaml_scalar(&val, line_no, field_name)?;
            builder.git_worktree_path =
                Some(TaskWorktreePath::try_new(val).map_err(|e| map_err(e.to_string()))?);
        }
        OptionalScalarField::Assignee => {
            ensure_safe_single_line_yaml_scalar(&val, line_no, field_name)?;
            builder.assignee =
                Some(TaskAssignee::try_new(val).map_err(|e| map_err(e.to_string()))?);
        }
        OptionalScalarField::Error
        | OptionalScalarField::Evidence
        | OptionalScalarField::EvidenceWaived
        | OptionalScalarField::QualificationEvidence => {
            let _validated = TaskDescription::try_new(val).map_err(|e| map_err(e.to_string()))?;
        }
        OptionalScalarField::GhPullRequest => {
            validate_gh_pull_request(&val, line_no, field_name)?;
        }
        OptionalScalarField::GitBaseRevision | OptionalScalarField::GitHeadRevision => {
            validate_git_object_id(&val, line_no, field_name)?;
        }
    }
    Ok(())
}

fn parse_task_field(
    cursor: &mut LineCursor<'_>,
    line_no: usize,
    content: &str,
    field_indent: usize,
    builder: &mut RawTaskBuilder,
    seen_fields: &mut BTreeSet<SupportedTaskField>,
) -> Result<(), PlanParseError> {
    let (raw_key, raw_val) = split_key_value(content, line_no)?;
    let field = match classify_task_key(raw_key) {
        TaskKeyClass::Supported(field) => field,
        TaskKeyClass::Unsupported(field) => {
            return Err(PlanParseError::UnsupportedTaskField { line: line_no, field });
        }
        TaskKeyClass::Unknown => {
            return Err(PlanParseError::UnknownTaskField {
                line: line_no,
                field: raw_key.to_owned(),
            });
        }
    };
    if !seen_fields.insert(field) {
        return Err(PlanParseError::DuplicateField {
            line: line_no,
            field: field.as_str().to_owned(),
        });
    }

    match field {
        SupportedTaskField::Id => {
            let val = parse_required_scalar(cursor, line_no, raw_val, field_indent, "id")?;
            builder.id =
                Some(TaskId::try_new(val).map_err(|err| PlanParseError::InvalidFieldValue {
                    line: line_no,
                    field: "id",
                    detail: err.to_string(),
                })?);
        }
        SupportedTaskField::Title => {
            let val = parse_required_scalar(cursor, line_no, raw_val, field_indent, "title")?;
            ensure_safe_single_line_yaml_scalar(&val, line_no, "title")?;
            builder.title =
                Some(TaskTitle::try_new(val).map_err(|err| PlanParseError::InvalidFieldValue {
                    line: line_no,
                    field: "title",
                    detail: err.to_string(),
                })?);
        }
        SupportedTaskField::Status => {
            let val = parse_required_scalar(cursor, line_no, raw_val, field_indent, "status")?;
            builder.status = Some(TaskStatus::from_str(&val).map_err(|err| {
                PlanParseError::InvalidFieldValue {
                    line: line_no,
                    field: "status",
                    detail: err.to_string(),
                }
            })?);
        }
        SupportedTaskField::DependsOn => {
            parse_depends_on_field(cursor, line_no, raw_val, field_indent, builder)?;
        }
        SupportedTaskField::Decision => {
            parse_decision(cursor, line_no, raw_val, field_indent)?;
        }
        SupportedTaskField::GitPrerequisites => {
            parse_git_prerequisites(cursor, line_no, raw_val, field_indent)?;
        }
        SupportedTaskField::OptionalScalar(opt) => {
            parse_optional_scalar_field(cursor, line_no, raw_val, field_indent, opt, builder)?;
        }
    }

    Ok(())
}

fn check_depends_on_cap(current_len: usize, line_no: usize) -> Result<(), PlanParseError> {
    if current_len >= MAX_DEPENDS_PER_TASK {
        return Err(PlanParseError::InvalidFieldValue {
            line: line_no,
            field: "depends_on",
            detail: alloc::format!(
                "declared more than maximum {MAX_DEPENDS_PER_TASK} dependencies"
            ),
        });
    }
    Ok(())
}

fn push_depends_on_item(
    raw_item: String,
    line_no: usize,
    out: &mut Vec<TaskId>,
) -> Result<(), PlanParseError> {
    let dep_id = TaskId::try_new(raw_item).map_err(|err| PlanParseError::InvalidFieldValue {
        line: line_no,
        field: "depends_on",
        detail: err.to_string(),
    })?;
    out.push(dep_id);
    Ok(())
}

fn parse_depends_on_field(
    cursor: &mut LineCursor<'_>,
    line_no: usize,
    raw_val: &str,
    field_indent: usize,
    builder: &mut RawTaskBuilder,
) -> Result<(), PlanParseError> {
    let start_trimmed = trim_yaml_ws_start(raw_val);
    if start_trimmed.starts_with('[') {
        return parse_flow_depends_sequence(
            cursor,
            line_no,
            start_trimmed,
            field_indent,
            &mut builder.depends_on,
        );
    }
    let inline = strip_inline_comment(raw_val);
    if !inline.is_empty() {
        return Err(PlanParseError::YamlSyntax {
            line: line_no,
            detail: "expected inline `[...]` sequence or block sequence".to_owned(),
        });
    }

    let mut seq_indent: Option<usize> = None;

    loop {
        cursor.skip_ignorable();
        let Some((item_line, line_text)) = cursor.peek() else {
            break;
        };
        if is_doc_marker(line_text, "...") {
            break;
        }
        let indent = leading_spaces(line_text, item_line)?;
        let content = &line_text[indent..];
        if indent < field_indent {
            break;
        }
        if indent == field_indent && strip_seq_dash(content).is_none() {
            break;
        }
        let expected_indent = if let Some(si) = seq_indent {
            si
        } else {
            if indent > field_indent && content.starts_with('[') {
                cursor.advance();
                return parse_flow_depends_sequence(
                    cursor,
                    item_line,
                    content,
                    field_indent,
                    &mut builder.depends_on,
                );
            }
            if strip_seq_dash(content).is_none() {
                return Err(PlanParseError::YamlSyntax {
                    line: item_line,
                    detail: "expected `- <item>` sequence entry".to_owned(),
                });
            }
            seq_indent = Some(indent);
            indent
        };
        if indent != expected_indent {
            return Err(PlanParseError::YamlSyntax {
                line: item_line,
                detail: "inconsistent indentation in `depends_on` sequence".to_owned(),
            });
        }
        let Some(raw_item) = strip_seq_dash(content) else {
            return Err(PlanParseError::YamlSyntax {
                line: item_line,
                detail: "expected `- <item>` sequence entry".to_owned(),
            });
        };
        check_depends_on_cap(builder.depends_on.len(), item_line)?;
        cursor.advance();
        let val =
            parse_required_scalar(cursor, item_line, raw_item, expected_indent, "depends_on")?;
        push_depends_on_item(val, item_line, &mut builder.depends_on)?;
    }

    Ok(())
}

fn validate_plain_scalar_start(segment: &str, line_no: usize) -> Result<(), PlanParseError> {
    let bytes = segment.as_bytes();
    let forbidden_start = bytes.first().is_some_and(|&first| {
        matches!(first, b'[' | b']' | b'{' | b'}' | b',' | b'&' | b'*' | b'!' | b'%' | b'@' | b'`')
            || (matches!(first, b'-' | b'?' | b':')
                && bytes.get(1).is_none_or(|&b| is_yaml_ws_byte(b)))
    });
    if forbidden_start {
        return Err(PlanParseError::YamlSyntax {
            line: line_no,
            detail: "plain scalar cannot start with a YAML indicator".to_owned(),
        });
    }
    Ok(())
}

fn validate_plain_scalar_body(segment: &str, line_no: usize) -> Result<(), PlanParseError> {
    let bytes = segment.as_bytes();
    for (idx, &b) in bytes.iter().enumerate() {
        if b == b':' && bytes.get(idx + 1).is_none_or(|&next| is_yaml_ws_byte(next)) {
            return Err(PlanParseError::YamlSyntax {
                line: line_no,
                detail: "plain scalar cannot contain `: ` or trailing `:`".to_owned(),
            });
        }
    }
    Ok(())
}

fn push_flow_line_break(out: &mut String, blank_lines: usize) {
    if blank_lines == 0 {
        out.push(' ');
    } else {
        for _ in 0..blank_lines {
            out.push('\n');
        }
    }
}

fn parse_plain_scalar(
    cursor: &mut LineCursor<'_>,
    line_no: usize,
    trimmed: &str,
    field_indent: usize,
) -> Result<String, PlanParseError> {
    let (first, had_comment) = strip_inline_comment_flagged(trimmed);
    validate_plain_scalar_start(first, line_no)?;
    validate_plain_scalar_body(first, line_no)?;
    if had_comment {
        return Ok(first.to_owned());
    }

    let mut out = first.to_owned();
    loop {
        let saved_pos = cursor.pos;
        let mut blanks = 0usize;
        while let Some((_, line_text)) = cursor.peek() {
            if trim_yaml_ws(line_text).is_empty() {
                blanks += 1;
                cursor.advance();
            } else {
                break;
            }
        }
        let Some((cont_line, line_text)) = cursor.peek() else {
            cursor.pos = saved_pos;
            break;
        };
        if is_doc_marker(line_text, "...")
            || is_doc_marker(line_text, "---")
            || trim_yaml_ws_start(line_text).starts_with('#')
        {
            cursor.pos = saved_pos;
            break;
        }
        let indent = leading_spaces(line_text, cont_line)?;
        if indent <= field_indent {
            cursor.pos = saved_pos;
            break;
        }
        let (segment, seg_comment) =
            strip_inline_comment_flagged(trim_yaml_ws_end(&line_text[indent..]));
        validate_plain_scalar_body(segment, cont_line)?;
        cursor.advance();
        push_flow_line_break(&mut out, blanks);
        out.push_str(segment);
        if seg_comment {
            break;
        }
    }

    Ok(out)
}

enum ParsedScalar {
    Null,
    String(String),
}

#[inline]
fn is_yaml_null_token(plain: &str) -> bool {
    matches!(plain, "" | "~" | "null" | "Null" | "NULL")
}

fn parse_scalar_on_line(
    cursor: &mut LineCursor<'_>,
    line_no: usize,
    start_trimmed: &str,
    field_indent: usize,
) -> Result<ParsedScalar, PlanParseError> {
    if start_trimmed.starts_with('\'') {
        return parse_single_quoted(cursor, start_trimmed, line_no, field_indent)
            .map(ParsedScalar::String);
    }
    if start_trimmed.starts_with('"') {
        return parse_double_quoted(cursor, start_trimmed, line_no, field_indent)
            .map(ParsedScalar::String);
    }
    let trimmed = trim_yaml_ws_end(start_trimmed);
    if let Some(style) = parse_block_scalar_header(trimmed, line_no)? {
        return parse_block_scalar(cursor, field_indent, style).map(ParsedScalar::String);
    }
    let plain = parse_plain_scalar(cursor, line_no, trimmed, field_indent)?;
    if is_yaml_null_token(&plain) {
        Ok(ParsedScalar::Null)
    } else {
        Ok(ParsedScalar::String(plain))
    }
}

fn parse_scalar(
    cursor: &mut LineCursor<'_>,
    line_no: usize,
    raw_val: &str,
    field_indent: usize,
) -> Result<ParsedScalar, PlanParseError> {
    let start_trimmed = trim_yaml_ws_start(raw_val);
    if !start_trimmed.starts_with('\'')
        && !start_trimmed.starts_with('"')
        && strip_inline_comment(start_trimmed).is_empty()
    {
        let saved_pos = cursor.pos;
        cursor.skip_ignorable();
        if let Some((next_line, next_text)) = cursor.peek()
            && !is_doc_marker(next_text, "...")
            && !is_doc_marker(next_text, "---")
        {
            let next_indent = leading_spaces(next_text, next_line)?;
            if next_indent > field_indent {
                cursor.advance();
                return parse_scalar_on_line(
                    cursor,
                    next_line,
                    &next_text[next_indent..],
                    field_indent,
                );
            }
        }
        cursor.pos = saved_pos;
        return Ok(ParsedScalar::Null);
    }
    parse_scalar_on_line(cursor, line_no, start_trimmed, field_indent)
}

fn parse_required_scalar(
    cursor: &mut LineCursor<'_>,
    line_no: usize,
    raw_val: &str,
    field_indent: usize,
    field: &'static str,
) -> Result<String, PlanParseError> {
    match parse_scalar(cursor, line_no, raw_val, field_indent)? {
        ParsedScalar::String(val) => Ok(val),
        ParsedScalar::Null => Err(PlanParseError::InvalidFieldValue {
            line: line_no,
            field,
            detail: "null value is not permitted for required field".to_owned(),
        }),
    }
}

#[derive(Clone, Copy)]
enum BlockFold {
    Literal,
    Folded,
}

#[derive(Clone, Copy)]
struct BlockScalarStyle {
    fold: BlockFold,
    chomp: BlockChomp,
    explicit_indent: Option<usize>,
}

fn parse_block_scalar_header(
    trimmed: &str,
    line_no: usize,
) -> Result<Option<BlockScalarStyle>, PlanParseError> {
    let token = strip_inline_comment(trimmed);
    let mut bytes = token.bytes();
    let fold = match bytes.next() {
        Some(b'|') => BlockFold::Literal,
        Some(b'>') => BlockFold::Folded,
        _ => return Ok(None),
    };

    let mut chomp: Option<BlockChomp> = None;
    let mut explicit_indent: Option<usize> = None;

    for b in bytes {
        match b {
            b'-' if chomp.is_none() => chomp = Some(BlockChomp::Strip),
            b'+' if chomp.is_none() => chomp = Some(BlockChomp::Keep),
            b'1'..=b'9' if explicit_indent.is_none() => {
                explicit_indent = Some(usize::from(b - b'0'));
            }
            _ => {
                return Err(PlanParseError::YamlSyntax {
                    line: line_no,
                    detail: "invalid block scalar header".to_owned(),
                });
            }
        }
    }

    Ok(Some(BlockScalarStyle { fold, chomp: chomp.unwrap_or(BlockChomp::Clip), explicit_indent }))
}

fn block_line_indent(
    line: &str,
    line_no: usize,
    base_indent: Option<usize>,
) -> Result<usize, PlanParseError> {
    let mut count = 0usize;
    for b in line.bytes() {
        if b == b' ' {
            count += 1;
        } else if b == b'\t' {
            if base_indent.is_none_or(|base| count < base) {
                return Err(PlanParseError::YamlSyntax {
                    line: line_no,
                    detail: "tab indentation is not permitted in YAML".to_owned(),
                });
            }
            break;
        } else {
            break;
        }
    }
    Ok(count)
}

fn is_more_indented(line: &str) -> bool {
    line.starts_with(' ') || line.starts_with('\t')
}

fn fold_block_lines(raw_lines: &[&str]) -> String {
    let mut folded = String::new();
    let mut prev_more_indented: Option<bool> = None;
    let mut pending_blanks = 0usize;

    for &line in raw_lines {
        if line.is_empty() {
            pending_blanks += 1;
            continue;
        }
        let curr_more = is_more_indented(line);
        if let Some(prev_more) = prev_more_indented {
            if prev_more || curr_more {
                for _ in 0..=pending_blanks {
                    folded.push('\n');
                }
            } else if pending_blanks == 0 {
                folded.push(' ');
            } else {
                for _ in 0..pending_blanks {
                    folded.push('\n');
                }
            }
        } else {
            for _ in 0..pending_blanks {
                folded.push('\n');
            }
        }
        folded.push_str(line);
        prev_more_indented = Some(curr_more);
        pending_blanks = 0;
    }

    folded
}

struct BlockContentLine {
    text: String,
    termination: LineTermination,
}

fn parse_block_scalar(
    cursor: &mut LineCursor<'_>,
    field_indent: usize,
    style: BlockScalarStyle,
) -> Result<String, PlanParseError> {
    let mut raw_lines: Vec<BlockContentLine> = Vec::new();
    let mut content_indent: Option<usize> =
        style.explicit_indent.map(|offset| field_indent + offset);
    let mut max_leading_blank_spaces = 0usize;

    while let Some((line_no, line)) = cursor.peek_line() {
        let line_text = line.text;
        let termination = line.termination;
        if line_text.bytes().all(|b| b == b' ') {
            let text = if let Some(ci) = content_indent {
                if line_text.len() > ci { line_text[ci..].to_owned() } else { String::new() }
            } else {
                max_leading_blank_spaces = max_leading_blank_spaces.max(line_text.len());
                String::new()
            };
            raw_lines.push(BlockContentLine { text, termination });
            cursor.advance();
            continue;
        }
        let leading_sp = line_text.bytes().take_while(|&b| b == b' ').count();
        if leading_sp < content_indent.unwrap_or(field_indent + 1)
            && trim_yaml_ws_start(&line_text[leading_sp..]).starts_with('#')
        {
            break;
        }
        let indent = block_line_indent(line_text, line_no, content_indent)?;
        if indent <= field_indent {
            break;
        }
        let base_indent = if let Some(ci) = content_indent {
            if indent < ci {
                return Err(PlanParseError::YamlSyntax {
                    line: line_no,
                    detail: "inconsistent indentation inside block scalar".to_owned(),
                });
            }
            ci
        } else {
            if max_leading_blank_spaces > indent {
                return Err(PlanParseError::YamlSyntax {
                    line: line_no,
                    detail: "leading blank line is more indented than block scalar content"
                        .to_owned(),
                });
            }
            content_indent = Some(indent);
            indent
        };
        raw_lines.push(BlockContentLine { text: line_text[base_indent..].to_owned(), termination });
        cursor.advance();
    }

    let mut trailing_blank_breaks = 0usize;
    while let Some(blank) = raw_lines.pop_if(|line| line.text.is_empty()) {
        if matches!(blank.termination, LineTermination::LineBreak) {
            trailing_blank_breaks += 1;
        }
    }

    let last_content_termination = raw_lines.last().map(|line| line.termination);
    let content_lines: Vec<&str> = raw_lines.iter().map(|line| line.text.as_str()).collect();
    let mut out = match style.fold {
        BlockFold::Literal => content_lines.join("\n"),
        BlockFold::Folded => fold_block_lines(&content_lines),
    };

    if let Some(last_term) = last_content_termination {
        let trailing_newlines =
            block_scalar_trailing_newlines(style.chomp, last_term, trailing_blank_breaks);
        for _ in 0..trailing_newlines {
            out.push('\n');
        }
    }

    Ok(out)
}

fn next_quoted_continuation<'a>(
    cursor: &mut LineCursor<'a>,
    field_indent: usize,
    start_line: usize,
    unterminated_detail: &str,
) -> Result<(usize, usize, &'a str), PlanParseError> {
    let mut blanks = 0usize;
    while let Some((_, line_text)) = cursor.peek() {
        if trim_yaml_ws(line_text).is_empty() {
            blanks += 1;
            cursor.advance();
        } else {
            break;
        }
    }
    let Some((next_line, line_text)) = cursor.peek() else {
        return Err(PlanParseError::YamlSyntax {
            line: start_line,
            detail: unterminated_detail.to_owned(),
        });
    };
    if is_doc_marker(line_text, "...") || is_doc_marker(line_text, "---") {
        return Err(PlanParseError::YamlSyntax {
            line: start_line,
            detail: unterminated_detail.to_owned(),
        });
    }
    let indent = leading_spaces(line_text, next_line)?;
    if indent <= field_indent {
        return Err(PlanParseError::YamlSyntax {
            line: start_line,
            detail: unterminated_detail.to_owned(),
        });
    }
    cursor.advance();
    Ok((next_line, blanks, &line_text[indent..]))
}

fn validate_quoted_trailing(
    after_quote: &str,
    line_no: usize,
    detail: &str,
) -> Result<(), PlanParseError> {
    let trailing = trim_yaml_ws(after_quote);
    let valid_comment = trailing.starts_with('#')
        && after_quote.as_bytes().first().is_some_and(|&b| is_yaml_ws_byte(b));
    if !trailing.is_empty() && !valid_comment {
        return Err(PlanParseError::YamlSyntax { line: line_no, detail: detail.to_owned() });
    }
    Ok(())
}

fn scan_single_quoted<'a: 'b, 'b>(
    cursor: &mut LineCursor<'a>,
    input: &'b str,
    start_line: usize,
    field_indent: usize,
) -> Result<(String, usize, &'b str), PlanParseError> {
    let mut current = &input[1..];
    let mut current_line = start_line;
    let mut out = String::new();

    loop {
        let mut chars = current.char_indices().peekable();
        while let Some((rel_idx, ch)) = chars.next() {
            if ch == '\'' {
                if chars.peek().is_some_and(|&(_, next_ch)| next_ch == '\'') {
                    let _ = chars.next();
                    out.push('\'');
                    continue;
                }
                return Ok((out, current_line, &current[rel_idx + 1..]));
            }
            out.push(ch);
        }

        while out.ends_with(' ') || out.ends_with('\t') {
            let _ = out.pop();
        }
        let (next_line, blanks, next_slice) = next_quoted_continuation(
            cursor,
            field_indent,
            start_line,
            "unterminated single-quoted scalar",
        )?;
        push_flow_line_break(&mut out, blanks);
        current = next_slice;
        current_line = next_line;
    }
}

fn parse_single_quoted(
    cursor: &mut LineCursor<'_>,
    input: &str,
    start_line: usize,
    field_indent: usize,
) -> Result<String, PlanParseError> {
    let (out, closing_line, trailing) =
        scan_single_quoted(cursor, input, start_line, field_indent)?;
    validate_quoted_trailing(
        trailing,
        closing_line,
        "unexpected trailing characters after single-quoted scalar",
    )?;
    Ok(out)
}

fn decode_hex_unicode(
    chars: &mut core::str::CharIndices<'_>,
    width: YamlHexEscapeWidth,
    line_no: usize,
) -> Result<char, PlanParseError> {
    let mut value = 0u32;
    for _ in 0..width.hex_digits() {
        let Some((_, hex_ch)) = chars.next() else {
            return Err(PlanParseError::YamlSyntax {
                line: line_no,
                detail: "truncated Unicode escape in double-quoted scalar".to_owned(),
            });
        };
        let Some(nibble) = yaml_hex_nibble(hex_ch) else {
            return Err(PlanParseError::YamlSyntax {
                line: line_no,
                detail: "invalid hex digit in Unicode escape".to_owned(),
            });
        };
        value = (value << 4) | nibble;
    }
    char::from_u32(value).ok_or_else(|| PlanParseError::YamlSyntax {
        line: line_no,
        detail: "Unicode escape is not a valid scalar value".to_owned(),
    })
}

fn scan_double_quoted<'a: 'b, 'b>(
    cursor: &mut LineCursor<'a>,
    input: &'b str,
    start_line: usize,
    field_indent: usize,
) -> Result<(String, usize, &'b str), PlanParseError> {
    let mut current = &input[1..];
    let mut current_line = start_line;
    let mut out = String::new();

    loop {
        let mut chars = current.char_indices();
        let mut raw_trailing_ws = 0usize;
        let mut escaped_break = false;

        while let Some((rel_idx, ch)) = chars.next() {
            match ch {
                '"' => {
                    return Ok((out, current_line, &current[rel_idx + 1..]));
                }
                '\\' => {
                    raw_trailing_ws = 0;
                    let Some((_, escaped)) = chars.next() else {
                        escaped_break = true;
                        break;
                    };
                    match classify_yaml_double_quoted_escape(escaped) {
                        Some(YamlDoubleQuotedEscape::Single(decoded)) => out.push(decoded),
                        Some(YamlDoubleQuotedEscape::Hex(width)) => {
                            out.push(decode_hex_unicode(&mut chars, width, current_line)?);
                        }
                        None => {
                            return Err(PlanParseError::YamlSyntax {
                                line: current_line,
                                detail: alloc::format!(
                                    "unsupported escape sequence `\\{escaped}` in double-quoted scalar"
                                ),
                            });
                        }
                    }
                }
                ' ' | '\t' => {
                    out.push(ch);
                    raw_trailing_ws += 1;
                }
                other => {
                    out.push(other);
                    raw_trailing_ws = 0;
                }
            }
        }

        if escaped_break {
            let (next_line, blanks, next_slice) = next_quoted_continuation(
                cursor,
                field_indent,
                current_line,
                "unterminated escape sequence in double-quoted scalar",
            )?;
            for _ in 0..blanks {
                out.push('\n');
            }
            current = next_slice;
            current_line = next_line;
        } else {
            out.truncate(out.len() - raw_trailing_ws);
            let (next_line, blanks, next_slice) = next_quoted_continuation(
                cursor,
                field_indent,
                start_line,
                "unterminated double-quoted scalar",
            )?;
            push_flow_line_break(&mut out, blanks);
            current = next_slice;
            current_line = next_line;
        }
    }
}

fn parse_double_quoted(
    cursor: &mut LineCursor<'_>,
    input: &str,
    start_line: usize,
    field_indent: usize,
) -> Result<String, PlanParseError> {
    let (out, closing_line, trailing) =
        scan_double_quoted(cursor, input, start_line, field_indent)?;
    validate_quoted_trailing(
        trailing,
        closing_line,
        "unexpected trailing characters after double-quoted scalar",
    )?;
    Ok(out)
}

fn strip_inline_comment_flagged(input: &str) -> (&str, bool) {
    let bytes = input.as_bytes();
    for (idx, &b) in bytes.iter().enumerate() {
        if b == b'#' && (idx == 0 || is_yaml_ws_byte(bytes[idx - 1])) {
            return (trim_yaml_ws_end(&input[..idx]), true);
        }
    }
    (trim_yaml_ws_end(input), false)
}

fn strip_inline_comment(input: &str) -> &str {
    strip_inline_comment_flagged(input).0
}

fn next_flow_sequence_continuation<'a>(
    cursor: &mut LineCursor<'a>,
    field_indent: usize,
    start_line: usize,
) -> Result<(usize, &'a str), PlanParseError> {
    cursor.skip_ignorable();
    let Some((next_line, line_text)) = cursor.peek() else {
        return Err(PlanParseError::YamlSyntax {
            line: start_line,
            detail: "unterminated inline sequence".to_owned(),
        });
    };
    if is_doc_marker(line_text, "...") || is_doc_marker(line_text, "---") {
        return Err(PlanParseError::YamlSyntax {
            line: start_line,
            detail: "unterminated inline sequence".to_owned(),
        });
    }
    let indent = leading_spaces(line_text, next_line)?;
    if indent <= field_indent {
        return Err(PlanParseError::YamlSyntax {
            line: start_line,
            detail: "unterminated inline sequence".to_owned(),
        });
    }
    cursor.advance();
    Ok((next_line, &line_text[indent..]))
}

fn advance_flow_ws<'a: 'b, 'b>(
    cursor: &mut LineCursor<'a>,
    current: &mut &'b str,
    current_line: &mut usize,
    field_indent: usize,
    start_line: usize,
) -> Result<(), PlanParseError> {
    loop {
        let trimmed = trim_yaml_ws_start(current);
        let had_ws = trimmed.len() < current.len();
        if trimmed.is_empty() || (had_ws && trimmed.starts_with('#')) {
            let (next_line, next_slice) =
                next_flow_sequence_continuation(cursor, field_indent, start_line)?;
            *current_line = next_line;
            *current = next_slice;
            continue;
        }
        *current = trimmed;
        return Ok(());
    }
}

fn parse_flow_plain_depends_item<'a>(
    current: &'a str,
    item_line: usize,
    out: &mut Vec<TaskId>,
) -> Result<&'a str, PlanParseError> {
    let bytes = current.as_bytes();
    let mut end = 0usize;
    let mut hit_comment = false;
    while end < bytes.len() {
        match bytes[end] {
            b',' | b']' => break,
            b'[' | b'{' | b'}' => {
                return Err(PlanParseError::YamlSyntax {
                    line: item_line,
                    detail: "unexpected flow indicator inside inline sequence element".to_owned(),
                });
            }
            b'#' if end > 0 && is_yaml_ws_byte(bytes[end - 1]) => {
                hit_comment = true;
                break;
            }
            _ => end += 1,
        }
    }
    let part = trim_yaml_ws(&current[..end]);
    validate_plain_scalar_start(part, item_line)?;
    validate_plain_scalar_body(part, item_line)?;
    if is_yaml_null_token(part) {
        return Err(PlanParseError::InvalidFieldValue {
            line: item_line,
            field: "depends_on",
            detail: "null value is not permitted in `depends_on`".to_owned(),
        });
    }
    push_depends_on_item(part.to_owned(), item_line, out)?;
    Ok(if hit_comment { "" } else { &current[end..] })
}

fn parse_flow_depends_sequence<'a: 'b, 'b>(
    cursor: &mut LineCursor<'a>,
    start_line: usize,
    start_trimmed: &'b str,
    field_indent: usize,
    out: &mut Vec<TaskId>,
) -> Result<(), PlanParseError> {
    let mut current = &start_trimmed[1..];
    let mut current_line = start_line;

    loop {
        advance_flow_ws(cursor, &mut current, &mut current_line, field_indent, start_line)?;
        match current.as_bytes()[0] {
            b']' => {
                validate_quoted_trailing(
                    &current[1..],
                    current_line,
                    "unexpected trailing characters after inline sequence",
                )?;
                return Ok(());
            }
            b',' => {
                return Err(PlanParseError::YamlSyntax {
                    line: current_line,
                    detail: "empty element in inline sequence".to_owned(),
                });
            }
            b'[' | b'{' | b'}' => {
                return Err(PlanParseError::YamlSyntax {
                    line: current_line,
                    detail: "unexpected flow indicator inside inline sequence element".to_owned(),
                });
            }
            b'\'' => {
                let item_line = current_line;
                check_depends_on_cap(out.len(), item_line)?;
                let (val, end_line, rest) =
                    scan_single_quoted(cursor, current, current_line, field_indent)?;
                push_depends_on_item(val, item_line, out)?;
                current_line = end_line;
                current = rest;
            }
            b'"' => {
                let item_line = current_line;
                check_depends_on_cap(out.len(), item_line)?;
                let (val, end_line, rest) =
                    scan_double_quoted(cursor, current, current_line, field_indent)?;
                push_depends_on_item(val, item_line, out)?;
                current_line = end_line;
                current = rest;
            }
            _ => {
                let item_line = current_line;
                check_depends_on_cap(out.len(), item_line)?;
                current = parse_flow_plain_depends_item(current, item_line, out)?;
            }
        }

        advance_flow_ws(cursor, &mut current, &mut current_line, field_indent, start_line)?;
        match current.as_bytes()[0] {
            b',' => {
                current = &current[1..];
            }
            b']' => {
                validate_quoted_trailing(
                    &current[1..],
                    current_line,
                    "unexpected trailing characters after inline sequence",
                )?;
                return Ok(());
            }
            _ => {
                return Err(PlanParseError::YamlSyntax {
                    line: current_line,
                    detail: "expected `,` or `]` after inline sequence element".to_owned(),
                });
            }
        }
    }
}

fn validate_gh_pull_request(
    value: &str,
    line_no: usize,
    field: &'static str,
) -> Result<(), PlanParseError> {
    if !is_valid_gh_pull_request_bytes(value.as_bytes()) {
        return Err(PlanParseError::InvalidFieldValue {
            line: line_no,
            field,
            detail:
                "must use `owner/repository#number` syntax (at most 256 bytes, positive number)"
                    .to_owned(),
        });
    }
    Ok(())
}

fn validate_git_object_id(
    value: &str,
    line_no: usize,
    field: &'static str,
) -> Result<(), PlanParseError> {
    let bytes = value.as_bytes();
    let valid_len = matches!(bytes.len(), 40 | 64);
    let valid_hex = bytes.iter().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    if !(valid_len && valid_hex) {
        return Err(PlanParseError::InvalidFieldValue {
            line: line_no,
            field,
            detail: "must be a full 40- or 64-character lowercase hex Git object ID".to_owned(),
        });
    }
    Ok(())
}

fn parse_git_prerequisites(
    cursor: &mut LineCursor<'_>,
    line_no: usize,
    raw_val: &str,
    field_indent: usize,
) -> Result<(), PlanParseError> {
    let inline = strip_inline_comment(raw_val);
    if inline == "[]" {
        return Ok(());
    }
    if !inline.is_empty() {
        return Err(PlanParseError::YamlSyntax {
            line: line_no,
            detail: "expected block sequence or `[]` for `git_prerequisites`".to_owned(),
        });
    }

    let mut seq_indent: Option<usize> = None;
    let mut seen_prereq_ids: BTreeSet<TaskId> = BTreeSet::new();
    let mut count = 0usize;

    loop {
        cursor.skip_ignorable();
        let Some((item_line, line_text)) = cursor.peek() else {
            break;
        };
        if is_doc_marker(line_text, "...") {
            break;
        }
        let indent = leading_spaces(line_text, item_line)?;
        let content = &line_text[indent..];
        if indent < field_indent {
            break;
        }
        if indent == field_indent && strip_seq_dash(content).is_none() {
            break;
        }
        let expected_indent = if let Some(si) = seq_indent {
            si
        } else {
            if strip_seq_dash(content).is_none() {
                return Err(PlanParseError::YamlSyntax {
                    line: item_line,
                    detail: "expected `- ` sequence entry under `git_prerequisites`".to_owned(),
                });
            }
            seq_indent = Some(indent);
            indent
        };
        if indent != expected_indent {
            return Err(PlanParseError::YamlSyntax {
                line: item_line,
                detail: "inconsistent indentation in `git_prerequisites` sequence".to_owned(),
            });
        }
        let Some(after_dash) = strip_seq_dash(content) else {
            return Err(PlanParseError::YamlSyntax {
                line: item_line,
                detail: "expected `- ` sequence entry under `git_prerequisites`".to_owned(),
            });
        };
        if count >= MAX_DEPENDS_PER_TASK {
            return Err(PlanParseError::InvalidFieldValue {
                line: item_line,
                field: "git_prerequisites",
                detail: alloc::format!(
                    "declared more than maximum {MAX_DEPENDS_PER_TASK} git prerequisites"
                ),
            });
        }
        count += 1;
        cursor.advance();
        parse_git_prerequisite_entry(
            cursor,
            item_line,
            after_dash,
            expected_indent,
            &mut seen_prereq_ids,
        )?;
    }

    Ok(())
}

fn parse_git_prerequisite_entry(
    cursor: &mut LineCursor<'_>,
    start_line: usize,
    after_dash: &str,
    seq_indent: usize,
    seen_prereq_ids: &mut BTreeSet<TaskId>,
) -> Result<(), PlanParseError> {
    let mut seen_keys: BTreeSet<&'static str> = BTreeSet::new();
    let mut entry_indent: Option<usize> = None;

    if let Some((inline_indent, first_inline)) =
        inline_mapping_after_dash(after_dash, seq_indent, start_line)?
    {
        entry_indent = Some(inline_indent);
        parse_git_prerequisite_field(
            cursor,
            start_line,
            first_inline,
            inline_indent,
            &mut seen_keys,
            seen_prereq_ids,
        )?;
    }

    loop {
        cursor.skip_ignorable();
        let Some((line_no, line_text)) = cursor.peek() else {
            break;
        };
        if is_doc_marker(line_text, "...") {
            break;
        }
        let indent = leading_spaces(line_text, line_no)?;
        let content = &line_text[indent..];
        if indent <= seq_indent {
            break;
        }
        let expected_indent = if let Some(ei) = entry_indent {
            ei
        } else {
            entry_indent = Some(indent);
            indent
        };
        if indent != expected_indent {
            return Err(PlanParseError::YamlSyntax {
                line: line_no,
                detail: "inconsistent indentation inside `git_prerequisites` entry".to_owned(),
            });
        }
        cursor.advance();
        parse_git_prerequisite_field(
            cursor,
            line_no,
            content,
            expected_indent,
            &mut seen_keys,
            seen_prereq_ids,
        )?;
    }

    for required in ["id", "revision", "first_consumer"] {
        if !seen_keys.contains(required) {
            return Err(PlanParseError::InvalidFieldValue {
                line: start_line,
                field: "git_prerequisites",
                detail: alloc::format!("prerequisite entry is missing required field `{required}`"),
            });
        }
    }

    Ok(())
}

fn parse_git_prerequisite_field(
    cursor: &mut LineCursor<'_>,
    line_no: usize,
    content: &str,
    entry_indent: usize,
    seen_keys: &mut BTreeSet<&'static str>,
    seen_prereq_ids: &mut BTreeSet<TaskId>,
) -> Result<(), PlanParseError> {
    let (raw_key, raw_val) = split_key_value(content, line_no)?;
    let key = match raw_key {
        "id" => "id",
        "revision" => "revision",
        "first_consumer" => "first_consumer",
        _ => {
            return Err(PlanParseError::InvalidFieldValue {
                line: line_no,
                field: "git_prerequisites",
                detail: alloc::format!("unknown prerequisite field `{raw_key}`"),
            });
        }
    };
    if !seen_keys.insert(key) {
        return Err(PlanParseError::InvalidFieldValue {
            line: line_no,
            field: "git_prerequisites",
            detail: alloc::format!("duplicate prerequisite field `{key}`"),
        });
    }

    let val = parse_required_scalar(cursor, line_no, raw_val, entry_indent, "git_prerequisites")?;
    if key == "id" {
        let id = TaskId::try_new(val).map_err(|err| PlanParseError::InvalidFieldValue {
            line: line_no,
            field: "git_prerequisites",
            detail: err.to_string(),
        })?;
        if !seen_prereq_ids.insert(id) {
            return Err(PlanParseError::InvalidFieldValue {
                line: line_no,
                field: "git_prerequisites",
                detail: "duplicate prerequisite `id` within task".to_owned(),
            });
        }
    } else {
        validate_git_object_id(&val, line_no, "git_prerequisites")?;
    }
    Ok(())
}

fn parse_decision(
    cursor: &mut LineCursor<'_>,
    line_no: usize,
    raw_val: &str,
    field_indent: usize,
) -> Result<(), PlanParseError> {
    let inline = strip_inline_comment(raw_val);
    if !inline.is_empty() {
        if inline == "{}" || is_yaml_null_token(inline) {
            return Ok(());
        }
        return Err(PlanParseError::YamlSyntax {
            line: line_no,
            detail: "expected block mapping, `{}`, or null for `decision`".to_owned(),
        });
    }

    let mut seen_keys: BTreeSet<&'static str> = BTreeSet::new();
    let mut entry_indent: Option<usize> = None;

    loop {
        cursor.skip_ignorable();
        let Some((item_line, line_text)) = cursor.peek() else {
            break;
        };
        if is_doc_marker(line_text, "...") {
            break;
        }
        let indent = leading_spaces(line_text, item_line)?;
        let content = &line_text[indent..];
        if indent <= field_indent {
            break;
        }
        let expected_indent = if let Some(ei) = entry_indent {
            ei
        } else {
            entry_indent = Some(indent);
            indent
        };
        if indent != expected_indent {
            return Err(PlanParseError::YamlSyntax {
                line: item_line,
                detail: "inconsistent indentation inside `decision` mapping".to_owned(),
            });
        }
        cursor.advance();
        parse_decision_field(cursor, item_line, content, expected_indent, &mut seen_keys)?;
    }

    if seen_keys.is_empty() {
        return Ok(());
    }

    for required in ["answer", "decision_maker", "evidence"] {
        if !seen_keys.contains(required) {
            return Err(PlanParseError::InvalidFieldValue {
                line: line_no,
                field: "decision",
                detail: alloc::format!("decision mapping is missing required field `{required}`"),
            });
        }
    }

    Ok(())
}

fn parse_decision_field(
    cursor: &mut LineCursor<'_>,
    line_no: usize,
    content: &str,
    entry_indent: usize,
    seen_keys: &mut BTreeSet<&'static str>,
) -> Result<(), PlanParseError> {
    let (raw_key, raw_val) = split_key_value(content, line_no)?;
    let key = match raw_key {
        "answer" => "answer",
        "decision_maker" => "decision_maker",
        "evidence" => "evidence",
        _ => {
            return Err(PlanParseError::InvalidFieldValue {
                line: line_no,
                field: "decision",
                detail: alloc::format!("unknown decision field `{raw_key}`"),
            });
        }
    };
    if !seen_keys.insert(key) {
        return Err(PlanParseError::InvalidFieldValue {
            line: line_no,
            field: "decision",
            detail: alloc::format!("duplicate decision field `{key}`"),
        });
    }
    let val = parse_required_scalar(cursor, line_no, raw_val, entry_indent, "decision")?;
    let _validated =
        TaskDescription::try_new(val).map_err(|err| PlanParseError::InvalidFieldValue {
            line: line_no,
            field: "decision",
            detail: err.to_string(),
        })?;
    Ok(())
}
