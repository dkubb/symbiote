use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use proptest::prelude::*;

use super::{
    check_xtask_command_doc_parity, check_xtask_commands_in_markdown,
    contains_nonempty_planned_paren, extract_cargo_xtask_subcommands,
    extract_inline_backtick_spans, has_planned_annotation_in_sentence, is_closing_fence,
    is_markdown_separator_cell, parse_opening_fence, starts_markdown_list_item,
};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

struct PropTempDir {
    path: PathBuf,
}

impl PropTempDir {
    fn new(label: &str) -> Result<Self, String> {
        let base = std::env::temp_dir();
        let pid = std::process::id();
        for _ in 0..64 {
            let id = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = base.join(format!("symbiote-prop-xtaskdocs-{label}-{pid}-{id}"));
            match fs::create_dir(&path) {
                Ok(()) => return Ok(Self { path }),
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                Err(err) => return Err(format!("create_dir failed: {err}")),
            }
        }
        Err("exhausted temp dir attempts".to_owned())
    }

    fn write(&self, rel: &str, bytes: &[u8]) -> Result<(), String> {
        let target = self.path.join(rel);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).map_err(|err| format!("create_dir_all failed: {err}"))?;
        }
        fs::write(&target, bytes).map_err(|err| format!("write failed: {err}"))
    }
}

impl Drop for PropTempDir {
    fn drop(&mut self) {
        drop(fs::remove_dir_all(&self.path));
    }
}

proptest! {
    #[test]
    fn fence_parsers_and_separator_cells_obey_markdown_rules(
        fence_byte in prop_oneof![Just(b'`'), Just(b'~')],
        count in 1usize..7,
        info in "[a-z]{0,6}",
        dash_count in 1usize..12,
        left_colon in any::<bool>(),
        right_colon in any::<bool>(),
    ) {
        let ch = char::from(fence_byte);
        let fence_str: String = std::iter::repeat_n(ch, count).collect();
        let opening = format!("  {fence_str}{info}");
        let parsed = parse_opening_fence(&opening);
        if count >= 3 {
            prop_assert_eq!(parsed, Some((fence_byte, count)));
            let padded_close = format!("  {fence_str}  ");
            let trailing_close = format!("{fence_str}extra");
            prop_assert!(is_closing_fence(&padded_close, fence_byte, count));
            prop_assert!(!is_closing_fence(&trailing_close, fence_byte, count));
            let shorter: String = std::iter::repeat_n(ch, count - 1).collect();
            prop_assert!(!is_closing_fence(&shorter, fence_byte, count));
        } else {
            prop_assert_eq!(parsed, None);
        }
        prop_assert_eq!(parse_opening_fence(""), None);
        prop_assert_eq!(parse_opening_fence("plain text"), None);

        let mut cell = String::new();
        if left_colon {
            cell.push(':');
        }
        for _ in 0..dash_count {
            cell.push('-');
        }
        if right_colon {
            cell.push(':');
        }
        prop_assert!(is_markdown_separator_cell(&cell));
        prop_assert!(!is_markdown_separator_cell("not-a-separator"));
    }

    #[test]
    fn inline_backtick_and_subcommand_extractors_handle_nesting_and_punctuation(
        cmd in "[a-z][a-z0-9-]{1,10}",
        punct in prop_oneof![Just(""), Just(";"), Just(","), Just(")"), Just("]"), Just(".")],
    ) {
        let single = format!("run `cargo xtask {cmd}{punct}` now");
        let spans = extract_inline_backtick_spans(&single);
        prop_assert_eq!(spans.len(), 1);
        prop_assert_eq!(extract_cargo_xtask_subcommands(spans[0].2), vec![cmd.as_str()]);

        let double = format!("use ``cargo xtask `inner` {cmd}`` and `unclosed");
        let double_spans = extract_inline_backtick_spans(&double);
        prop_assert_eq!(double_spans.len(), 1);
        prop_assert!(double_spans[0].2.contains("`inner`"));

        // Spans ending directly at EOL and trailing lone backtick exercise EOL bounds.
        let at_eol = format!("`cargo xtask {cmd}`");
        prop_assert_eq!(extract_inline_backtick_spans(&at_eol).len(), 1);
        prop_assert!(extract_inline_backtick_spans("trailing `").is_empty());

        // Flags, placeholders, and empty tokens after trimming are ignored; unclosed `<` is kept.
        prop_assert!(extract_cargo_xtask_subcommands("cargo xtask --help").is_empty());
        prop_assert!(extract_cargo_xtask_subcommands("cargo xtask <cmd>").is_empty());
        prop_assert!(extract_cargo_xtask_subcommands("cargo xtask ;").is_empty());
        prop_assert_eq!(extract_cargo_xtask_subcommands("cargo xtask <unclosed"), vec!["<unclosed"]);
    }

    #[test]
    fn list_item_and_planned_paren_classifiers_match_grammar(
        task_id in "[A-Z0-9-]{1,10}",
        bullet in prop_oneof![Just("- "), Just("* "), Just("+ "), Just("12. ")],
        wrapped_ticks in any::<bool>(),
    ) {
        let item = format!("  {bullet}item");
        prop_assert!(starts_markdown_list_item(&item));
        prop_assert!(!starts_markdown_list_item("plain line"));

        let planned = if wrapped_ticks {
            format!("Planned (`{task_id}`)")
        } else {
            format!("planned ({task_id})")
        };
        prop_assert!(contains_nonempty_planned_paren(&planned));
        prop_assert!(!contains_nonempty_planned_paren("planned (   )"));
        prop_assert!(!contains_nonempty_planned_paren("planned (``)"));
        prop_assert!(!contains_nonempty_planned_paren("no annotation here"));
    }

    #[test]
    fn planned_annotation_sentence_boundary_scanning_handles_multiline_and_blocks(
        unknown_cmd in "future-[a-z]{3,8}",
        task_id in "T-[A-Z]{2,6}",
    ) {
        let span = format!("`cargo xtask {unknown_cmd}`");

        // Backward continuation across wrapped lines + stopping at list item.
        let back_lines = [
            format!("- Planned ({task_id}) introduces"),
            "wrapped prose before".to_owned(),
            format!("running {span}."),
        ];
        let back_refs: Vec<&str> = back_lines.iter().map(String::as_str).collect();
        let start = back_refs[2].find('`').unwrap_or(0);
        let end = start + span.len();
        prop_assert!(has_planned_annotation_in_sentence(&back_refs, 2, start, end));

        // Backward stop at sentence punctuation on previous line blocks leakage.
        let prev_punct = [
            format!("Planned ({task_id})."),
            format!("Then {span} runs"),
        ];
        let prev_refs: Vec<&str> = prev_punct.iter().map(String::as_str).collect();
        let s2 = prev_refs[1].find('`').unwrap_or(0);
        prop_assert!(!has_planned_annotation_in_sentence(&prev_refs, 1, s2, s2 + span.len()));

        // Backward stop at mid-line clause boundary on previous line.
        let prev_mid = [
            format!("Old sentence; planned ({task_id}) continues"),
            format!("with {span} today"),
        ];
        let prev_mid_refs: Vec<&str> = prev_mid.iter().map(String::as_str).collect();
        let s3 = prev_mid_refs[1].find('`').unwrap_or(0);
        prop_assert!(has_planned_annotation_in_sentence(&prev_mid_refs, 1, s3, s3 + span.len()));

        // Backward stop at markdown block break (heading).
        let block_break = [
            format!("# Planned ({task_id})"),
            format!("Run {span}"),
        ];
        let bb_refs: Vec<&str> = block_break.iter().map(String::as_str).collect();
        let s4 = bb_refs[1].find('`').unwrap_or(0);
        prop_assert!(!has_planned_annotation_in_sentence(&bb_refs, 1, s4, s4 + span.len()));

        // Forward continuation across wrapped lines until clause boundary.
        let fwd_lines = [
            format!("Run {span} in CI"),
            "with extra details".to_owned(),
            format!("is planned ({task_id}); next clause"),
        ];
        let fwd_refs: Vec<&str> = fwd_lines.iter().map(String::as_str).collect();
        let s5 = fwd_refs[0].find('`').unwrap_or(0);
        prop_assert!(has_planned_annotation_in_sentence(&fwd_refs, 0, s5, s5 + span.len()));

        // Forward stop at list item or block breaks (blank, table, fence) blocks leakage.
        let fwd_block = [
            format!("Run {span} soon"),
            format!("- planned ({task_id})"),
        ];
        let fb_refs: Vec<&str> = fwd_block.iter().map(String::as_str).collect();
        let s6 = fb_refs[0].find('`').unwrap_or(0);
        prop_assert!(!has_planned_annotation_in_sentence(&fb_refs, 0, s6, s6 + span.len()));

        let fwd_blank = [format!("Run {span} soon"), String::new(), format!("planned ({task_id})")];
        let fbl_refs: Vec<&str> = fwd_blank.iter().map(String::as_str).collect();
        let s6b = fbl_refs[0].find('`').unwrap_or(0);
        prop_assert!(!has_planned_annotation_in_sentence(&fbl_refs, 0, s6b, s6b + span.len()));

        let fwd_table = [format!("Run {span} soon"), format!("| planned ({task_id}) |")];
        let ft_refs: Vec<&str> = fwd_table.iter().map(String::as_str).collect();
        let s6t = ft_refs[0].find('`').unwrap_or(0);
        prop_assert!(!has_planned_annotation_in_sentence(&ft_refs, 0, s6t, s6t + span.len()));

        let fwd_fence = [format!("Run {span} soon"), "```".to_owned(), format!("planned ({task_id})")];
        let ff_refs: Vec<&str> = fwd_fence.iter().map(String::as_str).collect();
        let s6f = ff_refs[0].find('`').unwrap_or(0);
        prop_assert!(!has_planned_annotation_in_sentence(&ff_refs, 0, s6f, s6f + span.len()));

        // Forward continuation ending with terminal punctuation on next line stops cleanly.
        let fwd_term = [
            format!("Run {span} soon"),
            format!("as planned ({task_id})."),
            "unrelated follow-up".to_owned(),
        ];
        let fterm_refs: Vec<&str> = fwd_term.iter().map(String::as_str).collect();
        let s6p = fterm_refs[0].find('`').unwrap_or(0);
        prop_assert!(has_planned_annotation_in_sentence(&fterm_refs, 0, s6p, s6p + span.len()));

        // List item on the current line does not scan backward into previous lines.
        let list_cur = [format!("Planned ({task_id})"), format!("- {span}")];
        let lc_refs: Vec<&str> = list_cur.iter().map(String::as_str).collect();
        let slc = lc_refs[1].find('`').unwrap_or(0);
        prop_assert!(!has_planned_annotation_in_sentence(&lc_refs, 1, slc, slc + span.len()));

        // Same-line clause boundaries (`|` table cell and `. ` sentence boundary) isolate clauses.
        let table_line = format!("| {span} | planned ({task_id}) |");
        let table_refs = vec![table_line.as_str()];
        let s7 = table_line.find('`').unwrap_or(0);
        prop_assert!(!has_planned_annotation_in_sentence(&table_refs, 0, s7, s7 + span.len()));

        let same_cell = format!("| {span} planned ({task_id}) |");
        let sc_refs = vec![same_cell.as_str()];
        let s8 = same_cell.find('`').unwrap_or(0);
        prop_assert!(has_planned_annotation_in_sentence(&sc_refs, 0, s8, s8 + span.len()));

        // Mid-word period (not followed by whitespace) does not split clause.
        let mid_dot = format!("See v1.0 for {span} planned ({task_id})");
        let md_refs = vec![mid_dot.as_str()];
        let s9 = mid_dot.find('`').unwrap_or(0);
        prop_assert!(has_planned_annotation_in_sentence(&md_refs, 0, s9, s9 + span.len()));
    }

    #[test]
    fn markdown_checker_accepts_valid_and_planned_commands_and_rejects_unplanned(
        unknown_cmd in "bogus-[a-z]{3,8}",
        task_id in "T-[A-Z]{2,6}",
        in_fence in any::<bool>(),
        is_planned in any::<bool>(),
    ) {
        let body = if in_fence {
            if is_planned {
                format!(
                    "```bash\n# cargo xtask {unknown_cmd}\ncargo xtask verify\ncargo xtask {unknown_cmd} # planned ({task_id})\n```\n"
                )
            } else {
                format!("```bash\ncargo xtask {unknown_cmd}\n```\n")
            }
        } else if is_planned {
            format!("Run `cargo xtask verify` and `cargo xtask {unknown_cmd}` (planned ({task_id})).\n")
        } else {
            format!("Run `cargo xtask verify` and `cargo xtask {unknown_cmd}`.\n")
        };
        let res = check_xtask_commands_in_markdown(Path::new("docs/sample.md"), &body);
        prop_assert_eq!(res.is_ok(), is_planned);
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(4))]

    #[test]
    fn check_xtask_command_doc_parity_scans_agents_and_doc_trees(
        unknown_cmd in "missing-[a-z]{3,7}",
    ) {
        let dir = PropTempDir::new("parity").map_err(TestCaseError::fail)?;
        dir.write("docs/guide.md", b"Run `cargo xtask check`.\n").map_err(TestCaseError::fail)?;
        dir.write("docs/ignored.txt", format!("`cargo xtask {unknown_cmd}`\n").as_bytes())
            .map_err(TestCaseError::fail)?;
        dir.write("spec/s.md", b"Run `cargo xtask verify`.\n").map_err(TestCaseError::fail)?;
        dir.write("skills/s.md", b"Run `cargo xtask test`.\n").map_err(TestCaseError::fail)?;

        // Passes both without AGENTS.md and with valid AGENTS.md.
        prop_assert!(check_xtask_command_doc_parity(&dir.path).is_ok());
        dir.write("AGENTS.md", b"Use `cargo xtask ci`.\n").map_err(TestCaseError::fail)?;
        prop_assert!(check_xtask_command_doc_parity(&dir.path).is_ok());

        // Unknown command fails parity check.
        dir.write("docs/unknown.md", format!("Run `cargo xtask {unknown_cmd}`.\n").as_bytes())
            .map_err(TestCaseError::fail)?;
        prop_assert!(check_xtask_command_doc_parity(&dir.path).is_err());
        drop(fs::remove_file(dir.path.join("docs/unknown.md")));

        // Invalid UTF-8 markdown triggers read error.
        dir.write("docs/bad.md", &[0xff, 0xfe]).map_err(TestCaseError::fail)?;
        prop_assert!(check_xtask_command_doc_parity(&dir.path).is_err());
        drop(fs::remove_file(dir.path.join("docs/bad.md")));

        // Non-directory file at `docs` fails collect_files cleanly.
        drop(fs::remove_dir_all(dir.path.join("docs")));
        dir.write("docs", b"not a dir").map_err(TestCaseError::fail)?;
        prop_assert!(check_xtask_command_doc_parity(&dir.path).is_err());
    }
}
