//! Documentation parity ratchet for `cargo xtask <cmd>` references and
//! shared Markdown fence/list parsing helpers.

use std::fs;
use std::path::Path;

use crate::collect_files;

/// Enforce that every documented `cargo xtask <cmd>` in `AGENTS.md`, `docs/`,
/// `spec/`, and `skills/` parses as a real `TaskCommand` unless explicitly
/// annotated `planned (<TASK-ID>)` on the same sentence/line.
pub(crate) fn check_xtask_command_doc_parity(repo_root: &Path) -> Result<(), String> {
    let mut md_files = Vec::new();
    let agents_md = repo_root.join("AGENTS.md");
    if agents_md.is_file() {
        md_files.push(agents_md);
    }
    for root in ["docs", "spec", "skills"] {
        let mut dir_files = Vec::new();
        collect_files(&repo_root.join(root), &mut dir_files)?;
        dir_files.sort();
        for file in dir_files {
            if file.extension().and_then(|e| e.to_str()) == Some("md") {
                md_files.push(file);
            }
        }
    }

    for file in md_files {
        let content = fs::read_to_string(&file)
            .map_err(|err| format!("failed to read `{}`: {err}", file.display()))?;
        check_xtask_commands_in_markdown(&file, &content)?;
    }

    Ok(())
}

fn check_xtask_commands_in_markdown(file: &Path, content: &str) -> Result<(), String> {
    let lines: Vec<&str> = content.lines().collect();
    let mut active_fence: Option<(u8, usize)> = None;

    for (line_idx, &line) in lines.iter().enumerate() {
        if let Some((fence_byte, fence_len)) = active_fence {
            if is_closing_fence(line, fence_byte, fence_len) {
                active_fence = None;
                continue;
            }
            let trimmed = line.trim_start();
            if trimmed.starts_with('#') {
                continue;
            }
            for cmd in extract_cargo_xtask_subcommands(trimmed) {
                if !crate::is_valid_xtask_command(cmd) && !contains_nonempty_planned_paren(line) {
                    return Err(format!(
                        "unknown `cargo xtask {cmd}` in fenced code block at `{}:{}` (not a valid TaskCommand)",
                        file.display(),
                        line_idx + 1,
                    ));
                }
            }
            continue;
        }

        if let Some(fence) = parse_opening_fence(line) {
            active_fence = Some(fence);
            continue;
        }

        for (span_start, span_end, span_text) in extract_inline_backtick_spans(line) {
            for cmd in extract_cargo_xtask_subcommands(span_text) {
                if crate::is_valid_xtask_command(cmd) {
                    continue;
                }
                if has_planned_annotation_in_sentence(&lines, line_idx, span_start, span_end) {
                    continue;
                }
                return Err(format!(
                    "unknown `cargo xtask {cmd}` documented at `{}:{}` (not a valid TaskCommand and not annotated `planned (<TASK-ID>)` on the same sentence/line)",
                    file.display(),
                    line_idx + 1,
                ));
            }
        }
    }

    Ok(())
}

pub(super) fn parse_opening_fence(line: &str) -> Option<(u8, usize)> {
    let trimmed = line.trim_start();
    let first = *trimmed.as_bytes().first()?;
    if first != b'`' && first != b'~' {
        return None;
    }
    let count = trimmed.bytes().take_while(|&b| b == first).count();
    (count >= 3).then_some((first, count))
}

pub(super) fn is_closing_fence(line: &str, fence_byte: u8, min_len: usize) -> bool {
    let trimmed = line.trim();
    let count = trimmed.bytes().take_while(|&b| b == fence_byte).count();
    count >= min_len && count == trimmed.len()
}

fn extract_inline_backtick_spans(line: &str) -> Vec<(usize, usize, &str)> {
    let bytes = line.as_bytes();
    let len = bytes.len();
    let mut spans = Vec::new();
    let mut i = 0;

    while i < len {
        if bytes[i] != b'`' {
            i += 1;
            continue;
        }
        let tick_start = i;
        while i < len && bytes[i] == b'`' {
            i += 1;
        }
        let tick_len = i - tick_start;
        let content_start = i;

        let mut j = content_start;
        let mut found_close = None;
        while j < len {
            if bytes[j] != b'`' {
                j += 1;
                continue;
            }
            let close_start = j;
            while j < len && bytes[j] == b'`' {
                j += 1;
            }
            if j - close_start == tick_len {
                found_close = Some((close_start, j));
                break;
            }
        }

        if let Some((close_start, close_end)) = found_close {
            spans.push((tick_start, close_end, &line[content_start..close_start]));
            i = close_end;
        }
    }

    spans
}

fn extract_cargo_xtask_subcommands(text: &str) -> Vec<&str> {
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut cmds = Vec::new();
    let mut idx = 0;

    while idx < len {
        let Some(rel) = text[idx..].find("cargo") else {
            break;
        };
        let cargo_start = idx + rel;
        let cargo_end = cargo_start + "cargo".len();
        let prev_ok = cargo_start == 0
            || bytes[cargo_start - 1].is_ascii_whitespace()
            || matches!(bytes[cargo_start - 1], b';' | b'&' | b'|' | b'(' | b',');
        idx = cargo_end;
        if !prev_ok || cargo_end >= len || !bytes[cargo_end].is_ascii_whitespace() {
            continue;
        }

        let mut cur = cargo_end;
        while cur < len && matches!(bytes[cur], b' ' | b'\t') {
            cur += 1;
        }
        if !text[cur..].starts_with("xtask") {
            continue;
        }
        let xtask_end = cur + "xtask".len();
        if xtask_end < len && !bytes[xtask_end].is_ascii_whitespace() {
            continue;
        }

        let mut sub_start = xtask_end;
        while sub_start < len && matches!(bytes[sub_start], b' ' | b'\t') {
            sub_start += 1;
        }
        if sub_start >= len {
            continue;
        }
        let mut sub_end = sub_start;
        while sub_end < len && !bytes[sub_end].is_ascii_whitespace() {
            sub_end += 1;
        }
        let raw_token = text[sub_start..sub_end].trim_end_matches([';', ',', ')', ']', '.']);
        if raw_token.is_empty()
            || raw_token.starts_with('-')
            || (raw_token.starts_with('<') && raw_token.ends_with('>'))
        {
            continue;
        }
        cmds.push(raw_token);
        idx = sub_end;
    }

    cmds
}

fn is_clause_boundary_after(bytes: &[u8], pos: usize) -> bool {
    match bytes[pos] {
        b'|' => true,
        b'.' | b';' | b'!' | b'?' => pos + 1 == bytes.len() || bytes[pos + 1].is_ascii_whitespace(),
        _ => false,
    }
}

fn is_markdown_block_break(line: &str) -> bool {
    let trimmed = line.trim_start();
    trimmed.is_empty()
        || trimmed.starts_with('#')
        || trimmed.starts_with('|')
        || parse_opening_fence(line).is_some()
}

pub(super) fn starts_markdown_list_item(line: &str) -> bool {
    let trimmed = line.trim_start();
    if trimmed.starts_with("- ") || trimmed.starts_with("* ") || trimmed.starts_with("+ ") {
        return true;
    }
    let digits = trimmed.bytes().take_while(u8::is_ascii_digit).count();
    digits > 0
        && trimmed.as_bytes().get(digits) == Some(&b'.')
        && trimmed.as_bytes().get(digits + 1) == Some(&b' ')
}

fn has_planned_annotation_in_sentence(
    lines: &[&str],
    line_idx: usize,
    span_start: usize,
    span_end: usize,
) -> bool {
    let line = lines[line_idx];
    let bytes = line.as_bytes();

    let mut prefix_start = 0usize;
    let mut p = span_start;
    while p > 0 {
        p -= 1;
        if is_clause_boundary_after(bytes, p) {
            prefix_start = p + 1;
            break;
        }
    }

    let mut suffix_end = bytes.len();
    for (q, _) in bytes.iter().enumerate().skip(span_end) {
        if is_clause_boundary_after(bytes, q) {
            suffix_end = q + 1;
            break;
        }
    }

    let mut parts: Vec<&str> = Vec::new();

    if prefix_start == 0 && !line.trim_start().starts_with('|') && !starts_markdown_list_item(line)
    {
        let mut back_parts: Vec<&str> = Vec::new();
        let mut cur = line_idx;
        while cur > 0 {
            cur -= 1;
            let prev = lines[cur];
            if is_markdown_block_break(prev) {
                break;
            }
            let prev_trimmed = prev.trim_end();
            if prev_trimmed.ends_with(['.', ';', '!', '?']) {
                break;
            }
            let prev_bytes = prev.as_bytes();
            let mut cut = 0usize;
            for q in (0..prev_bytes.len()).rev() {
                if is_clause_boundary_after(prev_bytes, q) {
                    cut = q + 1;
                    break;
                }
            }
            back_parts.push(&prev[cut..]);
            if cut > 0 || starts_markdown_list_item(prev) {
                break;
            }
        }
        back_parts.reverse();
        parts.extend(back_parts);
    }

    parts.push(&line[prefix_start..suffix_end]);

    if suffix_end == bytes.len()
        && !line.trim_start().starts_with('|')
        && !line.trim_end().ends_with(['.', ';', '!', '?'])
    {
        let mut cur = line_idx + 1;
        while cur < lines.len() {
            let next = lines[cur];
            if is_markdown_block_break(next) || starts_markdown_list_item(next) {
                break;
            }
            let next_bytes = next.as_bytes();
            let mut cut = next_bytes.len();
            for q in 0..next_bytes.len() {
                if is_clause_boundary_after(next_bytes, q) {
                    cut = q + 1;
                    break;
                }
            }
            parts.push(&next[..cut]);
            if cut < next_bytes.len() || next.trim_end().ends_with(['.', ';', '!', '?']) {
                break;
            }
            cur += 1;
        }
    }

    let sentence = parts.join(" ");
    contains_nonempty_planned_paren(&sentence)
}

fn contains_nonempty_planned_paren(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    let mut rest = lower.as_str();
    while let Some(pos) = rest.find("planned (") {
        let after_open = &rest[pos + "planned (".len()..];
        if let Some(close) = after_open.find(')') {
            let inside = after_open[..close].trim().trim_matches('`').trim();
            if !inside.is_empty() {
                return true;
            }
        }
        rest = after_open;
    }
    false
}
