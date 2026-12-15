//! Lightweight Rust comment, literal, and token scanner shared across verify checks.

pub(super) fn try_skip_comment(bytes: &[u8], start: usize) -> Option<(usize, usize)> {
    let len = bytes.len();
    if bytes[start] != b'/' || start + 1 >= len {
        return None;
    }
    if bytes[start + 1] == b'/' {
        let mut i = start + 2;
        while i < len && bytes[i] != b'\n' {
            i += 1;
        }
        return Some((i, 0));
    }
    if bytes[start + 1] == b'*' {
        let mut i = start + 2;
        let mut depth = 1usize;
        let mut added_lines = 0usize;
        while i < len && depth > 0 {
            if bytes[i] == b'\n' {
                added_lines += 1;
                i += 1;
            } else if bytes[i] == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
                depth += 1;
                i += 2;
            } else if bytes[i] == b'*' && i + 1 < len && bytes[i + 1] == b'/' {
                depth -= 1;
                i += 2;
            } else {
                i += 1;
            }
        }
        return Some((i, added_lines));
    }
    None
}

pub(super) fn try_skip_literal_or_raw_ident(source: &str, start: usize) -> Option<(usize, usize)> {
    let bytes = source.as_bytes();
    if bytes[start] == b'"' {
        return Some(skip_quoted_string(bytes, start + 1));
    }
    if bytes[start] == b'\'' {
        return Some((try_skip_char_literal(source, start).unwrap_or(start + 1), 0));
    }
    try_skip_prefixed_literal_or_raw_ident(source, start)
}

pub(super) const fn is_ident_start(byte: u8) -> bool {
    byte.is_ascii_alphabetic() || byte == b'_'
}

fn try_skip_prefixed_literal_or_raw_ident(source: &str, start: usize) -> Option<(usize, usize)> {
    let bytes = source.as_bytes();
    let len = bytes.len();
    let b = bytes[start];

    // `b"..."` or `c"..."`
    if (b == b'b' || b == b'c') && start + 1 < len && bytes[start + 1] == b'"' {
        return Some(skip_quoted_string(bytes, start + 2));
    }
    // `b'...'`
    if b == b'b'
        && start + 1 < len
        && bytes[start + 1] == b'\''
        && let Some(next_i) = try_skip_char_literal(source, start + 1)
    {
        return Some((next_i, 0));
    }

    // Raw string prefix: `r`, `br`, or `cr` followed by `#*"`.
    let raw_after = if b == b'r' {
        Some(start + 1)
    } else if (b == b'b' || b == b'c') && start + 1 < len && bytes[start + 1] == b'r' {
        Some(start + 2)
    } else {
        None
    };

    if let Some(mut j) = raw_after {
        let mut hashes = 0usize;
        while j < len && bytes[j] == b'#' {
            hashes += 1;
            j += 1;
        }
        if j < len && bytes[j] == b'"' {
            return Some(skip_raw_string(bytes, j + 1, hashes));
        }
        // Raw identifier `r#ident` (never a `mod` keyword).
        if b == b'r' && hashes == 1 && j < len && is_ident_start(bytes[j]) {
            j += 1;
            while j < len && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_') {
                j += 1;
            }
            return Some((j, 0));
        }
    }

    None
}

fn skip_quoted_string(bytes: &[u8], mut i: usize) -> (usize, usize) {
    let len = bytes.len();
    let mut added_lines = 0usize;
    while i < len {
        match bytes[i] {
            b'\\' => {
                if i + 1 < len {
                    if bytes[i + 1] == b'\n' {
                        added_lines += 1;
                    }
                    i += 2;
                } else {
                    i += 1;
                }
            }
            b'"' => return (i + 1, added_lines),
            b'\n' => {
                added_lines += 1;
                i += 1;
            }
            _ => i += 1,
        }
    }
    (i, added_lines)
}

fn skip_raw_string(bytes: &[u8], mut i: usize, hashes: usize) -> (usize, usize) {
    let len = bytes.len();
    let mut added_lines = 0usize;
    while i < len {
        if bytes[i] == b'\n' {
            added_lines += 1;
            i += 1;
        } else if bytes[i] == b'"' {
            let mut matched = 0usize;
            while matched < hashes && i + 1 + matched < len && bytes[i + 1 + matched] == b'#' {
                matched += 1;
            }
            if matched == hashes {
                return (i + 1 + hashes, added_lines);
            }
            i += 1;
        } else {
            i += 1;
        }
    }
    (i, added_lines)
}

fn try_skip_char_literal(source: &str, quote_idx: usize) -> Option<usize> {
    let bytes = source.as_bytes();
    let len = bytes.len();
    if quote_idx + 2 >= len {
        return None;
    }
    if bytes[quote_idx + 1] == b'\\' {
        let mut i = quote_idx + 2;
        if i < len && bytes[i] != b'\n' {
            i += 1;
        }
        while i < len && bytes[i] != b'\n' {
            if bytes[i] == b'\'' {
                return Some(i + 1);
            }
            i += 1;
        }
        return None;
    }
    let ch = source[quote_idx + 1..].chars().next()?;
    let closing = quote_idx + 1 + ch.len_utf8();
    if ch != '\n' && ch != '\'' && closing < len && bytes[closing] == b'\'' {
        Some(closing + 1)
    } else {
        None
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum SimpleToken {
    Dot,
    LParen,
    RParen,
    LBrace,
    RBrace,
    Ident(String),
    Other,
}

pub(super) fn tokenize_rust_code(source: &str) -> Vec<(SimpleToken, usize)> {
    let bytes = source.as_bytes();
    let len = bytes.len();
    let mut i = 0;
    let mut line = 1usize;
    let mut tokens = Vec::new();

    while i < len {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            if b == b'\n' {
                line += 1;
            }
            i += 1;
            continue;
        }
        if let Some((next_i, added_lines)) = try_skip_comment(bytes, i) {
            i = next_i;
            line += added_lines;
            continue;
        }
        if let Some((next_i, added_lines)) = try_skip_literal_or_raw_ident(source, i) {
            tokens.push((SimpleToken::Other, line));
            i = next_i;
            line += added_lines;
            continue;
        }
        match b {
            b'.' => {
                tokens.push((SimpleToken::Dot, line));
                i += 1;
            }
            b'(' => {
                tokens.push((SimpleToken::LParen, line));
                i += 1;
            }
            b')' => {
                tokens.push((SimpleToken::RParen, line));
                i += 1;
            }
            b'{' => {
                tokens.push((SimpleToken::LBrace, line));
                i += 1;
            }
            b'}' => {
                tokens.push((SimpleToken::RBrace, line));
                i += 1;
            }
            _ if is_ident_start(b) => {
                let start = i;
                let ident_line = line;
                i += 1;
                while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                    i += 1;
                }
                tokens.push((SimpleToken::Ident(source[start..i].to_owned()), ident_line));
            }
            _ => {
                tokens.push((SimpleToken::Other, line));
                i += 1;
            }
        }
    }

    tokens
}
