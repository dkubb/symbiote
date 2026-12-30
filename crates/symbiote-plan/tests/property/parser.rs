use alloc::format;
use alloc::string::String;

use proptest::prelude::*;

use symbiote_plan::{
    PlanParseError, TaskAssignee, TaskBranch, TaskGraph, TaskStatus, TaskWorktreePath,
};

proptest! {
    #[test]
    fn single_quoted_titles_round_trip_through_parser(
        raw_title in "[a-zA-Z0-9 '_-]{1,40}"
    ) {
        let trimmed = raw_title.trim_ascii();
        if !trimmed.is_empty() {
            let escaped = trimmed.replace('\'', "''");
            let yaml = format!(
                "tasks:\n- id: T-1\n  title: '{escaped}'\n  status: pending\n"
            );
            let parsed = yaml.parse::<TaskGraph>();
            prop_assert!(parsed.is_ok());
            if let Ok(graph) = parsed {
                prop_assert_eq!(graph.len(), 1);
                prop_assert_eq!(graph.tasks()[0].title().as_str(), trimmed);
                prop_assert_eq!(graph.tasks()[0].status(), TaskStatus::Pending);
            }
        }
    }

    #[test]
    fn arbitrary_garbage_never_panics_parser(raw in any::<String>()) {
        drop(raw.parse::<TaskGraph>());
    }

    #[test]
    fn raw_unicode_line_separators_after_comment_always_fail_closed(
        sep_idx in 0usize..3,
        comment in "[a-z0-9 _-]{0,20}",
    ) {
        const SEPS: [char; 3] = ['\u{0085}', '\u{2028}', '\u{2029}'];
        let sep = SEPS[sep_idx];
        let yaml = format!(
            "tasks:\n- id: A\n  title: Build\n  status: error\n- id: B\n  title: Publish\n  status: pending # {comment}{sep}  depends_on: [A]\n"
        );
        let is_syntax_err = matches!(
            yaml.parse::<TaskGraph>(),
            Err(PlanParseError::YamlSyntax { line: 7, .. })
        );
        prop_assert!(is_syntax_err);
    }

    #[test]
    fn yaml_null_tokens_match_omission_while_quoted_tokens_preserve_text(
        token_idx in 0usize..4,
        quoted in any::<bool>(),
    ) {
        const NULL_TOKENS: [&str; 4] = ["~", "null", "Null", "NULL"];
        let token = NULL_TOKENS[token_idx];
        let rendered = if quoted {
            format!("\"{token}\"")
        } else {
            String::from(token)
        };
        let yaml = format!(
            "tasks:\n- id: A\n  title: Build\n  status: pending\n  git_branch: {rendered}\n  git_worktree_path: {rendered}\n  assignee: {rendered}\n"
        );
        let parsed = yaml.parse::<TaskGraph>();
        prop_assert!(parsed.is_ok());
        if let Ok(graph) = parsed {
            let task = &graph.tasks()[0];
            if quoted {
                prop_assert_eq!(
                    task.git_branch().map(TaskBranch::as_str),
                    Some(token)
                );
                prop_assert_eq!(
                    task.git_worktree_path().map(TaskWorktreePath::as_str),
                    Some(token)
                );
                prop_assert_eq!(
                    task.assignee().map(TaskAssignee::as_str),
                    Some(token)
                );
            } else {
                prop_assert_eq!(task.git_branch(), None);
                prop_assert_eq!(task.git_worktree_path(), None);
                prop_assert_eq!(task.assignee(), None);
            }
        }
    }

    #[test]
    fn leading_bom_round_trips_while_double_bom_fails_closed(
        id_num in 1u16..500,
    ) {
        let body = format!("tasks:\n- id: T-{id_num}\n  title: Task {id_num}\n  status: pending\n");
        let single_bom = format!("\u{FEFF}{body}");
        let double_bom = format!("\u{FEFF}\u{FEFF}{body}");
        let plain = body.parse::<TaskGraph>();
        let with_bom = single_bom.parse::<TaskGraph>();
        prop_assert!(plain.is_ok());
        prop_assert_eq!(with_bom, plain);
        prop_assert!(double_bom.parse::<TaskGraph>().is_err());
    }

    #[test]
    fn multiline_flow_depends_on_matches_block_sequence(
        dep_count in 1usize..=6,
        next_line_opener in any::<bool>(),
        trailing_comma in any::<bool>(),
        use_escaped_quote in any::<bool>(),
    ) {
        use core::fmt::Write as _;

        let mut prefix = String::from("tasks:\n");
        let mut ids = alloc::vec::Vec::new();
        for i in 0..dep_count {
            let id = format!("T-{i}");
            let _ = writeln!(prefix, "- id: {id}\n  title: Dep {i}\n  status: pending");
            ids.push(id);
        }

        let mut block_yaml = prefix.clone();
        block_yaml.push_str("- id: T-JOIN\n  title: Join\n  status: pending\n  depends_on:\n");
        for id in &ids {
            let _ = writeln!(block_yaml, "    - {id}");
        }

        let mut flow_yaml = prefix;
        flow_yaml.push_str("- id: T-JOIN\n  title: Join\n  status: pending\n  depends_on:");
        if next_line_opener {
            flow_yaml.push_str("\n    [\n");
        } else {
            flow_yaml.push_str(" [\n");
        }
        for (idx, id) in ids.iter().enumerate() {
            let is_last = idx + 1 == ids.len();
            let comma = if !is_last || trailing_comma { "," } else { "" };
            if use_escaped_quote && idx == 0 {
                let _ = writeln!(flow_yaml, "      \"T-\\\n        {idx}\"{comma}");
            } else {
                let _ = writeln!(flow_yaml, "      {id}{comma}");
            }
        }
        flow_yaml.push_str("    ]\n");

        let block_graph = block_yaml.parse::<TaskGraph>();
        let flow_graph = flow_yaml.parse::<TaskGraph>();
        prop_assert!(block_graph.is_ok());
        prop_assert_eq!(flow_graph, block_graph);
    }

    #[test]
    fn multiline_empty_element_reports_exact_physical_line(
        extra_blank_lines in 0usize..5,
    ) {
        let mut yaml = String::from(
            "tasks:\n- id: T-A\n  title: Alpha\n  status: pending\n- id: T-B\n  title: Beta\n  status: pending\n  depends_on: [\n    T-A,\n"
        );
        for _ in 0..extra_blank_lines {
            yaml.push('\n');
        }
        let expected_line = 10 + extra_blank_lines;
        yaml.push_str("    ,\n    T-A]\n");
        let err = yaml.parse::<TaskGraph>();
        let matches_line = matches!(
            err,
            Err(PlanParseError::YamlSyntax { line, .. }) if line == expected_line
        );
        prop_assert!(matches_line);
    }
}

mod parse_plan_yaml {
    use alloc::borrow::ToOwned;
    use alloc::string::{String, ToString};
    use core::fmt::Write as _;

    use proptest::prelude::*;

    use symbiote_plan::{
        MAX_DEPENDS_PER_TASK, MAX_PLAN_TASKS, MAX_PLAN_YAML_BYTES, PlanParseError, PlanYaml,
        TaskDescription, TaskGraph, TaskGraphError, TaskStatus, parse_plan_yaml,
    };

    fn parse_str(raw: &str) -> Result<TaskGraph, PlanParseError> {
        let yaml = PlanYaml::try_new(raw.to_owned())
            .map_err(|err| PlanParseError::InvalidYamlDocument(err.to_string()))?;
        parse_plan_yaml(&yaml)
    }

    proptest! {
        #[test]
        fn decision_block_accepts_complete_triples_and_rejects_missing_fields(
            answer in "[A-Za-z0-9 _.-]{1,32}",
            maker in "[A-Za-z0-9 _.-]{1,24}",
            evidence in "[A-Za-z0-9 _.-]{1,32}",
            omit_idx in 0usize..4,
            trailing_mode in 0usize..3,
        ) {
            let answer_t = answer.trim_ascii();
            let maker_t = maker.trim_ascii();
            let evidence_t = evidence.trim_ascii();
            if !answer_t.is_empty() && !maker_t.is_empty() && !evidence_t.is_empty() {
                let mut yaml = String::from("tasks:\n- id: T-Q\n  title: Decision\n");
                if trailing_mode != 0 {
                    yaml.push_str("  status: completed\n");
                }
                yaml.push_str("  decision:\n");
                if omit_idx != 0 {
                    let _ = writeln!(yaml, "    answer: '{answer_t}'");
                }
                if omit_idx != 1 {
                    let _ = writeln!(yaml, "    decision_maker: '{maker_t}'");
                }
                if omit_idx != 2 {
                    let _ = writeln!(yaml, "    evidence: '{evidence_t}'");
                }
                match trailing_mode {
                    0 => yaml.push_str("  status: completed\n"),
                    1 => yaml.push_str("...\n"),
                    _ => {}
                }
                let parsed = parse_str(&yaml);
                if omit_idx == 3 {
                    prop_assert!(parsed.is_ok());
                    if let Ok(graph) = parsed {
                        prop_assert_eq!(graph.len(), 1);
                        prop_assert_eq!(graph.tasks()[0].status(), TaskStatus::Completed);
                    }
                } else {
                    let is_missing = matches!(
                        parsed,
                        Err(PlanParseError::InvalidFieldValue { field: "decision", .. })
                    );
                    prop_assert!(is_missing);
                }
            }
        }

        #[test]
        fn decision_inline_null_empty_and_malformed_variants_behave_fail_closed(
            mode in 0usize..12,
            extra_indent in 1usize..=4,
        ) {
            let res = match mode {
                0 => parse_str("tasks:\n- id: T-1\n  title: T\n  status: completed\n  decision: {}\n"),
                1 => parse_str("tasks:\n- id: T-1\n  title: T\n  status: completed\n  decision: null\n"),
                2 => parse_str("tasks:\n- id: T-1\n  title: T\n  status: completed\n  decision: ~\n"),
                3 => parse_str("tasks:\n- id: T-1\n  title: T\n  decision:\n  status: completed\n"),
                4 => parse_str("tasks:\n- id: T-1\n  title: T\n  status: completed\n  decision: scalar\n"),
                5 => {
                    let pad = " ".repeat(4 + extra_indent);
                    let raw = alloc::format!(
                        "tasks:\n- id: T-1\n  title: T\n  status: completed\n  decision:\n    answer: ok\n{pad}decision_maker: Dan\n    evidence: note\n"
                    );
                    parse_str(&raw)
                }
                6 => parse_str("tasks:\n- id: T-1\n  title: T\n  status: completed\n  decision:\n\tanswer: ok\n"),
                7 => parse_str("tasks:\n- id: T-1\n  title: T\n  status: completed\n  decision:\n    not-a-mapping\n"),
                8 => parse_str("tasks:\n- id: T-1\n  title: T\n  status: completed\n  decision:\n    answer: ok\n    decision_maker: Dan\n    evidence: note\n    unknown: x\n"),
                9 => parse_str("tasks:\n- id: T-1\n  title: T\n  status: completed\n  decision:\n    answer: a\n    answer: b\n    decision_maker: Dan\n    evidence: note\n"),
                10 => parse_str("tasks:\n- id: T-1\n  title: T\n  status: completed\n  decision:\n    answer: null\n    decision_maker: Dan\n    evidence: note\n"),
                _ => parse_str("tasks:\n- id: T-1\n  title: T\n  status: completed\n  decision:\n    answer: '   '\n    decision_maker: Dan\n    evidence: note\n"),
            };
            if mode <= 3 {
                prop_assert!(res.is_ok());
            } else if mode <= 7 {
                let is_syntax = matches!(res, Err(PlanParseError::YamlSyntax { .. }));
                prop_assert!(is_syntax);
            } else {
                let is_invalid = matches!(
                    res,
                    Err(PlanParseError::InvalidFieldValue { field: "decision", .. })
                );
                prop_assert!(is_invalid);
            }
        }

        #[test]
        fn quoted_65th_depends_on_element_reports_cap_before_trailing_nested_syntax(
            quote_idx in 0usize..3,
            next_line_opener in any::<bool>(),
        ) {
            const QUOTES: [&str; 3] = ["", "'", "\""];
            let q = QUOTES[quote_idx];
            let mut yaml = String::from(
                "tasks:\n- id: T-BIG\n  title: Big\n  status: pending\n  depends_on:",
            );
            if next_line_opener {
                yaml.push_str("\n    [\n");
            } else {
                yaml.push_str(" [\n");
            }
            for idx in 0..MAX_DEPENDS_PER_TASK {
                let _ = writeln!(yaml, "    D-{idx},");
            }
            let _ = writeln!(yaml, "    {q}D-64{q},");
            yaml.push_str("    [nested]\n  ]\n");
            let is_cap_err = matches!(
                parse_str(&yaml),
                Err(PlanParseError::InvalidFieldValue { field: "depends_on", .. })
            );
            prop_assert!(is_cap_err);
        }

        #[test]
        fn raw_control_characters_fail_closed_with_exact_physical_line(
            ctrl_code in prop_oneof![
                0x00u32..=0x08,
                Just(0x0Bu32),
                Just(0x0Cu32),
                0x0Eu32..=0x1F,
                Just(0x7Fu32),
                0x80u32..=0x84,
                0x86u32..=0x9F,
            ],
            extra_blank_lines in 0usize..=4,
        ) {
            let Some(ch) = char::from_u32(ctrl_code) else {
                return Err(TestCaseError::fail("invalid control scalar"));
            };
            let blanks = "\n".repeat(extra_blank_lines);
            let expected_line = 9 + extra_blank_lines;
            let yaml = alloc::format!(
                "tasks:\n- id: T-A\n  title: Alpha\n  status: pending\n- id: T-B\n  title: Beta\n  status: pending\n  depends_on:\n{blanks}    [T-A{ch}]\n"
            );
            let is_expected = matches!(
                parse_str(&yaml),
                Err(PlanParseError::YamlSyntax { line, .. }) if line == expected_line
            );
            prop_assert!(is_expected);
        }

        #[test]
        fn document_structure_line_endings_and_task_schema_invariants_hold(
            eol_idx in 0usize..3,
            with_doc_start in any::<bool>(),
            with_doc_end in any::<bool>(),
            use_block_dash in any::<bool>(),
            oid_len_64 in any::<bool>(),
            id_num in 1u16..200,
        ) {
            let eol = ["\n", "\r\n", "\r"][eol_idx];
            let oid = if oid_len_64 {
                "0123456789abcdef".repeat(4)
            } else {
                "0123456789abcdef0123456789abcdef01234567".to_owned()
            };
            let mut doc = String::new();
            if with_doc_start {
                doc.push_str("--- # start comment");
                doc.push_str(eol);
            }
            doc.push_str("tasks:");
            doc.push_str(eol);
            if use_block_dash {
                let _ = write!(
                    doc,
                    "- # inline comment{eol}  id: T-{id_num}{eol}  title: Title {id_num}{eol}  status: active{eol}"
                );
            } else {
                let _ = write!(
                    doc,
                    "- id: T-{id_num}{eol}  title: Title {id_num}{eol}  status: active{eol}"
                );
            }
            let _ = write!(
                doc,
                "  description: Some desc{eol}  git_branch: dkubb/add/t-{id_num}{eol}  git_worktree_path: /tmp/wt-{id_num}{eol}  assignee: agent-{id_num}{eol}  error: err note{eol}  evidence: ev note{eol}  evidence_waived: waiver{eol}  git_base_revision: {oid}{eol}  git_head_revision: {oid}{eol}"
            );
            if with_doc_end {
                doc.push_str("... # end comment");
                doc.push_str(eol);
            }

            let yaml_obj = PlanYaml::try_new(doc.clone());
            prop_assert!(yaml_obj.is_ok());
            if let Ok(yaml_obj) = yaml_obj {
                let parsed = TaskGraph::from_yaml(&yaml_obj);
                prop_assert!(parsed.is_ok());
                let via_from_str = doc.parse::<TaskGraph>();
                prop_assert_eq!(&via_from_str, &parsed);
                if let Ok(g) = parsed {
                    prop_assert_eq!(g.len(), 1);
                    let t = &g.tasks()[0];
                    prop_assert_eq!(t.status(), TaskStatus::Active);
                    prop_assert!(t.description().is_some());
                    prop_assert!(t.git_branch().is_some());
                    prop_assert!(t.git_worktree_path().is_some());
                    prop_assert!(t.assignee().is_some());
                }
            }

            // Empty tasks forms: `tasks: []`, `tasks:\n`, `tasks:\n...\n`.
            for empty_doc in ["tasks: []\n", "tasks:\n", "tasks:\n...\n"] {
                let parsed = parse_str(empty_doc);
                prop_assert!(parsed.is_ok_and(|g| g.is_empty()));
            }

            // Top-level & document structural errors:
            prop_assert!(parse_str("tasks:\n- id:\tT-1\n  title:\tHi\n  status:\tpending\n").is_ok());
            assert!(matches!("".parse::<TaskGraph>(), Err(PlanParseError::InvalidYamlDocument(_))));
            assert!(matches!(parse_str("# only comment\n"), Err(PlanParseError::MissingTasksSection)));
            assert!(matches!(parse_str("\ttasks: []\n"), Err(PlanParseError::YamlSyntax { .. })));
            assert!(matches!(parse_str("  tasks: []\n"), Err(PlanParseError::YamlSyntax { .. })));
            assert!(matches!(parse_str("other: []\n"), Err(PlanParseError::UnknownTopLevelKey { .. })));
            assert!(matches!(parse_str("tasks: scalar\n"), Err(PlanParseError::YamlSyntax { .. })));
            assert!(matches!(parse_str("tasks:\nnot-a-dash\n"), Err(PlanParseError::YamlSyntax { .. })));
            assert!(matches!(parse_str("tasks:\n  not-a-dash\n"), Err(PlanParseError::YamlSyntax { .. })));
            assert!(matches!(parse_str("tasks:\nfoo:bar\n"), Err(PlanParseError::YamlSyntax { .. })));
            assert!(matches!(parse_str("tasks:\n-x: 1\n"), Err(PlanParseError::UnknownTopLevelKey { .. })));
            assert!(matches!(parse_str("tasks:\ntasks: []\n"), Err(PlanParseError::DuplicateTopLevelKey { .. })));
            assert!(matches!(parse_str("tasks:\nother: 1\n"), Err(PlanParseError::UnknownTopLevelKey { .. })));
            assert!(matches!(parse_str("tasks: []\ntasks: []\n"), Err(PlanParseError::DuplicateTopLevelKey { .. })));
            assert!(matches!(parse_str("tasks: []\nother: []\n"), Err(PlanParseError::UnknownTopLevelKey { .. })));
            assert!(matches!(parse_str("tasks: []\n\textra: 1\n"), Err(PlanParseError::YamlSyntax { .. })));
            assert!(matches!(parse_str("tasks: []\n  indented\n"), Err(PlanParseError::YamlSyntax { .. })));
            assert!(matches!(parse_str("tasks:\n  - id: T-1\n    title: T\n    status: pending\nother: 1\n"), Err(PlanParseError::UnknownTopLevelKey { .. })));
            assert!(matches!(parse_str("tasks:\n- id: A\n  title: A\n  status: pending\n  indented-not-kv\n"), Err(PlanParseError::YamlSyntax { .. })));
            assert!(matches!(parse_str("tasks:\n- id: A\n  title: A\n  status: pending\n...bad\n"), Err(PlanParseError::YamlSyntax { .. })));

            // Task mapping errors: missing required fields, unknown/duplicate fields, bad k:v, inconsistent indent, tabs.
            assert!(matches!(parse_str("tasks:\n- title: A\n  status: pending\n"), Err(PlanParseError::MissingRequiredField { field: "id", .. })));
            assert!(matches!(parse_str("tasks:\n- id: A\n  status: pending\n"), Err(PlanParseError::MissingRequiredField { field: "title", .. })));
            assert!(matches!(parse_str("tasks:\n- id: A\n  title: A\n"), Err(PlanParseError::MissingRequiredField { field: "status", .. })));
            assert!(matches!(parse_str("tasks:\n- id: A\n  title: A\n  status: pending\n  bogus: 1\n"), Err(PlanParseError::UnknownTaskField { .. })));
            assert!(matches!(parse_str("tasks:\n- id: A\n  id: B\n  title: A\n  status: pending\n"), Err(PlanParseError::DuplicateField { .. })));
            assert!(matches!(parse_str("tasks:\n- : value\n"), Err(PlanParseError::YamlSyntax { .. })));
            assert!(matches!(parse_str("tasks:\n- id:A\n"), Err(PlanParseError::YamlSyntax { .. })));
            assert!(matches!(parse_str("tasks:\n-\tid: A\n"), Err(PlanParseError::YamlSyntax { .. })));
            assert!(matches!(parse_str("tasks:\n- id: 'A'\n\ttitle: A\n"), Err(PlanParseError::YamlSyntax { .. })));
            assert!(matches!(parse_str("tasks:\n- id: 'A'\n   title: A\n"), Err(PlanParseError::YamlSyntax { .. })));
            assert!(matches!(parse_str("tasks:\n- id: A\n  title: A\n  status: pending\n  decision:\n    answer: 'Yes'\n     decision_maker: Dan\n"), Err(PlanParseError::YamlSyntax { .. })));
            assert!(matches!(parse_str("tasks:\n\t- id: A\n"), Err(PlanParseError::YamlSyntax { .. })));
            assert!(matches!(parse_str("tasks:\n- id: A\n  title: A\n  status: pending\n  id: null\n"), Err(PlanParseError::DuplicateField { .. })));

            // Invalid domain values on required & optional fields:
            assert!(matches!(parse_str("tasks:\n- id: null\n  title: A\n  status: pending\n"), Err(PlanParseError::InvalidFieldValue { field: "id", .. })));
            assert!(matches!(parse_str("tasks:\n- id: 'bad id'\n  title: A\n  status: pending\n"), Err(PlanParseError::InvalidFieldValue { field: "id", .. })));
            assert!(matches!(parse_str("tasks:\n- id: A\n  title: '   '\n  status: pending\n"), Err(PlanParseError::InvalidFieldValue { field: "title", .. })));
            assert!(matches!(parse_str("tasks:\n- id: A\n  title: A\n  status: null\n"), Err(PlanParseError::InvalidFieldValue { field: "status", .. })));
            assert!(matches!(parse_str("tasks:\n- id: A\n  title: A\n  status: bogus\n"), Err(PlanParseError::InvalidFieldValue { field: "status", .. })));
            assert!(matches!(parse_str("tasks:\n- id: A\n  title: A\n  status: pending\n  description: '   '\n"), Err(PlanParseError::InvalidFieldValue { field: "description", .. })));
            assert!(matches!(parse_str("tasks:\n- id: A\n  title: A\n  status: pending\n  git_branch: '   '\n"), Err(PlanParseError::InvalidFieldValue { field: "git_branch", .. })));
            assert!(matches!(parse_str("tasks:\n- id: A\n  title: A\n  status: pending\n  git_worktree_path: '   '\n"), Err(PlanParseError::InvalidFieldValue { field: "git_worktree_path", .. })));
            assert!(matches!(parse_str("tasks:\n- id: A\n  title: A\n  status: pending\n  assignee: '   '\n"), Err(PlanParseError::InvalidFieldValue { field: "assignee", .. })));
            assert!(matches!(parse_str("tasks:\n- id: A\n  title: A\n  status: pending\n  error: '   '\n"), Err(PlanParseError::InvalidFieldValue { field: "error", .. })));
            assert!(matches!(parse_str("tasks:\n- id: A\n  title: A\n  status: pending\n  git_base_revision: not-a-sha\n"), Err(PlanParseError::InvalidFieldValue { field: "git_base_revision", .. })));
            assert!(matches!(parse_str("tasks:\n- id: A\n  title: A\n  status: pending\n  git_head_revision: 0123456789abcdef0123456789abcdef0123456Z\n"), Err(PlanParseError::InvalidFieldValue { field: "git_head_revision", .. })));
        }

        #[test]
        fn plain_quoted_and_block_scalars_enforce_yaml_folding_escaping_and_error_laws(
            blank_count in 0usize..=2,
            block_style_idx in 0usize..6,
            word in "[a-zA-Z0-9]{1,8}",
        ) {
            let blanks = "\n".repeat(blank_count);

            // 1) Next-line indented scalar & plain multiline continuation (with 0 and >=1 blanks, inline comment, doc marker stop).
            let plain_yaml = alloc::format!(
                "tasks:\n- id: T-1\n  title:\n    {word}\n  status: pending # comment\n  description:\n    line1\n{blanks}    line2 # stop\n- id: T-2\n  title: Second\n  status: pending\n  description:\n...\n"
            );
            let parsed_plain = parse_str(&plain_yaml);
            prop_assert!(parsed_plain.is_ok());
            if let Ok(g) = parsed_plain {
                prop_assert_eq!(g.len(), 2);
                let expected_desc = if blank_count == 0 {
                    "line1 line2".to_owned()
                } else {
                    alloc::format!("line1{blanks}line2")
                };
                prop_assert_eq!(
                    g.tasks()[0].description().map(TaskDescription::as_str),
                    Some(expected_desc.as_str())
                );
                prop_assert_eq!(g.tasks()[1].description(), None);
            }
            // Plain continuation ending at EOF, `---`, `# comment`, non-ws `:`/`#`, empty-scalar lookahead, and rejections:
            prop_assert!(parse_str("tasks:\n- id: T-1\n  title: a:b C#dev\n  status: pending\n  description: # comment only\n  assignee: bob\n").is_ok());
            prop_assert!(parse_str("tasks:\n- id: T-1\n  title: Hello\n  status: pending\n  description:").is_ok());
            prop_assert!(parse_str("tasks:\n- id: T-1\n  title: Hello\n    world").is_err());
            prop_assert!(
                parse_str("tasks:\n- id: T-1\n  title: Hello\n    world\n  status: pending\n")
                    .is_ok()
            );
            prop_assert!(parse_str("tasks:\n- id: T-1\n  title: Hello\n  status: pending\n  description: start\n    # comment stops plain\n").is_ok());
            prop_assert!(parse_str("tasks:\n- id: T-1\n  title: Hello\n  status: pending\n  description: start\n  git_branch: br\n").is_ok());
            prop_assert!(parse_str("tasks:\n- id: T-1\n  title: Hello\n  status: pending\n  description: start").is_ok());
            for bad_plain in [
                "tasks:\n- id: T-1\n  title: [bad\n  status: pending\n",
                "tasks:\n- id: T-1\n  title: - bad\n  status: pending\n",
                "tasks:\n- id: T-1\n  title: foo: bar\n  status: pending\n",
                "tasks:\n- id: T-1\n  title: foo:\n  status: pending\n",
                "tasks:\n- id: T-1\n  title: foo\n    bar: baz\n  status: pending\n",
                "tasks:\n- id: T-1\n  title: T\n  status: pending\n  description: start\n---\n",
                "tasks:\n- id: T-1\n  title: T\n  status: pending\n  description: start\n\tcont\n",
                "tasks:\n- id: T-1\n  title: T\n  status: pending\n  description:\n---\n",
                "tasks:\n- id: T-1\n  title: T\n  status: pending\n  description:\n\tval\n",
            ] {
                assert!(matches!(parse_str(bad_plain), Err(PlanParseError::YamlSyntax { .. })));
            }

            // 2) Block scalars: |, |-, |+, >, >-, >+, explicit indent, leading/interior/trailing blanks,
            //    more-indented folded lines, tab after base_indent, dedent `#` comment, dedent field, empty block, and error cases!
            let headers = ["|", "|-", "|+", ">", ">-", ">+"];
            let hdr = headers[block_style_idx];
            let block_yaml = alloc::format!(
                "tasks:\n- id: T-1\n  title: T\n  status: pending\n  description: {hdr}\n\n    alpha\n{blanks}    beta\n      indented\n    \twith_tab\n      \n    gamma\n\n  # dedent comment terminates block\n  git_branch: br\n"
            );
            let parsed_block = parse_str(&block_yaml);
            prop_assert!(parsed_block.is_ok());
            // Explicit indent `|2`, dedented non-comment field, and empty block scalar `|`:
            prop_assert!(parse_str("tasks:\n- id: T-1\n  title: T\n  status: pending\n  description: |2\n      lead\n    body\n  assignee: bob\n").is_ok());
            prop_assert!(parse_str("tasks:\n- id: T-1\n  title: T\n  status: pending\n  description: >\n    \n    first\n      more\n\n    after\n").is_ok());
            assert!(matches!(parse_str("tasks:\n- id: T-1\n  title: T\n  status: pending\n  description: |\n"), Err(PlanParseError::InvalidFieldValue { field: "description", .. })));
            for bad_block in [
                "tasks:\n- id: T-1\n  title: T\n  status: pending\n  description: |0\n    a\n",
                "tasks:\n- id: T-1\n  title: T\n  status: pending\n  description: |--\n    a\n",
                "tasks:\n- id: T-1\n  title: T\n  status: pending\n  description: |++\n    a\n",
                "tasks:\n- id: T-1\n  title: T\n  status: pending\n  description: |23\n    a\n",
                "tasks:\n- id: T-1\n  title: T\n  status: pending\n  description: |2\n   less\n",
                "tasks:\n- id: T-1\n  title: T\n  status: pending\n  description: |\n      \n    less\n",
                "tasks:\n- id: T-1\n  title: T\n  status: pending\n  description: |\n   \tbad\n",
            ] {
                assert!(matches!(parse_str(bad_block), Err(PlanParseError::YamlSyntax { .. })));
            }

            // 3) Single-quoted multiline (trailing space+tab trimmed, blanks folded) + trailing comment + errors!
            let sq_yaml = alloc::format!(
                "tasks:\n- id: T-1\n  title: T\n  status: pending\n  description: 'part1 \t\n{blanks}    part2''s' # ok\n"
            );
            prop_assert!(parse_str(&sq_yaml).is_ok());
            for bad_sq in [
                "tasks:\n- id: T-1\n  title: 'unterminated\n",
                "tasks:\n- id: T-1\n  title: 'unterminated\n...\n",
                "tasks:\n- id: T-1\n  title: 'unterminated\n  status: pending\n",
                "tasks:\n- id: T-1\n  title: 'a\n\tb'\n  status: pending\n",
                "tasks:\n- id: T-1\n  title: 'ok'extra\n  status: pending\n",
                "tasks:\n- id: T-1\n  title: 'ok'#nospace\n  status: pending\n",
            ] {
                assert!(matches!(parse_str(bad_sq), Err(PlanParseError::YamlSyntax { .. })));
            }

            // 4) Double-quoted: ALL YAML 1.2 escapes, escaped break + blanks,
            //    unescaped multiline with trailing ws, trailing comment, and all syntax errors!
            let dq_yaml = alloc::format!(
                "tasks:\n- id: T-1\n  title: T\n  status: pending\n  description: \"a\\\"b\\\\c\\/d\\0e\\af\\bg\\th\\\ti\\nj\\vk\\fl\\rm\\en\\ o\\Np\\_q\\Lr\\Ps\\x09t\\x1au\\xAFv\\u0041w\\U00000042 \\\n{blanks}    cont  \n{blanks}    end\" # ok\n"
            );
            let dq_parsed = parse_str(&dq_yaml);
            prop_assert!(dq_parsed.is_ok());
            if let Ok(g) = dq_parsed {
                let expected_fold = if blank_count == 0 {
                    " ".to_owned()
                } else {
                    "\n".repeat(blank_count)
                };
                let expected = alloc::format!(
                    "a\"b\\c/d\0e\x07f\x08g\th\ti\nj\x0Bk\x0Cl\rm\x1Bn o\u{0085}p\u{00A0}q\u{2028}r\u{2029}s\tt\x1Au\u{00AF}vAwB {blanks}cont{expected_fold}end"
                );
                prop_assert_eq!(
                    g.tasks()[0].description().map(symbiote_plan::TaskDescription::as_str),
                    Some(expected.as_str())
                );
            }
            for bad_dq in [
                "tasks:\n- id: T-1\n  title: \"\\q\"\n  status: pending\n",
                "tasks:\n- id: T-1\n  title: \"\\x\"\n  status: pending\n",
                "tasks:\n- id: T-1\n  title: \"\\x1\"\n  status: pending\n",
                "tasks:\n- id: T-1\n  title: \"\\x1G\"\n  status: pending\n",
                "tasks:\n- id: T-1\n  title: \"\\x/0\"\n  status: pending\n",
                "tasks:\n- id: T-1\n  title: \"\\x:0\"\n  status: pending\n",
                "tasks:\n- id: T-1\n  title: \"\\x@0\"\n  status: pending\n",
                "tasks:\n- id: T-1\n  title: \"\\x`0\"\n  status: pending\n",
                "tasks:\n- id: T-1\n  title: \"\\xg0\"\n  status: pending\n",
                "tasks:\n- id: T-1\n  title: \"\\u12\n  status: pending\n",
                "tasks:\n- id: T-1\n  title: \"\\u12ZZ\"\n  status: pending\n",
                "tasks:\n- id: T-1\n  title: \"\\U12ZZ\"\n  status: pending\n",
                "tasks:\n- id: T-1\n  title: \"\\uD800\"\n  status: pending\n",
                "tasks:\n- id: T-1\n  title: \"unterminated\n",
                "tasks:\n- id: T-1\n  title: \"unterminated\\\n",
                "tasks:\n- id: T-1\n  title: \"unterminated\n---\n",
                "tasks:\n- id: T-1\n  title: \"ok\"extra\n  status: pending\n",
            ] {
                assert!(matches!(parse_str(bad_dq), Err(PlanParseError::YamlSyntax { .. })));
            }
        }

        #[test]
        fn yaml_1_2_double_quoted_escapes_round_trip_and_single_line_fields_refuse_controls(
            byte in any::<u8>(),
            uppercase_hex in any::<bool>(),
            single_idx in 0usize..18,
            field_idx in 0usize..4,
            pos_idx in 0usize..3,
            unknown_ch in prop::char::range('!', '~'),
        ) {
            const SINGLE_ESCAPES: [(&str, char, bool); 18] = [
                ("\\0", '\0', false),
                ("\\a", '\x07', false),
                ("\\b", '\x08', false),
                ("\\t", '\t', false),
                ("\\\t", '\t', false),
                ("\\n", '\n', false),
                ("\\v", '\x0B', false),
                ("\\f", '\x0C', false),
                ("\\r", '\r', false),
                ("\\e", '\x1B', false),
                ("\\ ", ' ', true),
                ("\\\"", '"', true),
                ("\\/", '/', true),
                ("\\\\", '\\', true),
                ("\\N", '\u{0085}', false),
                ("\\_", '\u{00A0}', true),
                ("\\L", '\u{2028}', false),
                ("\\P", '\u{2029}', false),
            ];
            const SINGLE_LINE_FIELDS: [&str; 4] = [
                "title",
                "git_branch",
                "assignee",
                "git_worktree_path",
            ];
            let wrap_pos = |esc: &str, pos: usize| match pos {
                0 => alloc::format!("{esc}Gate"),
                1 => alloc::format!("a{esc}b"),
                _ => alloc::format!("Gate{esc}"),
            };

            // 1) Every `\xNN` (0x00..=0xFF) decodes to the exact Latin-1 Unicode scalar in description.
            let hex_esc = if uppercase_hex {
                alloc::format!("\\x{byte:02X}")
            } else {
                alloc::format!("\\x{byte:02x}")
            };
            let desc_doc = alloc::format!(
                "tasks:\n- id: T-1\n  title: Hex\n  description: \"<{hex_esc}>\"\n  status: pending\n"
            );
            let parsed_desc = parse_str(&desc_doc);
            prop_assert!(parsed_desc.is_ok());
            if let Ok(graph) = parsed_desc {
                let expected = alloc::format!("<{}>", char::from(byte));
                prop_assert_eq!(
                    graph.tasks()[0].description().map(symbiote_plan::TaskDescription::as_str),
                    Some(expected.as_str())
                );
            }

            // 2) Single-line domains enforce the exact safe-scalar partition on decoded `\xNN`
            //    at leading, interior, AND trailing positions before `trim_ascii()` runs.
            let field = SINGLE_LINE_FIELDS[field_idx];
            let expected_line = if field == "title" { 3 } else { 4 };
            let hex_sample = wrap_pos(&hex_esc, pos_idx);
            let field_hex_doc = if field == "title" {
                alloc::format!("tasks:\n- id: T-1\n  title: \"{hex_sample}\"\n  status: pending\n")
            } else {
                alloc::format!(
                    "tasks:\n- id: T-1\n  title: Safe\n  {field}: \"{hex_sample}\"\n  status: pending\n"
                )
            };
            let byte_is_safe = matches!(byte, 0x20..=0x7E | 0xA0..=0xFF);
            let parsed_field_hex = parse_str(&field_hex_doc);
            prop_assert_eq!(parsed_field_hex.is_ok(), byte_is_safe);
            if !byte_is_safe {
                let is_invalid = matches!(
                    parsed_field_hex,
                    Err(PlanParseError::InvalidFieldValue { line, field: actual, .. })
                        if line == expected_line && actual == field
                );
                prop_assert!(is_invalid);
            }

            // 3) Every single-char YAML 1.2 escape round-trips in description and respects safety
            //    partition at leading, interior, AND trailing positions on all 4 single-line fields.
            let (esc, decoded, is_safe) = SINGLE_ESCAPES[single_idx];
            let single_desc_doc = alloc::format!(
                "tasks:\n- id: T-1\n  title: Single\n  description: \"<{esc}>\"\n  status: pending\n"
            );
            let parsed_single = parse_str(&single_desc_doc);
            prop_assert!(parsed_single.is_ok());
            if let Ok(graph) = parsed_single {
                let expected = alloc::format!("<{decoded}>");
                prop_assert_eq!(
                    graph.tasks()[0].description().map(symbiote_plan::TaskDescription::as_str),
                    Some(expected.as_str())
                );
            }

            let single_sample = wrap_pos(esc, pos_idx);
            let single_field_doc = if field == "title" {
                alloc::format!(
                    "tasks:\n- id: T-1\n  title: \"{single_sample}\"\n  status: pending\n"
                )
            } else {
                alloc::format!(
                    "tasks:\n- id: T-1\n  title: Safe\n  {field}: \"{single_sample}\"\n  status: pending\n"
                )
            };
            let parsed_single_field = parse_str(&single_field_doc);
            prop_assert_eq!(parsed_single_field.is_ok(), is_safe);
            if !is_safe {
                let is_invalid = matches!(
                    parsed_single_field,
                    Err(PlanParseError::InvalidFieldValue { line, field: actual, .. })
                        if line == expected_line && actual == field
                );
                prop_assert!(is_invalid);
            }

            // 4) Escaped spaces `"\ Gate\ "` trim and succeed on every single-line field.
            for boundary_field in SINGLE_LINE_FIELDS {
                let spaced_doc = if boundary_field == "title" {
                    String::from("tasks:\n- id: T-1\n  title: \"\\ Gate\\ \"\n  status: pending\n")
                } else {
                    alloc::format!(
                        "tasks:\n- id: T-1\n  title: Safe\n  {boundary_field}: \"\\ Gate\\ \"\n  status: pending\n"
                    )
                };
                prop_assert!(parse_str(&spaced_doc).is_ok());
            }

            // 5) Any printable ASCII character outside the 21 YAML 1.2 escape indicators fails closed.
            let is_valid_indicator = matches!(
                unknown_ch,
                '0' | 'a' | 'b' | 't' | 'n' | 'v' | 'f' | 'r' | 'e' | '"' | '/' | '\\'
                    | 'N' | '_' | 'L' | 'P' | 'x' | 'u' | 'U'
            );
            if !is_valid_indicator {
                let bad_doc = alloc::format!(
                    "tasks:\n- id: T-1\n  title: Bad\n  description: \"\\{unknown_ch}\"\n  status: pending\n"
                );
                let is_syntax = matches!(
                    parse_str(&bad_doc),
                    Err(PlanParseError::YamlSyntax { line: 4, .. })
                );
                prop_assert!(is_syntax);
            }
        }

        #[test]
        fn depends_on_and_git_prerequisites_enforce_all_sequence_and_schema_laws(
            prereq_count in 1usize..=3,
            inline_prereq in any::<bool>(),
            same_indent_seq in any::<bool>(),
        ) {
            let oid = "0123456789abcdef0123456789abcdef01234567";
            let seq_pad = if same_indent_seq { "  " } else { "    " };
            let entry_pad = if same_indent_seq { "    " } else { "      " };

            // Valid depends_on (empty flow, quoted flow, comments in flow, block with same/deeper indent) + git_prerequisites!
            let mut yaml = String::from("tasks:\n");
            for i in 0..prereq_count {
                let _ = writeln!(yaml, "- id: P-{i}\n  title: P {i}\n  status: completed\n  git_prerequisites: []");
            }
            yaml.push_str("- id: T-MAIN\n  title: Main\n  status: pending\n  depends_on:\n");
            for i in 0..prereq_count {
                let _ = writeln!(yaml, "{seq_pad}- P-{i}");
            }
            yaml.push_str("  git_prerequisites:\n");
            for i in 0..prereq_count {
                if inline_prereq {
                    let _ = writeln!(
                        yaml,
                        "{seq_pad}- id: P-{i}\n{entry_pad}revision: {oid}\n{entry_pad}first_consumer: {oid}"
                    );
                } else {
                    let _ = writeln!(
                        yaml,
                        "{seq_pad}-\n{entry_pad}id: P-{i}\n{entry_pad}revision: {oid}\n{entry_pad}first_consumer: {oid}"
                    );
                }
            }
            let parsed = parse_str(&yaml);
            prop_assert!(parsed.is_ok());

            // Flow depends_on variants: empty `[]`, single/double quoted items, inline comments, trailing comment.
            prop_assert!(parse_str("tasks:\n- id: A\n  title: A\n  status: pending\n  depends_on: [] # empty\n").is_ok());
            prop_assert!(parse_str("tasks:\n- id: A\n  title: A\n  status: pending\n- id: B\n  title: B\n  status: pending\n  depends_on: ['A', # c\n    \"A\" ] # ok\n").is_err()); // dup dep after clean parse
            prop_assert!(parse_str("tasks:\n- id: A\n  title: A\n  status: pending\n- id: B\n  title: B\n  status: pending\n  depends_on: [ A # comment\n    ]\n").is_ok());
            prop_assert!(parse_str("tasks:\n- id: A\n  title: A\n  status: pending\n  depends_on:\n...\n").is_ok());
            prop_assert!(parse_str("tasks:\n- id: A\n  title: A\n  status: pending\n  depends_on:\n- id: B\n  title: B\n  status: pending\n").is_ok());
            prop_assert!(parse_str("tasks:\n- id: A\n  title: A\n  status: pending\n  git_prerequisites:\n...\n").is_ok());
            prop_assert!(parse_str("tasks:\n- id: A\n  title: A\n  status: pending\n  git_prerequisites:\n- id: B\n  title: B\n  status: pending\n").is_ok());
            prop_assert!(parse_str("tasks:\n- id: A\n  title: A\n  status: pending\n  git_prerequisites:\n  assignee: bob\n").is_ok());
            prop_assert!(parse_str("tasks:\n- id: A\n  title: A\n  status: pending\n  git_prerequisites:\n    - id: P-1\n      revision: 0123456789abcdef0123456789abcdef01234567\n      first_consumer: 0123456789abcdef0123456789abcdef01234567\n...\n").is_ok());

            // depends_on error paths:
            for bad_dep_syntax in [
                "tasks:\n- id: A\n  title: A\n  status: pending\n  depends_on: scalar\n",
                "tasks:\n- id: A\n  title: A\n  status: pending\n  depends_on:\n\t- B\n",
                "tasks:\n- id: A\n  title: A\n  status: pending\n  depends_on:\n    not-a-dash\n",
                "tasks:\n- id: A\n  title: A\n  status: pending\n  depends_on:\n    - 'B'\n      - 'C'\n",
                "tasks:\n- id: A\n  title: A\n  status: pending\n  depends_on:\n    - B\n    not-a-dash\n",
                "tasks:\n- id: A\n  title: A\n  status: pending\n  depends_on: [A\n",
                "tasks:\n- id: A\n  title: A\n  status: pending\n  depends_on: [A\n...\n",
                "tasks:\n- id: A\n  title: A\n  status: pending\n  depends_on: [A\n---\n",
                "tasks:\n- id: A\n  title: A\n  status: pending\n  depends_on: [A,\n\tB]\n",
                "tasks:\n- id: A\n  title: A\n  status: pending\n  depends_on: [A\n  assignee: x\n",
                "tasks:\n- id: A\n  title: A\n  status: pending\n  depends_on: []extra\n",
                "tasks:\n- id: A\n  title: A\n  status: pending\n  depends_on: [A]extra\n",
                "tasks:\n- id: A\n  title: A\n  status: pending\n  depends_on: [, A]\n",
                "tasks:\n- id: A\n  title: A\n  status: pending\n  depends_on: [[A]]\n",
                "tasks:\n- id: A\n  title: A\n  status: pending\n  depends_on: [A{B}]\n",
                "tasks:\n- id: A\n  title: A\n  status: pending\n  depends_on: [!A]\n",
                "tasks:\n- id: A\n  title: A\n  status: pending\n  depends_on: [A: B]\n",
                "tasks:\n- id: A\n  title: A\n  status: pending\n  depends_on: ['unterminated]\n",
                "tasks:\n- id: A\n  title: A\n  status: pending\n  depends_on: [\"\\q\"]\n",
                "tasks:\n- id: A\n  title: A\n  status: pending\n  depends_on: [\"\\x\"]\n",
                "tasks:\n- id: A\n  title: A\n  status: pending\n  depends_on: ['A' 'B']\n",
            ] {
                assert!(matches!(parse_str(bad_dep_syntax), Err(PlanParseError::YamlSyntax { .. })));
            }
            for bad_dep_val in [
                "tasks:\n- id: A\n  title: A\n  status: pending\n  depends_on: [null]\n",
                "tasks:\n- id: A\n  title: A\n  status: pending\n  depends_on: ['bad id']\n",
                "tasks:\n- id: A\n  title: A\n  status: pending\n  depends_on: [\"bad id\"]\n",
                "tasks:\n- id: A\n  title: A\n  status: pending\n  depends_on: [#x]\n",
                "tasks:\n- id: A\n  title: A\n  status: pending\n  depends_on: [A#B]\n",
                "tasks:\n- id: A\n  title: A\n  status: pending\n  depends_on:\n    - null\n",
                "tasks:\n- id: A\n  title: A\n  status: pending\n  depends_on:\n    - 'bad id'\n",
            ] {
                assert!(matches!(
                    parse_str(bad_dep_val),
                    Err(PlanParseError::InvalidFieldValue { field: "depends_on", .. })
                ));
            }

            // git_prerequisites error paths:
            for bad_gp_syntax in [
                "tasks:\n- id: A\n  title: A\n  status: pending\n  git_prerequisites: scalar\n",
                "tasks:\n- id: A\n  title: A\n  status: pending\n  git_prerequisites:\n\t- id: P-1\n",
                "tasks:\n- id: A\n  title: A\n  status: pending\n  git_prerequisites:\n    not-a-dash\n",
                "tasks:\n- id: A\n  title: A\n  status: pending\n  git_prerequisites:\n    -\tid: P-1\n",
                "tasks:\n- id: A\n  title: A\n  status: pending\n  git_prerequisites:\n    - not_a_kv\n",
                "tasks:\n- id: A\n  title: A\n  status: pending\n  git_prerequisites:\n    - id: 'P-1'\n\trevision: 0123456789abcdef0123456789abcdef01234567\n",
                "tasks:\n- id: A\n  title: A\n  status: pending\n  git_prerequisites:\n    - id: 'P-1'\n      revision: 0123456789abcdef0123456789abcdef01234567\n      first_consumer: 0123456789abcdef0123456789abcdef01234567\n   - id: 'P-2'\n",
                "tasks:\n- id: A\n  title: A\n  status: pending\n  git_prerequisites:\n    - id: 'P-1'\n      revision: 0123456789abcdef0123456789abcdef01234567\n      first_consumer: 0123456789abcdef0123456789abcdef01234567\n    not-a-dash\n",
                "tasks:\n- id: A\n  title: A\n  status: pending\n  git_prerequisites:\n    - id: 'P-1'\n       revision: 0123456789abcdef0123456789abcdef01234567\n",
            ] {
                assert!(matches!(parse_str(bad_gp_syntax), Err(PlanParseError::YamlSyntax { .. })));
            }
            for bad_gp_val in [
                "tasks:\n- id: A\n  title: A\n  status: pending\n  git_prerequisites:\n    - id: null\n",
                "tasks:\n- id: A\n  title: A\n  status: pending\n  git_prerequisites:\n    - id: P-1\n      revision: 0123456789abcdef0123456789abcdef01234567\n",
                "tasks:\n- id: A\n  title: A\n  status: pending\n  git_prerequisites:\n    - id: P-1\n      revision: 0123456789abcdef0123456789abcdef01234567\n      first_consumer: 0123456789abcdef0123456789abcdef01234567\n      extra: 1\n",
                "tasks:\n- id: A\n  title: A\n  status: pending\n  git_prerequisites:\n    - id: P-1\n      id: P-2\n",
                "tasks:\n- id: A\n  title: A\n  status: pending\n  git_prerequisites:\n    - id: 'bad id'\n      revision: 0123456789abcdef0123456789abcdef01234567\n      first_consumer: 0123456789abcdef0123456789abcdef01234567\n",
                "tasks:\n- id: A\n  title: A\n  status: pending\n  git_prerequisites:\n    - id: P-1\n      revision: 0123456789abcdef0123456789abcdef01234567\n      first_consumer: 0123456789abcdef0123456789abcdef01234567\n    - id: P-1\n      revision: 0123456789abcdef0123456789abcdef01234567\n      first_consumer: 0123456789abcdef0123456789abcdef01234567\n",
                "tasks:\n- id: A\n  title: A\n  status: pending\n  git_prerequisites:\n    - id: P-1\n      revision: bad\n      first_consumer: 0123456789abcdef0123456789abcdef01234567\n",
            ] {
                assert!(matches!(
                    parse_str(bad_gp_val),
                    Err(PlanParseError::InvalidFieldValue { field: "git_prerequisites", .. })
                ));
            }
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(2))]

        #[test]
        fn oversized_document_task_count_and_git_prereq_caps_fail_closed(
            extra in 1usize..=2,
        ) {
            // > MAX_PLAN_YAML_BYTES via FromStr:
            let huge = "a".repeat(MAX_PLAN_YAML_BYTES + extra);
            let is_huge_err = matches!(
                huge.parse::<TaskGraph>(),
                Err(PlanParseError::InvalidYamlDocument(_))
            );
            prop_assert!(is_huge_err);

            // > MAX_PLAN_TASKS in YAML:
            let mut many_tasks = String::from("tasks:\n");
            for i in 0..=MAX_PLAN_TASKS {
                let _ = writeln!(many_tasks, "- id: T-{i}\n  title: T {i}\n  status: pending");
            }
            let is_too_many = matches!(
                parse_str(&many_tasks),
                Err(PlanParseError::InvalidGraph(TaskGraphError::TooManyTasks { .. }))
            );
            prop_assert!(is_too_many);

            // > MAX_DEPENDS_PER_TASK in block depends_on:
            let mut many_deps = String::from("tasks:\n- id: A\n  title: A\n  status: pending\n  depends_on:\n");
            for i in 0..=MAX_DEPENDS_PER_TASK {
                let _ = writeln!(many_deps, "    - D-{i}");
            }
            let is_too_many_deps = matches!(
                parse_str(&many_deps),
                Err(PlanParseError::InvalidFieldValue { field: "depends_on", .. })
            );
            prop_assert!(is_too_many_deps);

            // > MAX_DEPENDS_PER_TASK in git_prerequisites:
            let oid = "0123456789abcdef0123456789abcdef01234567";
            let mut many_gp = String::from("tasks:\n- id: A\n  title: A\n  status: pending\n  git_prerequisites:\n");
            for i in 0..=MAX_DEPENDS_PER_TASK {
                let _ = writeln!(many_gp, "    - id: P-{i}\n      revision: {oid}\n      first_consumer: {oid}");
            }
            let is_too_many_gp = matches!(
                parse_str(&many_gp),
                Err(PlanParseError::InvalidFieldValue { field: "git_prerequisites", .. })
            );
            prop_assert!(is_too_many_gp);
        }
    }

    proptest! {
        #[test]
        fn qualification_evidence_gh_pull_request_and_unsupported_fields_are_enforced(
            owner in "[A-Za-z0-9._-]{1,16}",
            repo in "[A-Za-z0-9._-]{1,16}",
            number in "[0-9]{1,12}",
            leading_zeros in 0usize..=3,
            qual in "[A-Za-z0-9 _.-]{1,24}",
        ) {
            let valid_slug = |s: &str| !matches!(s, "" | "." | "..");
            let valid_pr = valid_slug(&owner)
                && valid_slug(&repo)
                && number.bytes().any(|b| b != b'0');
            let pr_ref = alloc::format!("{owner}/{repo}#{}{number}", "0".repeat(leading_zeros));
            let pr_yaml = alloc::format!(
                "tasks:\n- id: T-PR\n  title: PR task\n  status: pending\n  gh_pull_request: '{pr_ref}'\n"
            );
            let parsed_pr = parse_str(&pr_yaml);
            prop_assert_eq!(parsed_pr.is_ok(), valid_pr);
            if !valid_pr {
                let is_invalid = matches!(
                    parsed_pr,
                    Err(PlanParseError::InvalidFieldValue { line: 5, field: "gh_pull_request", .. })
                );
                prop_assert!(is_invalid);
            }

            let qual_yaml = alloc::format!(
                "tasks:\n- id: T-Q\n  title: Qual task\n  status: completed\n  qualification_evidence: '{qual}'\n"
            );
            let parsed_qual = parse_str(&qual_yaml);
            prop_assert_eq!(parsed_qual.is_ok(), !qual.trim_ascii().is_empty());

            // Boundary cases for `gh_pull_request`, `qualification_evidence`, nulls, and duplicates.
            prop_assert!(parse_str(
                "tasks:\n- id: T-1\n  title: Ok\n  status: pending\n  qualification_evidence: null\n  gh_pull_request: ~\n"
            ).is_ok());
            prop_assert!(parse_str(
                "tasks:\n- id: T-1\n  title: Ok\n  status: pending\n  gh_pull_request: .a/ab#1\n"
            ).is_ok());
            prop_assert!(parse_str(
                "tasks:\n- id: T-1\n  title: Ok\n  status: pending\n  gh_pull_request: aZ09-._/zA90_.a#10\n"
            ).is_ok());
            prop_assert!(parse_str(
                "tasks:\n- id: T-1\n  title: Ok\n  status: pending\n  gh_pull_request: .../a.#09\n"
            ).is_ok());
            let owner_252 = "a".repeat(252);
            let max_pr_doc = alloc::format!(
                "tasks:\n- id: T-1\n  title: Ok\n  status: pending\n  gh_pull_request: {owner_252}/b#1\n"
            );
            prop_assert!(parse_str(&max_pr_doc).is_ok());
            let owner_253 = "a".repeat(253);
            let over_pr_doc = alloc::format!(
                "tasks:\n- id: T-1\n  title: Ok\n  status: pending\n  gh_pull_request: {owner_253}/b#1\n"
            );
            let is_over_pr = matches!(
                parse_str(&over_pr_doc),
                Err(PlanParseError::InvalidFieldValue { field: "gh_pull_request", .. })
            );
            prop_assert!(is_over_pr);
            for bad_pr in [
                "''", "a/b#0", "a/b#00", "a/b#", "a/b#-1", "\"a/b#1 \"", "./b#1", "../b#1",
                "a/.#1", "a/..#1", "/b#1", "a/#1", "a//b#1", "a/b#1#2", "a/b#1a", "a/b#1/",
                "'a/b#1:'", "a/b", "ab#1", "a@b/c#1", "'a[b/c#1'", "'a`b/c#1'", "'a{b/c#1'",
                "'a:b/c#1'", "a/b@c#1", "a~b/c#1",
            ] {
                let raw = alloc::format!(
                    "tasks:\n- id: T-1\n  title: Ok\n  status: pending\n  gh_pull_request: {bad_pr}\n"
                );
                let is_bad_pr = matches!(
                    parse_str(&raw),
                    Err(PlanParseError::InvalidFieldValue { field: "gh_pull_request", .. })
                );
                prop_assert!(is_bad_pr);
            }
            for (first, second, expected) in [
                ("id: T-1", "id: T-2", "id"),
                ("title: A", "title: B", "title"),
                ("description: A", "description: B", "description"),
                ("status: pending", "status: active", "status"),
                ("depends_on: []", "depends_on: []", "depends_on"),
                ("git_branch: a", "git_branch: b", "git_branch"),
                ("git_worktree_path: a", "git_worktree_path: b", "git_worktree_path"),
                ("assignee: a", "assignee: b", "assignee"),
                ("decision: {}", "decision: {}", "decision"),
                ("error: a", "error: b", "error"),
                ("evidence: a", "evidence: b", "evidence"),
                ("evidence_waived: a", "evidence_waived: b", "evidence_waived"),
                ("qualification_evidence: a", "qualification_evidence: b", "qualification_evidence"),
                ("gh_pull_request: a/b#1", "gh_pull_request: a/b#2", "gh_pull_request"),
                ("git_base_revision: null", "git_base_revision: null", "git_base_revision"),
                ("git_head_revision: null", "git_head_revision: null", "git_head_revision"),
                ("git_prerequisites: []", "git_prerequisites: []", "git_prerequisites"),
            ] {
                let raw = alloc::format!("tasks:\n- {first}\n  {second}\n");
                let is_dup = matches!(
                    parse_str(&raw),
                    Err(PlanParseError::DuplicateField { ref field, .. }) if field == expected
                );
                prop_assert!(is_dup);
            }
            for field in [
                "baseline_gates",
                "edge_decision",
                "functional_checkpoint",
                "provisional_prerequisite",
            ] {
                let raw = alloc::format!(
                    "tasks:\n- id: T-1\n  title: Ok\n  status: pending\n  {field}: []\n"
                );
                let err = parse_str(&raw);
                let is_unsup_task = matches!(
                    err,
                    Err(PlanParseError::UnsupportedTaskField { line: 5, field: actual })
                        if actual == field
                );
                prop_assert!(is_unsup_task);
                if let Err(e) = err {
                    prop_assert!(e.to_string().contains(field));
                }
            }
            for key in [
                "baseline",
                "baseline_links",
                "conditional_scenarios",
                "evidence_policy",
                "instructions",
                "open_dependency_questions",
                "presentation_links",
                "pull_requests",
                "resolved_dependency_questions",
                "scope",
                "status",
                "status_vocabulary",
                "title",
                "working_rules",
            ] {
                let before = alloc::format!("{key}: x\ntasks: []\n");
                let after = alloc::format!("tasks: []\n{key}: x\n");
                let err_before = parse_str(&before);
                let err_after = parse_str(&after);
                let is_unsup_before = matches!(
                    err_before,
                    Err(PlanParseError::UnsupportedTopLevelKey { line: 1, key: actual })
                        if actual == key
                );
                let is_unsup_after = matches!(
                    err_after,
                    Err(PlanParseError::UnsupportedTopLevelKey { line: 2, key: actual })
                        if actual == key
                );
                prop_assert!(is_unsup_before);
                prop_assert!(is_unsup_after);
                if let Err(e) = err_before {
                    prop_assert!(e.to_string().contains(key));
                }
            }
        }

        #[test]
        fn block_scalar_eof_line_termination_matches_yaml_1_2_chomping(
            header_idx in 0usize..6,
            eol_idx in 0usize..3,
            trailing_blanks in 0usize..=3,
            unterminated_eof_blank in any::<bool>(),
            has_final_newline in any::<bool>(),
            body in "[A-Za-z0-9]{1,12}",
        ) {
            let headers = ["|", "|-", "|+", ">", ">-", ">+"];
            let eols = ["\n", "\r\n", "\r"];
            let header = headers[header_idx];
            let eol = eols[eol_idx];
            let is_strip = matches!(header, "|-" | ">-");
            let is_keep = matches!(header, "|+" | ">+");
            let is_folded = header.starts_with('>');

            let mut suffix = String::new();
            if has_final_newline {
                suffix.push_str(eol);
                for _ in 0..trailing_blanks {
                    suffix.push_str(eol);
                }
                if unterminated_eof_blank {
                    suffix.push_str("  ");
                }
            }

            // Non-trimming `status` observes exact trailing newline counts (0 for Strip/EOF,
            // 1 for Clip, trailing_blanks + 1 for Keep) across all six chomping headers and all
            // three YAML 1.2 line breaks (`\n`, `\r\n`, `\r`).
            let should_accept_no_trailing_nl = !has_final_newline || is_strip;
            let status_doc = alloc::format!(
                "tasks:{eol}- id: T-1{eol}  title: Safe{eol}  status: {header}{eol}    pending{suffix}"
            );
            let parsed_status = parse_str(&status_doc);
            prop_assert_eq!(parsed_status.is_ok(), should_accept_no_trailing_nl);
            if !should_accept_no_trailing_nl {
                let expected_newlines = if is_keep { trailing_blanks + 1 } else { 1 };
                let expected_raw = alloc::format!("pending{}", "\n".repeat(expected_newlines));
                let expected_detail =
                    TaskStatus::parse(&expected_raw).err().map(|err| err.to_string());
                let is_invalid = matches!(
                    parsed_status,
                    Err(PlanParseError::InvalidFieldValue { field: "status", ref detail, .. })
                        if Some(detail.as_str()) == expected_detail.as_deref()
                );
                prop_assert!(is_invalid);
            }

            // Single-line and multi-line block scalars on `description` parse cleanly across all
            // line-break styles and preserve literal newlines vs folded spaces.
            let desc_doc = alloc::format!(
                "tasks:{eol}- id: T-1{eol}  title: Safe{eol}  status: pending{eol}  description: {header}{eol}    {body}{eol}    {body}{suffix}"
            );
            let parsed_desc = parse_str(&desc_doc);
            prop_assert!(parsed_desc.is_ok());
            if let Ok(graph) = parsed_desc {
                let expected = if is_folded {
                    alloc::format!("{body} {body}")
                } else {
                    alloc::format!("{body}\n{body}")
                };
                prop_assert_eq!(
                    graph.tasks()[0].description().map(symbiote_plan::TaskDescription::as_str),
                    Some(expected.as_str())
                );
            }

            // End-to-end single-line fields accept EOF-without-newline Clip/Keep and Strip,
            // and reject Clip/Keep whenever an explicit `\n`, `\r\n`, or `\r` ends the line.
            for field in ["title", "git_branch", "assignee", "git_worktree_path"] {
                let doc = if field == "title" {
                    alloc::format!(
                        "tasks:{eol}- id: T-1{eol}  status: pending{eol}  title: {header}{eol}    {body}{suffix}"
                    )
                } else {
                    alloc::format!(
                        "tasks:{eol}- id: T-1{eol}  title: Safe{eol}  status: pending{eol}  {field}: {header}{eol}    {body}{suffix}"
                    )
                };
                let parsed = parse_str(&doc);
                prop_assert_eq!(parsed.is_ok(), should_accept_no_trailing_nl);
                if !should_accept_no_trailing_nl {
                    let is_invalid = matches!(
                        parsed,
                        Err(PlanParseError::InvalidFieldValue { field: actual, .. })
                            if actual == field
                    );
                    prop_assert!(is_invalid);
                }
            }
        }

        #[test]
        fn single_line_fields_refuse_decoded_controls_and_line_separators_at_every_position(
            byte in any::<u8>(),
            field_idx in 0usize..4,
            pos_idx in 0usize..3,
        ) {
            const SINGLE_LINE_FIELDS: [&str; 4] = [
                "title",
                "git_branch",
                "assignee",
                "git_worktree_path",
            ];
            let field = SINGLE_LINE_FIELDS[field_idx];
            let expected_line = if field == "title" { 3 } else { 4 };
            let hex_esc = alloc::format!("\\u00{byte:02X}");
            let sample = match pos_idx {
                0 => alloc::format!("{hex_esc}Gate"),
                1 => alloc::format!("a{hex_esc}b"),
                _ => alloc::format!("Gate{hex_esc}"),
            };
            let doc = if field == "title" {
                alloc::format!("tasks:\n- id: T-1\n  title: \"{sample}\"\n  status: pending\n")
            } else {
                alloc::format!(
                    "tasks:\n- id: T-1\n  title: Safe\n  {field}: \"{sample}\"\n  status: pending\n"
                )
            };
            let byte_is_safe = matches!(byte, 0x20..=0x7E | 0xA0..=0xFF);
            let parsed = parse_str(&doc);
            prop_assert_eq!(parsed.is_ok(), byte_is_safe);
            if !byte_is_safe {
                let is_invalid = matches!(
                    parsed,
                    Err(PlanParseError::InvalidFieldValue { line, field: actual, .. })
                        if line == expected_line && actual == field
                );
                prop_assert!(is_invalid);
            }

            // Leading/trailing `\t`, `\n`, `\r`, `\u2028`, `\u2029`, `\u202E` fail closed on every
            // single-line field while ordinary spaces `"  Gate  "` still trim and succeed.
            for boundary_field in SINGLE_LINE_FIELDS {
                let b_line = if boundary_field == "title" { 3 } else { 4 };
                for ctrl in ["\\t", "\\n", "\\r", "\\u000C", "\\u2028", "\\u2029", "\\u202E"] {
                    for edge_sample in [alloc::format!("{ctrl}Gate"), alloc::format!("Gate{ctrl}")] {
                        let edge_doc = if boundary_field == "title" {
                            alloc::format!(
                                "tasks:\n- id: T-1\n  title: \"{edge_sample}\"\n  status: pending\n"
                            )
                        } else {
                            alloc::format!(
                                "tasks:\n- id: T-1\n  title: Safe\n  {boundary_field}: \"{edge_sample}\"\n  status: pending\n"
                            )
                        };
                        let rejected = matches!(
                            parse_str(&edge_doc),
                            Err(PlanParseError::InvalidFieldValue { line, field: actual, .. })
                                if line == b_line && actual == boundary_field
                        );
                        prop_assert!(rejected);
                    }
                }
                let spaced_doc = if boundary_field == "title" {
                    String::from("tasks:\n- id: T-1\n  title: \"  Gate  \"\n  status: pending\n")
                } else {
                    alloc::format!(
                        "tasks:\n- id: T-1\n  title: Safe\n  {boundary_field}: \"  Gate  \"\n  status: pending\n"
                    )
                };
                prop_assert!(parse_str(&spaced_doc).is_ok());
            }
        }
    }
}
