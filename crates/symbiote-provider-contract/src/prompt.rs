//! Bounded instruction payload types shared across Symbiote provider adapters.

verin::verus! {
    /// Maximum UTF-8 byte length permitted in [`PromptText`] (`128 KiB`).
    pub const MAX_PROMPT_BYTES: usize = 131_072;
}

/// Validated non-empty instruction payload sent to a CLI or HTTP provider (`1..=131_072` bytes).
#[verin::domain(bytes(1..=131_072))]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PromptText(String);

const fn is_escaped_prompt_control(ch: char) -> bool {
    let cp = ch as u32;
    (cp <= 0x1f && ch != '\n' && ch != '\t')
        || (0x7f <= cp && cp <= 0x9f)
        || cp == 0x2028
        || cp == 0x2029
}

impl PromptText {
    /// Return a double-quoted, losslessly escaped representation of `text` when it
    /// contains any control character outside ordinary text newlines and tabs
    /// (C0 `U+0000..=U+001F` excluding `\n` and `\t`, DEL `U+007F`, C1
    /// `U+0080..=U+009F`, or line/paragraph separators `U+2028` and `U+2029`).
    ///
    /// Returns `None` when `text` contains none of those characters so plain prose
    /// renders verbatim without quoting. When `Some` is returned, backslashes,
    /// quotes, `\0`, `\n`, `\r`, `\t`, and every other control or line-separator
    /// scalar are escaped unambiguously (`\\`, `\"`, `\0`, `\n`, `\r`, `\t`, or
    /// `\u{XXXX}`), ensuring raw NUL bytes and literal `\0` remain distinct and
    /// reversible with zero NUL bytes in the output.
    #[must_use]
    pub fn quote_control_text(text: &str) -> Option<String> {
        if !text.chars().any(is_escaped_prompt_control) {
            return None;
        }
        let mut out = String::new();
        out.push('"');
        for ch in text.chars() {
            match ch {
                '\\' => out.push_str(r"\\"),
                '"' => out.push_str(r#"\""#),
                '\0' => out.push_str(r"\0"),
                '\n' => out.push_str(r"\n"),
                '\r' => out.push_str(r"\r"),
                '\t' => out.push_str(r"\t"),
                c if is_escaped_prompt_control(c) => {
                    let _ = core::fmt::Write::write_fmt(
                        &mut out,
                        format_args!("\\u{{{:04x}}}", c as u32),
                    );
                }
                c => out.push(c),
            }
        }
        out.push('"');
        Some(out)
    }
}
