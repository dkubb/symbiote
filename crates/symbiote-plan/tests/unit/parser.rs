use alloc::boxed::Box;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;
use core::error::Error;
use core::fmt::Write as _;
use core::str::FromStr;

use symbiote_plan::{
    MAX_DEPENDS_PER_TASK, MAX_PLAN_TASKS, MAX_PLAN_YAML_BYTES, PlanFilter, PlanParseError,
    PlanYaml, TaskAssignee, TaskBranch, TaskDescription, TaskGraph, TaskGraphError, TaskId,
    TaskStatus, TaskWorktreePath, parse_plan_yaml,
};

type TestResult = Result<(), Box<dyn Error>>;

const SHA1_A: &str = "1111111111111111111111111111111111111111";
const SHA1_B: &str = "2222222222222222222222222222222222222222";
const SHA256_A: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

mod error_display {
    use super::*;

    #[test]
    fn formats_every_parse_error_variant() -> TestResult {
        let tid = TaskId::from_str("T-1")?;
        let variants = [
            PlanParseError::InvalidYamlDocument("empty".into()),
            PlanParseError::YamlSyntax { line: 3, detail: "bad".into() },
            PlanParseError::MissingTasksSection,
            PlanParseError::UnknownTopLevelKey { line: 1, key: "extra".into() },
            PlanParseError::DuplicateTopLevelKey { line: 2, key: "tasks".into() },
            PlanParseError::UnknownTaskField { line: 4, field: "typo".into() },
            PlanParseError::DuplicateField { line: 5, field: "status".into() },
            PlanParseError::MissingRequiredField { line: 2, field: "title" },
            PlanParseError::InvalidFieldValue {
                line: 6,
                field: "status",
                detail: "unknown".into(),
            },
            PlanParseError::InvalidGraph(TaskGraphError::DuplicateTaskId(tid)),
        ];
        for variant in variants {
            assert_ne!(variant.to_string(), "");
        }
        Ok(())
    }
}

mod valid_documents {
    use super::*;

    #[test]
    fn parses_full_dag_chart_syntax_including_quotes_blocks_and_metadata() -> TestResult {
        let yaml = "\
---
# Leading comment
tasks:
- id: T-A # trailing comment
  title: 'Root task with ''quotes'''
  description: |
    Line one
    Line two
  status: completed
  assignee: \"worker \\\"ok\\\" \\\\1\"
  evidence: \"line1\\tcol2\\r\\nline2\"
  git_branch: dkubb/add/root
  git_worktree_path: worktrees/root
  git_base_revision: 1111111111111111111111111111111111111111
  git_head_revision: 0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef
  git_prerequisites: []
-
  id: T-B
  title: \"Folded child\"
  description: >-
    First sentence
    second sentence

    new paragraph
  status: active
  depends_on:
  - T-A
  git_prerequisites:
  - id: T-A
    revision: 2222222222222222222222222222222222222222
    first_consumer: 0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef
- id: T-C
  title: Inline deps child
  description: |+
    Keep trailing blanks

  status: pending
  depends_on: ['T-A', \"T-B\"]
...
";
        let graph = TaskGraph::from_str(yaml)?;
        let ids: Vec<&str> = graph.tasks().iter().map(|t| t.id().as_str()).collect();
        assert_eq!(ids, vec!["T-A", "T-B", "T-C"]);

        let ta = graph.get(&TaskId::from_str("T-A")?).ok_or("missing T-A")?;
        assert_eq!(ta.title().as_str(), "Root task with 'quotes'");
        assert_eq!(ta.description().map(TaskDescription::as_str), Some("Line one\nLine two"));
        assert_eq!(ta.status(), TaskStatus::Completed);
        assert_eq!(ta.git_branch().map(TaskBranch::as_str), Some("dkubb/add/root"));
        assert_eq!(ta.git_worktree_path().map(TaskWorktreePath::as_str), Some("worktrees/root"));

        let tb = graph.get(&TaskId::from_str("T-B")?).ok_or("missing T-B")?;
        assert_eq!(
            tb.description().map(TaskDescription::as_str),
            Some("First sentence second sentence\nnew paragraph")
        );
        assert_eq!(tb.depends_on(), &[TaskId::from_str("T-A")?]);

        let tc = graph.get(&TaskId::from_str("T-C")?).ok_or("missing T-C")?;
        assert_eq!(tc.description().map(TaskDescription::as_str), Some("Keep trailing blanks"));
        assert_eq!(tc.depends_on(), &[TaskId::from_str("T-A")?, TaskId::from_str("T-B")?]);
        Ok(())
    }

    #[test]
    fn parses_empty_tasks_variants_and_indented_sequence_and_block_styles() -> TestResult {
        assert!(TaskGraph::from_str("tasks: []\n")?.is_empty());
        assert!(TaskGraph::from_str("tasks:\n")?.is_empty());
        assert!(TaskGraph::from_str("tasks:\n...\n")?.is_empty());

        let indented = "\
tasks:
  - id: T-1
    title: Indented task
    description: |-
      Stripped literal
    status: pending
    depends_on: []
  - id: T-2
    title: Folded clip
    description: >
      Alpha
      beta
    status: pending
    depends_on:
      - T-1
  - id: T-3
    title: Folded keep
    description: >+
      Gamma

    status: error
    error: \"failed gate\"
    depends_on: [T-1, T-2]
";
        let yaml = PlanYaml::try_new(indented.into())?;
        let graph = TaskGraph::from_yaml(&yaml)?;
        assert_eq!(graph.len(), 3);
        let t2 = graph.get(&TaskId::from_str("T-2")?).ok_or("missing T-2")?;
        assert_eq!(t2.description().map(TaskDescription::as_str), Some("Alpha beta"));
        let t3 = graph.get(&TaskId::from_str("T-3")?).ok_or("missing T-3")?;
        assert_eq!(t3.status(), TaskStatus::Error);

        // `depends_on:` before `...` and `git_prerequisites:` at EOF.
        let end_with_dots = "\
tasks:
- id: T-1
  title: Ends before dots
  status: pending
  depends_on:
...
";
        assert_eq!(TaskGraph::from_str(end_with_dots)?.len(), 1);

        let prereqs_eof = "\
tasks:
- id: T-1
  title: Prereqs at EOF
  status: pending
  git_prerequisites:
  - id: T-0
    revision: 1111111111111111111111111111111111111111
    first_consumer: 2222222222222222222222222222222222222222
";
        assert_eq!(TaskGraph::from_str(prereqs_eof)?.len(), 1);

        // Explicit block-scalar indentation indicators (`|2-`, `|-2`, `|2+`, `|2`, `>2-`).
        let explicit_headers = "\
tasks:
- id: T-1
  title: Literal 2-strip
  description: |2-
      leading
    normal
  status: pending
- id: T-2
  title: Literal strip-2
  description: |-2
    first
      indented
  status: pending
- id: T-3
  title: Literal 2-keep
  description: |2+ # header comment
    kept
  status: pending
- id: T-4
  title: Folded 2-strip
  description: >2-
    alpha
    beta
  status: pending
- id: T-5
  title: Literal 2-clip
  description: |2
    clipped
  status: pending
";
        let exp_graph = TaskGraph::from_str(explicit_headers)?;
        assert_eq!(exp_graph.len(), 5);
        assert_eq!(
            exp_graph
                .get(&TaskId::from_str("T-2")?)
                .and_then(|t| t.description().map(TaskDescription::as_str)),
            Some("first\n  indented")
        );
        assert_eq!(
            exp_graph
                .get(&TaskId::from_str("T-4")?)
                .and_then(|t| t.description().map(TaskDescription::as_str)),
            Some("alpha beta")
        );
        Ok(())
    }

    #[test]
    fn parses_valid_git_prerequisites_variants() -> TestResult {
        let bare_dash_and_dots = format!(
            "\
tasks:
- id: T-1
  title: Prereqs bare dash and dots
  status: pending
  git_prerequisites:
  - id: T-0
    revision: {SHA1_A}
    first_consumer: {SHA1_B}
  -
    id: T-2
    revision: {SHA256_A}
    first_consumer: {SHA1_B}
...
"
        );
        assert_eq!(TaskGraph::from_str(&bare_dash_and_dots)?.len(), 1);

        let empty_before_dots = "\
tasks:
- id: T-1
  title: Empty prereqs before dots
  status: pending
  git_prerequisites:
...
";
        assert_eq!(TaskGraph::from_str(empty_before_dots)?.len(), 1);

        let indented_prereqs_followed_by_field = format!(
            "\
tasks:
- id: T-1
  title: Indented prereqs followed by status
  git_prerequisites:
    - id: T-0
      revision: {SHA1_A}
      first_consumer: {SHA1_B}
  status: pending
"
        );
        assert_eq!(TaskGraph::from_str(&indented_prereqs_followed_by_field)?.len(), 1);
        Ok(())
    }

    #[test]
    fn preserves_newlines_around_more_indented_lines_in_folded_scalars() -> TestResult {
        let doc = "\
tasks:
- id: T-SPEC
  title: YAML 1.2 folded spec example
  description: >-

    folded
    line

    next
    line
      * bullet

      * list
      * lines

    last
    line
  status: pending
- id: T-CMD
  title: Folded command lines
  description: >-
    Run command:
      cargo xtask ci
    \tcargo xtask deny
    Then verify:

      git status
  status: pending
";
        let graph = TaskGraph::from_str(doc)?;
        let spec = graph.get(&TaskId::from_str("T-SPEC")?).ok_or("missing T-SPEC")?;
        assert_eq!(
            spec.description().map(TaskDescription::as_str),
            Some("folded line\nnext line\n  * bullet\n\n  * list\n  * lines\n\nlast line")
        );
        let cmd = graph.get(&TaskId::from_str("T-CMD")?).ok_or("missing T-CMD")?;
        assert_eq!(
            cmd.description().map(TaskDescription::as_str),
            Some(
                "Run command:\n  cargo xtask ci\n\tcargo xtask deny\nThen verify:\n\n  git status"
            )
        );
        Ok(())
    }

    #[test]
    fn parses_multiline_plain_single_quoted_and_double_quoted_scalars() -> TestResult {
        let doc = "\
tasks:
- id: T-PLAIN
  title: Wrapped plain
    title # ends plain
  description: First paragraph
    continues here

    second paragraph
  status: pending
- id: T-SINGLE
  title: 'Single quoted   
    title'
  description: 'Line one
    line two

    it''s paragraph two'
  status: pending
- id: T-DOUBLE
  title: \"Double quoted   
    title\"
  description: \"Part one
    part two

    joined\\
    word\\

    after escaped blank\"
  status: pending
- id: T-EOF
  status: pending
  title: Ends at EOF
";
        let graph = TaskGraph::from_str(doc)?;
        let plain = graph.get(&TaskId::from_str("T-PLAIN")?).ok_or("missing T-PLAIN")?;
        assert_eq!(plain.title().as_str(), "Wrapped plain title");
        assert_eq!(
            plain.description().map(TaskDescription::as_str),
            Some("First paragraph continues here\nsecond paragraph")
        );

        let single = graph.get(&TaskId::from_str("T-SINGLE")?).ok_or("missing T-SINGLE")?;
        assert_eq!(single.title().as_str(), "Single quoted title");
        assert_eq!(
            single.description().map(TaskDescription::as_str),
            Some("Line one line two\nit's paragraph two")
        );

        let dbl = graph.get(&TaskId::from_str("T-DOUBLE")?).ok_or("missing T-DOUBLE")?;
        assert_eq!(dbl.title().as_str(), "Double quoted title");
        assert_eq!(
            dbl.description().map(TaskDescription::as_str),
            Some("Part one part two\njoinedword\nafter escaped blank")
        );

        // Plain scalar followed by blank line then `# comment` or `...` stops cleanly.
        let plain_before_comment = "\
tasks:
- id: T-1
  title: Plain before comment

  # comment
  status: pending

...
";
        let g2 = TaskGraph::from_str(plain_before_comment)?;
        assert_eq!(g2.tasks()[0].title().as_str(), "Plain before comment");

        // Unicode and slash escapes inside double-quoted scalars.
        let unicode_doc = "\
tasks:
- id: T-UNI
  title: \"\\u0041\\/ok\"
  description: \"\\u0041\\u2014ok\\/\\U0001F680\"
  status: pending
";
        let uni = TaskGraph::from_str(unicode_doc)?;
        assert_eq!(uni.tasks()[0].title().as_str(), "A/ok");
        assert_eq!(
            uni.tasks()[0].description().map(TaskDescription::as_str),
            Some("A\u{2014}ok/\u{1F680}")
        );
        Ok(())
    }

    #[test]
    fn splits_bare_cr_and_crlf_line_breaks_without_swallowing_keys() -> TestResult {
        // Regression: bare `\r` after an inline comment must terminate the comment
        // and parse `depends_on: [A]` instead of hiding it inside `# note`.
        let bare_cr_comment = "tasks:\n- id: A\n  title: Upstream\n  status: error\n- id: B\n  title: Downstream\n  status: pending\n  evidence: build\n    report # note\r  depends_on: [A]\n";
        let graph = TaskGraph::from_str(bare_cr_comment)?;
        let task_b = graph.get(&TaskId::from_str("B")?).ok_or("missing B")?;
        assert_eq!(task_b.depends_on(), &[TaskId::from_str("A")?]);
        assert!(graph.filter(PlanFilter::Runnable).is_empty());

        // Pure CRLF and pure CR documents (with and without trailing newline) parse cleanly.
        let crlf_doc = "tasks:\r\n- id: T-1\r\n  title: CRLF task\r\n  status: pending\r\n";
        assert_eq!(TaskGraph::from_str(crlf_doc)?.len(), 1);

        let cr_doc = "tasks:\r- id: T-1\r  title: CR task\r  status: pending";
        assert_eq!(TaskGraph::from_str(cr_doc)?.len(), 1);
        Ok(())
    }

    #[test]
    fn maps_yaml_null_tokens_to_absence_and_preserves_quoted_or_block_literals() -> TestResult {
        let omitted = TaskGraph::from_str("tasks:\n- id: A\n  title: Build\n  status: pending\n")?;
        let explicit_nulls = TaskGraph::from_str(
            "\
tasks:
- id: A
  title: Build
  status: pending
  description: Null
  git_branch: null
  git_worktree_path: ~
  assignee: NULL
  error: ~
  evidence: null
  git_base_revision: null
  git_head_revision: ~
",
        )?;
        assert_eq!(explicit_nulls, omitted);

        let empty_plain = TaskGraph::from_str(
            "\
tasks:
- id: A
  title: Build
  status: pending
  description:
  git_branch:
  git_worktree_path:
  assignee:
  error:
  evidence:
  git_base_revision:
  git_head_revision:
",
        )?;
        assert_eq!(empty_plain, omitted);

        let quoted_and_block = TaskGraph::from_str(
            "\
tasks:
- id: A
  title: Build
  status: pending
  description: |-
    null
  git_branch: \"null\"
  git_worktree_path: '~'
  assignee: \"NULL\"
",
        )?;
        let task = quoted_and_block.get(&TaskId::from_str("A")?).ok_or("missing A")?;
        assert_eq!(task.description().map(TaskDescription::as_str), Some("null"));
        assert_eq!(task.git_branch().map(TaskBranch::as_str), Some("null"));
        assert_eq!(task.git_worktree_path().map(TaskWorktreePath::as_str), Some("~"));
        assert_eq!(task.assignee().map(symbiote_plan::TaskAssignee::as_str), Some("NULL"));
        assert_ne!(quoted_and_block, omitted);

        // Escaped Unicode separators inside double-quoted scalars remain valid data.
        let escaped_sep = TaskGraph::from_str(
            "tasks:\n- id: A\n  title: Build\n  description: \"a\\u0085b\\u2028c\\u2029d\"\n  status: pending\n",
        )?;
        assert_eq!(
            escaped_sep
                .get(&TaskId::from_str("A")?)
                .and_then(|t| t.description().map(TaskDescription::as_str)),
            Some("a\u{0085}b\u{2028}c\u{2029}d")
        );
        Ok(())
    }

    #[test]
    fn allows_dedented_comment_lines_terminating_block_scalars() -> TestResult {
        let doc = "\
tasks:
- id: T-A
  title: Auto-indented block with trail comment
  description: |
      # Heading stays content
      Six-space content
    # Dedented comment terminates block scalar
  status: pending
- id: T-B
  title: Explicit-indent block with trail comment
  description: |4
      Explicit content
    # Dedented comment terminates explicit block scalar
  status: pending
- id: T-TAB
  title: Tab-prefixed trail comment
  description: |
    hello
    \t# literal tab-prefixed hash inside content
\t# tab-prefixed comment terminates scalar
  status: pending
";
        let graph = TaskGraph::from_str(doc)?;
        assert_eq!(
            graph
                .get(&TaskId::from_str("T-A")?)
                .and_then(|t| t.description().map(TaskDescription::as_str)),
            Some("# Heading stays content\nSix-space content")
        );
        assert_eq!(
            graph
                .get(&TaskId::from_str("T-B")?)
                .and_then(|t| t.description().map(TaskDescription::as_str)),
            Some("Explicit content")
        );
        assert_eq!(
            graph
                .get(&TaskId::from_str("T-TAB")?)
                .and_then(|t| t.description().map(TaskDescription::as_str)),
            Some("hello\n\t# literal tab-prefixed hash inside content")
        );
        // Content cannot resume after a terminating dedented comment.
        assert!(matches!(
            TaskGraph::from_str(
                "tasks:\n- id: T-C\n  title: Bad resume\n  description: |\n      Six-space content\n    # Terminates\n      Resumed content\n  status: pending\n"
            ),
            Err(PlanParseError::YamlSyntax { line: 7, .. })
        ));
        Ok(())
    }

    #[test]
    fn parses_flexible_yaml_whitespace_after_sequence_dashes() -> TestResult {
        let doc = "\
tasks:
  -   id: T-A
      title: Three spaces after dash
      status: completed
  -  # comment after bare dash
    id: T-B
    title: Dependent with flexible dash spacing
    status: pending
    depends_on:
      -   T-A
    git_prerequisites:
      -   id: T-A
          revision: 1111111111111111111111111111111111111111
          first_consumer: 2222222222222222222222222222222222222222
  - id: T-C
    title: Tab after dash in depends_on scalar
    status: pending
    depends_on:
      -\tT-A
      -   T-B
";
        let graph = TaskGraph::from_str(doc)?;
        assert_eq!(graph.len(), 3);
        let tc = graph.get(&TaskId::from_str("T-C")?).ok_or("missing T-C")?;
        assert_eq!(tc.depends_on(), &[TaskId::from_str("T-A")?, TaskId::from_str("T-B")?]);

        // Misaligned sibling key after multi-space dash is rejected.
        assert!(matches!(
            TaskGraph::from_str(
                "tasks:\n  -   id: T-A\n    title: Wrong column\n    status: pending\n"
            ),
            Err(PlanParseError::YamlSyntax { line: 3, .. })
        ));
        // Tab indentation before compact mapping key after `-` is rejected.
        assert!(matches!(
            TaskGraph::from_str("tasks:\n-\tid: T-A\n  title: Bad tab\n  status: pending\n"),
            Err(PlanParseError::YamlSyntax { line: 2, .. })
        ));
        // Dash immediately followed by non-whitespace is not a sequence entry.
        assert!(matches!(
            TaskGraph::from_str("tasks:\n-id: T-A\n"),
            Err(PlanParseError::UnknownTopLevelKey { line: 2, .. })
        ));
        Ok(())
    }

    #[test]
    fn parses_block_depends_on_multiline_and_next_line_scalars() -> TestResult {
        let doc = "\
tasks:
- id: T-A
  title: Root A
  status: completed
- id: T-B
  title: Root B
  status: completed
- id: T-C
  title: Root C
  status: completed
- id: T-D
  title: Root D
  status: completed
- id: T-JOIN
  title: Multiline block depends_on items
  status: pending
  depends_on:
  - |-
   T-A
  - \"T-\\
   B\"
  - |2-
    T-C
  - # next-line scalar after bare dash
    T-D
";
        let graph = TaskGraph::from_str(doc)?;
        let join = graph.get(&TaskId::from_str("T-JOIN")?).ok_or("missing T-JOIN")?;
        assert_eq!(
            join.depends_on(),
            &[
                TaskId::from_str("T-A")?,
                TaskId::from_str("T-B")?,
                TaskId::from_str("T-C")?,
                TaskId::from_str("T-D")?,
            ]
        );
        // Bare `-` with no indented scalar fails `TaskId` validation cleanly.
        assert!(matches!(
            TaskGraph::from_str(
                "tasks:\n- id: T-A\n  title: Empty dep\n  status: pending\n  depends_on:\n  -\n  status_after: bad\n"
            ),
            Err(PlanParseError::InvalidFieldValue { line: 6, field: "depends_on", .. })
        ));
        assert!(matches!(
            TaskGraph::from_str(
                "tasks:\n- id: T-A\n  title: Empty dep before dots\n  status: pending\n  depends_on:\n  -\n...\n"
            ),
            Err(PlanParseError::InvalidFieldValue { line: 6, field: "depends_on", .. })
        ));
        // Dedented sibling item in `depends_on` fails as inconsistent sequence indentation;
        // an indented `- T-2` after a plain scalar folds per YAML 1.2 and fails `TaskId`.
        assert!(matches!(
            TaskGraph::from_str(
                "tasks:\n- id: T-1\n  title: Ok\n  status: pending\n  depends_on:\n    - T-0\n   - T-2\n"
            ),
            Err(PlanParseError::YamlSyntax { line: 7, .. })
        ));
        assert!(matches!(
            TaskGraph::from_str(
                "tasks:\n- id: T-1\n  title: Ok\n  status: pending\n  depends_on:\n    - T-0\n      - T-2\n"
            ),
            Err(PlanParseError::InvalidFieldValue { line: 6, field: "depends_on", .. })
        ));
        // Indented `...` is scalar content (not a column-0 document marker),
        // and indented `---` is rejected as invalid top-level indentation.
        let indented_ellipsis = "\
--- # document start comment
tasks:
- id: ...
  title: Ellipsis task
  description: First line
    ...
  status: completed
- id: T-2
  title: Child
  status: pending
  depends_on:
  -
    ...
... # document end comment
";
        let g_ellipsis = TaskGraph::from_str(indented_ellipsis)?;
        let root = g_ellipsis.get(&TaskId::from_str("...")?).ok_or("missing ...")?;
        assert_eq!(root.description().map(TaskDescription::as_str), Some("First line ..."));
        let child = g_ellipsis.get(&TaskId::from_str("T-2")?).ok_or("missing T-2")?;
        assert_eq!(child.depends_on(), &[TaskId::from_str("...")?]);
        assert!(matches!(
            TaskGraph::from_str("  ---\ntasks: []\n"),
            Err(PlanParseError::YamlSyntax { line: 1, .. })
        ));
        Ok(())
    }

    #[test]
    fn parses_next_line_indented_scalars_on_task_and_prerequisite_fields() -> TestResult {
        let doc = format!(
            "\
tasks:
- id: T-1
  title: # value on next line
    Next-line title
    continues here
  status:
    'pending'
  git_prerequisites:
  - id:
      T-0
    revision:
      {SHA1_A}
    first_consumer:
      {SHA1_B}
"
        );
        let graph = TaskGraph::from_str(&doc)?;
        assert_eq!(graph.len(), 1);
        assert_eq!(graph.tasks()[0].title().as_str(), "Next-line title continues here");
        assert_eq!(graph.tasks()[0].status(), TaskStatus::Pending);
        Ok(())
    }
}

mod invalid_documents {
    use super::*;

    #[test]
    fn rejects_missing_tasks_unknown_keys_duplicates_and_syntax_errors() {
        assert!(matches!(TaskGraph::from_str(""), Err(PlanParseError::InvalidYamlDocument(_))));
        assert!(matches!(
            TaskGraph::from_str("# comments only\n"),
            Err(PlanParseError::MissingTasksSection)
        ));
        assert!(matches!(
            TaskGraph::from_str("  tasks: []\n"),
            Err(PlanParseError::YamlSyntax { line: 1, .. })
        ));
        assert!(matches!(
            TaskGraph::from_str("other: []\n"),
            Err(PlanParseError::UnknownTopLevelKey { line: 1, .. })
        ));
        assert!(matches!(
            TaskGraph::from_str("tasks: not_a_list\n"),
            Err(PlanParseError::YamlSyntax { line: 1, .. })
        ));
        assert!(matches!(
            TaskGraph::from_str("tasks:\nother: 1\n"),
            Err(PlanParseError::UnknownTopLevelKey { line: 2, .. })
        ));
        assert!(matches!(
            TaskGraph::from_str("tasks:\n  not_a_dash\n"),
            Err(PlanParseError::YamlSyntax { line: 2, .. })
        ));
        assert!(matches!(
            TaskGraph::from_str("tasks:\n- id: T-1\n  title: Ok\n  status: pending\n  - nested\n"),
            Err(PlanParseError::YamlSyntax { .. })
        ));
        assert!(matches!(
            TaskGraph::from_str("tasks:\n- id: T-1\n  title: Ok\n  status: pending\nextra: 1\n"),
            Err(PlanParseError::UnknownTopLevelKey { line: 5, .. })
        ));
        assert!(matches!(
            TaskGraph::from_str("tasks: []\n  indented_junk: 1\n"),
            Err(PlanParseError::YamlSyntax { line: 2, .. })
        ));
        assert!(matches!(
            TaskGraph::from_str("tasks:\n\t- id: T-1\n"),
            Err(PlanParseError::YamlSyntax { line: 2, .. })
        ));
        assert!(matches!(
            TaskGraph::from_str("tasks:\n- id:T-1\n"),
            Err(PlanParseError::YamlSyntax { line: 2, .. })
        ));
        assert!(matches!(
            TaskGraph::from_str("tasks:\n- : T-1\n"),
            Err(PlanParseError::YamlSyntax { line: 2, .. })
        ));
        assert!(matches!(
            TaskGraph::from_str("tasks:\n- not_a_mapping\n"),
            Err(PlanParseError::YamlSyntax { line: 2, .. })
        ));
    }

    #[test]
    fn rejects_unknown_duplicate_missing_and_invalid_task_fields() {
        assert!(matches!(
            TaskGraph::from_str(
                "tasks:\n- id: T-1\n  title: Ok\n  status: pending\n  depend_on: []\n"
            ),
            Err(PlanParseError::UnknownTaskField { line: 5, .. })
        ));
        assert!(matches!(
            TaskGraph::from_str(
                "tasks:\n- id: T-1\n  title: Ok\n  status: pending\n  status: active\n"
            ),
            Err(PlanParseError::DuplicateField { line: 5, .. })
        ));
        assert!(matches!(
            TaskGraph::from_str("tasks:\n- title: No id\n  status: pending\n"),
            Err(PlanParseError::MissingRequiredField { line: 2, field: "id" })
        ));
        assert!(matches!(
            TaskGraph::from_str("tasks:\n- id: T-1\n  status: pending\n"),
            Err(PlanParseError::MissingRequiredField { line: 2, field: "title" })
        ));
        assert!(matches!(
            TaskGraph::from_str("tasks:\n- id: T-1\n  title: No status\n"),
            Err(PlanParseError::MissingRequiredField { line: 2, field: "status" })
        ));
        assert!(matches!(
            TaskGraph::from_str("tasks:\n- id: 'bad id'\n  title: Ok\n  status: pending\n"),
            Err(PlanParseError::InvalidFieldValue { field: "id", .. })
        ));
        assert!(matches!(
            TaskGraph::from_str("tasks:\n- id: T-1\n  title: ''\n  status: pending\n"),
            Err(PlanParseError::InvalidFieldValue { field: "title", .. })
        ));
        assert!(matches!(
            TaskGraph::from_str("tasks:\n- id: T-1\n  title:\n  status: pending\n"),
            Err(PlanParseError::InvalidFieldValue { field: "title", .. })
        ));
        assert!(matches!(
            TaskGraph::from_str(
                "tasks:\n- id: T-1\n  title: Ok\n  description: ''\n  status: pending\n"
            ),
            Err(PlanParseError::InvalidFieldValue { field: "description", .. })
        ));
        assert!(matches!(
            TaskGraph::from_str("tasks:\n- id: T-1\n  title: Ok\n  status: bogus\n"),
            Err(PlanParseError::InvalidFieldValue { field: "status", .. })
        ));
        assert!(matches!(
            TaskGraph::from_str(
                "tasks:\n- id: T-1\n  title: Ok\n  status: pending\n  git_branch: ''\n"
            ),
            Err(PlanParseError::InvalidFieldValue { field: "git_branch", .. })
        ));
        assert!(matches!(
            TaskGraph::from_str(
                "tasks:\n- id: T-1\n  title: Ok\n  status: pending\n  git_worktree_path: ''\n"
            ),
            Err(PlanParseError::InvalidFieldValue { field: "git_worktree_path", .. })
        ));
        assert!(matches!(
            TaskGraph::from_str(
                "tasks:\n- id: T-1\n  title: Ok\n  status: pending\n  assignee: ''\n"
            ),
            Err(PlanParseError::InvalidFieldValue { field: "assignee", .. })
        ));
        assert!(matches!(
            TaskGraph::from_str("tasks:\n- id: T-1\n  title: Ok\n  status: error\n  error: ''\n"),
            Err(PlanParseError::InvalidFieldValue { field: "error", .. })
        ));
        assert!(matches!(
            TaskGraph::from_str(
                "tasks:\n- id: T-1\n  title: Ok\n  status: completed\n  evidence: ''\n"
            ),
            Err(PlanParseError::InvalidFieldValue { field: "evidence", .. })
        ));
        assert!(matches!(
            TaskGraph::from_str(
                "tasks:\n- id: T-1\n  title: Ok\n  status: pending\n  git_base_revision: ''\n"
            ),
            Err(PlanParseError::InvalidFieldValue { field: "git_base_revision", .. })
        ));
        assert!(matches!(
            TaskGraph::from_str(
                "tasks:\n- id: T-1\n  title: Ok\n  status: pending\n  git_head_revision: \"bad\\nrev\"\n"
            ),
            Err(PlanParseError::InvalidFieldValue { field: "git_head_revision", .. })
        ));
        assert!(matches!(
            TaskGraph::from_str(
                "tasks:\n- id: T-1\n  title: Ok\n  status: pending\n  depends_on: ['bad id']\n"
            ),
            Err(PlanParseError::InvalidFieldValue { field: "depends_on", .. })
        ));
        assert!(matches!(
            TaskGraph::from_str(
                "tasks:\n- id: T-1\n  title: Ok\n  status: pending\n  git_prerequisites: bogus\n"
            ),
            Err(PlanParseError::YamlSyntax { line: 5, .. })
        ));
    }

    #[test]
    fn rejects_malformed_quotes_sequences_indentation_and_dos_caps() {
        // Single/double quote errors.
        assert!(matches!(
            TaskGraph::from_str("tasks:\n- id: T-1\n  title: 'unterminated\n  status: pending\n"),
            Err(PlanParseError::YamlSyntax { line: 3, .. })
        ));
        assert!(matches!(
            TaskGraph::from_str("tasks:\n- id: T-1\n  title: 'ok' trailing\n  status: pending\n"),
            Err(PlanParseError::YamlSyntax { line: 3, .. })
        ));
        assert!(matches!(
            TaskGraph::from_str("tasks:\n- id: T-1\n  title: \"unterminated\n  status: pending\n"),
            Err(PlanParseError::YamlSyntax { line: 3, .. })
        ));
        assert!(matches!(
            TaskGraph::from_str("tasks:\n- id: T-1\n  title: \"ok\" trailing\n  status: pending\n"),
            Err(PlanParseError::YamlSyntax { line: 3, .. })
        ));
        assert!(matches!(
            TaskGraph::from_str(
                "tasks:\n- id: T-1\n  title: \"bad\\qescape\"\n  status: pending\n"
            ),
            Err(PlanParseError::YamlSyntax { line: 3, .. })
        ));
        assert!(matches!(
            TaskGraph::from_str("tasks:\n- id: T-1\n  title: \"dangling\\"),
            Err(PlanParseError::YamlSyntax { line: 3, .. })
        ));
        // Sequence syntax errors.
        assert!(matches!(
            TaskGraph::from_str(
                "tasks:\n- id: T-1\n  title: Ok\n  status: pending\n  depends_on: T-0\n"
            ),
            Err(PlanParseError::YamlSyntax { line: 5, .. })
        ));
        for bad in ["[,]", "[T-0,, T-1]"] {
            let doc =
                format!("tasks:\n- id: T-1\n  title: Ok\n  status: pending\n  depends_on: {bad}\n");
            assert!(matches!(
                TaskGraph::from_str(&doc),
                Err(PlanParseError::YamlSyntax { line: 5, .. })
            ));
        }
        assert!(matches!(
            TaskGraph::from_str(
                "tasks:\n- id: T-1\n  title: Ok\n  status: pending\n  depends_on: ['T-0]\n"
            ),
            Err(PlanParseError::YamlSyntax { line: 5, .. })
        ));
        assert!(matches!(
            TaskGraph::from_str(
                "tasks:\n- id: T-1\n  title: Ok\n  status: pending\n  depends_on:\n    not_dash\n"
            ),
            Err(PlanParseError::YamlSyntax { line: 6, .. })
        ));
        assert!(matches!(
            TaskGraph::from_str(
                "tasks:\n- id: T-1\n  title: Ok\n  status: pending\n  depends_on:\n    - 'T-0'\n      - T-2\n"
            ),
            Err(PlanParseError::YamlSyntax { line: 7, .. })
        ));
        assert!(matches!(
            TaskGraph::from_str(
                "tasks:\n- id: T-1\n  title: Ok\n  status: pending\n  depends_on:\n    - T-0\n    not_dash\n"
            ),
            Err(PlanParseError::YamlSyntax { line: 7, .. })
        ));
        assert!(matches!(
            TaskGraph::from_str("tasks:\n- id: T-1\n   title: Bad indent\n  status: pending\n"),
            Err(PlanParseError::YamlSyntax { line: 3, .. })
        ));
        // Misindented sibling key inside a block scalar must never be absorbed.
        assert!(matches!(
            TaskGraph::from_str(
                "tasks:\n- id: T-A\n  title: Task A\n  description: |\n      Six-space content\n    depends_on: [MISSING]\n  status: pending\n"
            ),
            Err(PlanParseError::YamlSyntax { line: 6, .. })
        ));
        // Tab indentation before content_indent is rejected, while tabs after base_indent are content.
        assert!(matches!(
            TaskGraph::from_str(
                "tasks:\n- id: T-A\n  title: Task A\n  description: |\n    \tbad tab indent\n  status: pending\n"
            ),
            Err(PlanParseError::YamlSyntax { line: 5, .. })
        ));
        let tab_content = TaskGraph::from_str(
            "tasks:\n- id: T-A\n  title: Task A\n  description: |\n    line one\n    \tindented tab\n  status: pending\n",
        );
        assert!(tab_content.is_ok());
        assert_eq!(
            tab_content.ok().and_then(|g| g
                .tasks()
                .first()
                .and_then(|t| t.description().map(|d| d.as_str().to_string()))),
            Some(String::from("line one\n\tindented tab"))
        );
    }

    #[test]
    fn rejects_over_indented_leading_blank_line_in_block_scalar() -> TestResult {
        // Leading all-space blank line deeper than first non-empty content line
        // must be rejected per YAML 1.2 §8.1.1.1 so sibling keys are not absorbed.
        assert!(matches!(
            TaskGraph::from_str(
                "tasks:\n- id: T-A\n  title: Task A\n  description: |\n      \n    depends_on: [A]\n  status: pending\n"
            ),
            Err(PlanParseError::YamlSyntax { line: 6, .. })
        ));
        // Leading blank lines no deeper than the first content line remain valid.
        let valid = TaskGraph::from_str(
            "tasks:\n- id: T-A\n  title: Task A\n  description: |\n    \n      Six-space content\n  status: pending\n",
        )?;
        assert_eq!(
            valid.tasks()[0].description().map(TaskDescription::as_str),
            Some("Six-space content")
        );
        // All-space lines deeper than established `content_indent` carry literal spaces
        // and are NOT chomped as trailing empty lines (YAML 1.2 §8.1.2-8.1.3).
        assert!(matches!(
            TaskGraph::from_str(
                "tasks:\n- id: T-A\n  title: A\n  status: |-\n    pending\n      \n"
            ),
            Err(PlanParseError::InvalidFieldValue { line: 4, field: "status", .. })
        ));
        let spaced_blocks = TaskGraph::from_str(
            "tasks:\n- id: T-LIT\n  title: Lit\n  description: |\n    line1\n      \n    line2\n  status: pending\n- id: T-FOLD\n  title: Fold\n  description: >-\n    line1\n      \n    line2\n  status: pending\n",
        )?;
        assert_eq!(
            spaced_blocks
                .get(&TaskId::from_str("T-LIT")?)
                .and_then(|t| t.description().map(TaskDescription::as_str)),
            Some("line1\n  \nline2")
        );
        assert_eq!(
            spaced_blocks
                .get(&TaskId::from_str("T-FOLD")?)
                .and_then(|t| t.description().map(TaskDescription::as_str)),
            Some("line1\n  \nline2")
        );
        Ok(())
    }

    #[test]
    fn rejects_malformed_nested_git_prerequisites() {
        // Astra High-severity repro: mapping under `git_prerequisites:` must never swallow `depends_on`.
        assert!(matches!(
            TaskGraph::from_str(
                "tasks:\n- id: T-A\n  title: Build\n  status: error\n- id: T-B\n  title: Publish\n  status: pending\n  git_prerequisites:\n    depends_on: [T-A]\n"
            ),
            Err(PlanParseError::YamlSyntax { line: 9, .. })
        ));
        // Non-dash line after a valid prerequisite item at sequence indent.
        assert!(matches!(
            TaskGraph::from_str(&format!(
                "tasks:\n- id: T-1\n  title: Ok\n  status: pending\n  git_prerequisites:\n    - id: T-0\n      revision: {SHA1_A}\n      first_consumer: {SHA1_B}\n    depends_on: [T-0]\n"
            )),
            Err(PlanParseError::YamlSyntax { line: 9, .. })
        ));
        // Inconsistent indentation between prerequisite sequence items.
        assert!(matches!(
            TaskGraph::from_str(&format!(
                "tasks:\n- id: T-1\n  title: Ok\n  status: pending\n  git_prerequisites:\n    - id: T-0\n      revision: {SHA1_A}\n      first_consumer: {SHA1_B}\n   - id: T-2\n"
            )),
            Err(PlanParseError::YamlSyntax { line: 9, .. })
        ));
        // Inconsistent indentation inside one prerequisite mapping.
        assert!(matches!(
            TaskGraph::from_str(&format!(
                "tasks:\n- id: T-1\n  title: Ok\n  status: pending\n  git_prerequisites:\n  - id: 'T-0'\n     revision: {SHA1_A}\n"
            )),
            Err(PlanParseError::YamlSyntax { line: 7, .. })
        ));
        // Scalar entry instead of mapping.
        assert!(matches!(
            TaskGraph::from_str(
                "tasks:\n- id: T-1\n  title: Ok\n  status: pending\n  git_prerequisites:\n  - not_a_mapping\n"
            ),
            Err(PlanParseError::YamlSyntax { line: 6, .. })
        ));
        // Unknown field, duplicate field, missing required `id`, invalid `id`, invalid `revision`.
        assert!(matches!(
            TaskGraph::from_str(
                "tasks:\n- id: T-1\n  title: Ok\n  status: pending\n  git_prerequisites:\n  - id: T-0\n    depends_on: [T-0]\n"
            ),
            Err(PlanParseError::InvalidFieldValue { line: 7, field: "git_prerequisites", .. })
        ));
        assert!(matches!(
            TaskGraph::from_str(
                "tasks:\n- id: T-1\n  title: Ok\n  status: pending\n  git_prerequisites:\n  - id: T-0\n    id: T-2\n"
            ),
            Err(PlanParseError::InvalidFieldValue { line: 7, field: "git_prerequisites", .. })
        ));
        assert!(matches!(
            TaskGraph::from_str(&format!(
                "tasks:\n- id: T-1\n  title: Ok\n  status: pending\n  git_prerequisites:\n  - revision: {SHA1_A}\n    first_consumer: {SHA1_B}\n"
            )),
            Err(PlanParseError::InvalidFieldValue { line: 6, field: "git_prerequisites", .. })
        ));
        assert!(matches!(
            TaskGraph::from_str(
                "tasks:\n- id: T-1\n  title: Ok\n  status: pending\n  git_prerequisites:\n  - id: 'bad id'\n"
            ),
            Err(PlanParseError::InvalidFieldValue { line: 6, field: "git_prerequisites", .. })
        ));
        assert!(matches!(
            TaskGraph::from_str(
                "tasks:\n- id: T-1\n  title: Ok\n  status: pending\n  git_prerequisites:\n  - id: T-0\n    revision: ''\n"
            ),
            Err(PlanParseError::InvalidFieldValue { line: 7, field: "git_prerequisites", .. })
        ));
        // Exceeding MAX_DEPENDS_PER_TASK prerequisite entries fails while streaming.
        let mut too_many = String::from(
            "tasks:\n- id: T-1\n  title: Ok\n  status: pending\n  git_prerequisites:\n",
        );
        for i in 0..=MAX_DEPENDS_PER_TASK {
            let _ = writeln!(
                too_many,
                "  - id: P-{i}\n    revision: {SHA1_A}\n    first_consumer: {SHA1_B}"
            );
        }
        assert!(matches!(
            TaskGraph::from_str(&too_many),
            Err(PlanParseError::InvalidFieldValue { field: "git_prerequisites", .. })
        ));
    }

    #[test]
    fn rejects_invalid_git_revisions_and_incomplete_or_duplicate_prerequisites() {
        let uppercase_sha1 = "A".repeat(40);
        let bad_hex_sha1 = format!("{}g", "a".repeat(39));
        let short_sha1 = "1111111".to_string();
        let len_39 = "a".repeat(39);
        let len_41 = "a".repeat(41);
        let len_63 = "a".repeat(63);
        let len_65 = "a".repeat(65);
        let trailing_space = format!("\"{SHA1_A} \"");

        for bad_oid in [
            short_sha1.as_str(),
            uppercase_sha1.as_str(),
            bad_hex_sha1.as_str(),
            len_39.as_str(),
            len_41.as_str(),
            len_63.as_str(),
            len_65.as_str(),
            trailing_space.as_str(),
        ] {
            let base_doc = format!(
                "tasks:\n- id: T-1\n  title: Ok\n  status: pending\n  git_base_revision: {bad_oid}\n"
            );
            assert!(matches!(
                TaskGraph::from_str(&base_doc),
                Err(PlanParseError::InvalidFieldValue { line: 5, field: "git_base_revision", .. })
            ));
            let head_doc = format!(
                "tasks:\n- id: T-1\n  title: Ok\n  status: pending\n  git_head_revision: {bad_oid}\n"
            );
            assert!(matches!(
                TaskGraph::from_str(&head_doc),
                Err(PlanParseError::InvalidFieldValue { line: 5, field: "git_head_revision", .. })
            ));
            let prereq_rev_doc = format!(
                "tasks:\n- id: T-1\n  title: Ok\n  status: pending\n  git_prerequisites:\n  - id: T-0\n    revision: {bad_oid}\n    first_consumer: {SHA1_B}\n"
            );
            assert!(matches!(
                TaskGraph::from_str(&prereq_rev_doc),
                Err(PlanParseError::InvalidFieldValue { line: 7, field: "git_prerequisites", .. })
            ));
            let prereq_fc_doc = format!(
                "tasks:\n- id: T-1\n  title: Ok\n  status: pending\n  git_prerequisites:\n  - id: T-0\n    revision: {SHA1_A}\n    first_consumer: {bad_oid}\n"
            );
            assert!(matches!(
                TaskGraph::from_str(&prereq_fc_doc),
                Err(PlanParseError::InvalidFieldValue { line: 8, field: "git_prerequisites", .. })
            ));
        }

        // Missing required `revision` or `first_consumer` on prerequisite entry.
        assert!(matches!(
            TaskGraph::from_str(&format!(
                "tasks:\n- id: T-1\n  title: Ok\n  status: pending\n  git_prerequisites:\n  - id: T-0\n    first_consumer: {SHA1_B}\n"
            )),
            Err(PlanParseError::InvalidFieldValue { line: 6, field: "git_prerequisites", .. })
        ));
        assert!(matches!(
            TaskGraph::from_str(&format!(
                "tasks:\n- id: T-1\n  title: Ok\n  status: pending\n  git_prerequisites:\n  - id: T-0\n    revision: {SHA1_A}\n"
            )),
            Err(PlanParseError::InvalidFieldValue { line: 6, field: "git_prerequisites", .. })
        ));
        // Duplicate prerequisite `id` within the same task.
        assert!(matches!(
            TaskGraph::from_str(&format!(
                "tasks:\n- id: T-1\n  title: Ok\n  status: pending\n  git_prerequisites:\n  - id: T-0\n    revision: {SHA1_A}\n    first_consumer: {SHA1_B}\n  - id: T-0\n    revision: {SHA1_B}\n    first_consumer: {SHA1_A}\n"
            )),
            Err(PlanParseError::InvalidFieldValue { line: 9, field: "git_prerequisites", .. })
        ));
    }

    #[test]
    fn rejects_unicode_and_quoted_whitespace_in_status_id_and_syntax() {
        // Regression: decoded Unicode whitespace like U+00A0 NBSP or U+2003 EM SPACE
        // must NEVER be trimmed into valid `TaskStatus::Completed` or `TaskId`.
        assert!(matches!(
            TaskGraph::from_str("tasks:\n- id: T-A\n  title: A\n  status: \"completed\\u00A0\"\n"),
            Err(PlanParseError::InvalidFieldValue { line: 4, field: "status", .. })
        ));
        assert!(matches!(
            TaskGraph::from_str("tasks:\n- id: T-A\n  title: A\n  status: \"completed\\u2003\"\n"),
            Err(PlanParseError::InvalidFieldValue { line: 4, field: "status", .. })
        ));
        assert!(matches!(
            TaskGraph::from_str("tasks:\n- id: T-A\n  title: A\n  status: \"completed \"\n"),
            Err(PlanParseError::InvalidFieldValue { line: 4, field: "status", .. })
        ));
        assert!(matches!(
            TaskGraph::from_str("tasks:\n- id: T-A\n  title: A\n  status: completed\u{00A0}\n"),
            Err(PlanParseError::InvalidFieldValue { line: 4, field: "status", .. })
        ));
        assert!(matches!(
            TaskGraph::from_str("tasks:\n- id: \"T-A\\u00A0\"\n  title: A\n  status: pending\n"),
            Err(PlanParseError::InvalidFieldValue { line: 2, field: "id", .. })
        ));
        assert!(matches!(
            TaskGraph::from_str("tasks:\n- id: T-A\u{00A0}\n  title: A\n  status: pending\n"),
            Err(PlanParseError::InvalidFieldValue { line: 2, field: "id", .. })
        ));
        assert!(matches!(
            TaskGraph::from_str(
                "tasks:\n- id: T-A\n  title: A\n  status: pending\n  depends_on: [\"T-A\\u00A0\"]\n"
            ),
            Err(PlanParseError::InvalidFieldValue { line: 5, field: "depends_on", .. })
        ));
        assert!(matches!(
            TaskGraph::from_str(
                "tasks:\n- id: T-A\n  title: A\n  status: pending\n  depends_on: [T-A\u{00A0}]\n"
            ),
            Err(PlanParseError::InvalidFieldValue { line: 5, field: "depends_on", .. })
        ));
        // Trailing comment after a quoted scalar requires YAML whitespace before `#`.
        assert!(matches!(
            TaskGraph::from_str("tasks:\n- id: T-A\n  title: 'ok'#bad\n  status: pending\n"),
            Err(PlanParseError::YamlSyntax { line: 3, .. })
        ));
        assert!(matches!(
            TaskGraph::from_str(
                "tasks:\n- id: T-A\n  title: \"ok\"\u{00A0}#bad\n  status: pending\n"
            ),
            Err(PlanParseError::YamlSyntax { line: 3, .. })
        ));
        // Valid quoted scalar followed by YAML space and `# comment` remains valid.
        assert!(
            TaskGraph::from_str(
                "tasks:\n- id: T-A\n  title: 'ok' # valid comment\n  status: \"completed\" # done\n"
            )
            .is_ok()
        );
    }

    #[test]
    fn rejects_invalid_unicode_escapes() {
        for bad in [
            "\"\\x\"",
            "\"\\x1\"",
            "\"\\x1G\"",
            "\"\\xG1\"",
            "\"bad\\xescape\"",
            "\"\\u12",
            "\"\\u123G\"",
            "\"\\uD800\"",
            "\"\\U00110000\"",
        ] {
            let doc = format!("tasks:\n- id: T-1\n  title: {bad}\n  status: pending\n");
            assert!(
                matches!(
                    TaskGraph::from_str(&doc),
                    Err(PlanParseError::YamlSyntax { line: 3, .. })
                ),
                "expected YamlSyntax for `{bad}`"
            );
        }
    }

    #[test]
    fn rejects_malformed_multiline_continuations() {
        // Misindented sibling mapping key must not be absorbed into a multiline plain scalar.
        assert!(matches!(
            TaskGraph::from_str(
                "tasks:\n- id: T-A\n  title: Task A\n    depends_on: [MISSING]\n  status: pending\n"
            ),
            Err(PlanParseError::YamlSyntax { line: 4, .. })
        ));
        // Unterminated single-quoted scalar hitting `...`, `---`, or EOF fails cleanly.
        assert!(matches!(
            TaskGraph::from_str("tasks:\n- id: T-1\n  title: 'unterminated\n...\n"),
            Err(PlanParseError::YamlSyntax { line: 3, .. })
        ));
        assert!(matches!(
            TaskGraph::from_str("tasks:\n- id: T-1\n  title: 'unterminated\n---\n"),
            Err(PlanParseError::YamlSyntax { line: 3, .. })
        ));
        assert!(matches!(
            TaskGraph::from_str("tasks:\n- id: T-1\n  title: 'unterminated\n"),
            Err(PlanParseError::YamlSyntax { line: 3, .. })
        ));
        // Escaped newline hitting sibling indent fails closed.
        assert!(matches!(
            TaskGraph::from_str("tasks:\n- id: T-1\n  title: \"escaped\\\n  status: pending\"\n"),
            Err(PlanParseError::YamlSyntax { line: 3, .. })
        ));
    }

    #[test]
    fn rejects_malformed_plain_scalar_indicators() {
        for bad_title in [
            "[broken",
            "{broken",
            "]broken",
            "}broken",
            ",broken",
            "&anchor",
            "*alias",
            "!tag",
            "%directive",
            "@reserved",
            "`reserved",
            "- item",
            "? key",
            ": value",
            "-",
            "key: value",
            "trailing:",
        ] {
            let doc = format!("tasks:\n- id: T-1\n  title: {bad_title}\n  status: pending\n");
            assert!(
                matches!(
                    TaskGraph::from_str(&doc),
                    Err(PlanParseError::YamlSyntax { line: 3, .. })
                ),
                "expected YamlSyntax for title `{bad_title}`"
            );
        }
        assert!(matches!(
            TaskGraph::from_str(
                "tasks:\n- id: T-1\n  title: Ok\n  status: pending\n  depends_on: [T-0, [nested]]\n"
            ),
            Err(PlanParseError::YamlSyntax { line: 5, .. })
        ));
        // Plain scalars with non-whitespace after `-` or `:` remain valid (e.g. `antigravity:worker`, `-flag`).
        assert!(
                TaskGraph::from_str(
                    "tasks:\n- id: T-1\n  title: -flag and https://example.com\n  status: pending\n  assignee: antigravity:worker-1\n"
                )
                .is_ok()
            );
    }

    #[test]
    fn rejects_invalid_block_scalar_headers_and_shallow_explicit_indent() {
        assert!(matches!(
            TaskGraph::from_str(
                "tasks:\n- id: T-A\n  title: Task A\n  description: |2-\n   three-spaces\n  status: pending\n"
            ),
            Err(PlanParseError::YamlSyntax { line: 5, .. })
        ));
        for bad_header in ["|0", "|10", "|--", "|++", "|bad", ">+-", ">22"] {
            let doc = format!(
                "tasks:\n- id: T-A\n  title: Task A\n  description: {bad_header}\n    body\n  status: pending\n"
            );
            assert!(matches!(
                TaskGraph::from_str(&doc),
                Err(PlanParseError::YamlSyntax { line: 4, .. })
            ));
        }
    }

    #[test]
    fn rejects_dos_caps_cycles_indented_trailing_and_edge_cases() {
        // Oversized raw `&str` is rejected before copying into a heap `String`.
        let oversized = "a".repeat(MAX_PLAN_YAML_BYTES + 1);
        assert!(matches!(
            TaskGraph::from_str(&oversized),
            Err(PlanParseError::InvalidYamlDocument(_))
        ));

        // Exceeding MAX_PLAN_TASKS during parse fails eagerly.
        let mut too_many = String::from("tasks:\n");
        for i in 0..=MAX_PLAN_TASKS {
            let _ = writeln!(too_many, "- id: T-{i}\n  title: Task {i}\n  status: pending");
        }
        if let Ok(plan_yaml) = PlanYaml::try_new(too_many) {
            assert!(matches!(
                parse_plan_yaml(&plan_yaml),
                Err(PlanParseError::InvalidGraph(TaskGraphError::TooManyTasks { .. }))
            ));
        }

        // Exceeding MAX_DEPENDS_PER_TASK in inline and block sequences fails while streaming.
        let deps: Vec<String> = (0..=MAX_DEPENDS_PER_TASK).map(|i| format!("D-{i}")).collect();
        let too_many_deps = format!(
            "tasks:\n- id: T-HEAVY\n  title: Heavy\n  status: pending\n  depends_on: [{}]\n",
            deps.join(", ")
        );
        assert!(matches!(
            TaskGraph::from_str(&too_many_deps),
            Err(PlanParseError::InvalidFieldValue { field: "depends_on", .. })
        ));

        // Massive sub-1-MiB inline dependency list fails eagerly on item 65 without full scan.
        let massive_inline = format!(
            "tasks:\n- id: T-MASSIVE\n  title: Massive\n  status: pending\n  depends_on: [{}]\n",
            "a,".repeat(50_000) + "a"
        );
        assert!(massive_inline.len() < MAX_PLAN_YAML_BYTES);
        assert!(matches!(
            TaskGraph::from_str(&massive_inline),
            Err(PlanParseError::InvalidFieldValue { field: "depends_on", .. })
        ));

        let mut too_many_block_deps = String::from(
            "tasks:\n- id: T-BLOCK\n  title: Heavy block\n  status: pending\n  depends_on:\n",
        );
        for i in 0..=MAX_DEPENDS_PER_TASK {
            let _ = writeln!(too_many_block_deps, "  - D-{i}");
        }
        assert!(matches!(
            TaskGraph::from_str(&too_many_block_deps),
            Err(PlanParseError::InvalidFieldValue { field: "depends_on", .. })
        ));

        // Cycle inside valid YAML triggers `From<TaskGraphError>`.
        assert!(matches!(
            TaskGraph::from_str(
                "tasks:\n- id: T-A\n  title: A\n  status: pending\n  depends_on: [T-B]\n- id: T-B\n  title: B\n  status: pending\n  depends_on: [T-A]\n"
            ),
            Err(PlanParseError::InvalidGraph(TaskGraphError::CycleDetected { .. }))
        ));

        // Indented task sequence followed by top-level key (`indent < list_indent`)
        // and over-indented sibling item (`indent > list_indent`).
        assert!(matches!(
            TaskGraph::from_str(
                "tasks:\n  - id: T-1\n    title: A\n    status: pending\nextra: 1\n"
            ),
            Err(PlanParseError::UnknownTopLevelKey { line: 5, .. })
        ));
        assert!(matches!(
            TaskGraph::from_str(
                "tasks:\n  - id: T-1\n    title: A\n    status: pending\n   - id: T-2\n"
            ),
            Err(PlanParseError::YamlSyntax { line: 5, .. })
        ));

        // Empty block scalar fails `TaskDescription` validation cleanly.
        assert!(matches!(
            TaskGraph::from_str(
                "tasks:\n- id: T-1\n  title: Empty block\n  description: |\n  status: pending\n"
            ),
            Err(PlanParseError::InvalidFieldValue { field: "description", .. })
        ));

        // Escaped quotes inside inline sequences split cleanly and then fail TaskId validation.
        assert!(matches!(
            TaskGraph::from_str(
                "tasks:\n- id: T-1\n  title: Escaped single\n  status: pending\n  depends_on: ['T-''1', T-2]\n"
            ),
            Err(PlanParseError::InvalidFieldValue { field: "depends_on", .. })
        ));
        assert!(matches!(
            TaskGraph::from_str(
                "tasks:\n- id: T-1\n  title: Escaped double\n  status: pending\n  depends_on: [\"T-\\\"2\", T-3]\n"
            ),
            Err(PlanParseError::InvalidFieldValue { field: "depends_on", .. })
        ));
    }

    #[test]
    fn rejects_raw_unicode_line_separators_and_null_tokens_on_required_fields() {
        // Raw U+0085, U+2028, and U+2029 after inline comments or between fields must fail closed.
        for sep in ['\u{0085}', '\u{2028}', '\u{2029}'] {
            let comment_smuggle = format!(
                "tasks:\n- id: A\n  title: Build\n  status: error\n- id: B\n  title: Publish\n  status: pending # blocked{sep}  depends_on: [A]\n"
            );
            assert!(
                matches!(
                    TaskGraph::from_str(&comment_smuggle),
                    Err(PlanParseError::YamlSyntax { line: 7, .. })
                ),
                "expected YamlSyntax for raw U+{:04X}",
                u32::from(sep)
            );

            let task_boundary = format!(
                "tasks:\n- id: A\n  title: Build\n  status: pending{sep}- id: B\n  title: Next\n  status: pending\n"
            );
            assert!(
                matches!(
                    TaskGraph::from_str(&task_boundary),
                    Err(PlanParseError::YamlSyntax { line: 4, .. })
                ),
                "expected YamlSyntax at task boundary for raw U+{:04X}",
                u32::from(sep)
            );
        }

        // Bare CR (`\r` not followed by `\n`) and valid non-control 0xC2/0xE2-prefixed UTF-8
        // (e.g. U+00A9 `©` and U+2192 `→` in a comment) pass line splitting cleanly.
        let bare_cr_and_latin =
            "tasks:\r- id: A\r  title: Build # \u{00A9} \u{2192} 2026\r  status: pending\r";
        let parsed = TaskGraph::from_str(bare_cr_and_latin);
        assert!(
            parsed.is_ok(),
            "bare CR and U+00A9/U+2192 comment should parse cleanly: {parsed:?}"
        );

        // Null tokens on required fields and dependencies must fail closed.
        for null_tok in ["~", "null", "Null", "NULL"] {
            assert!(matches!(
                TaskGraph::from_str(&format!(
                    "tasks:\n- id: {null_tok}\n  title: Ok\n  status: pending\n"
                )),
                Err(PlanParseError::InvalidFieldValue { field: "id", .. })
            ));
            assert!(matches!(
                TaskGraph::from_str(&format!(
                    "tasks:\n- id: A\n  title: {null_tok}\n  status: pending\n"
                )),
                Err(PlanParseError::InvalidFieldValue { field: "title", .. })
            ));
            assert!(matches!(
                TaskGraph::from_str(&format!(
                    "tasks:\n- id: A\n  title: Ok\n  status: {null_tok}\n"
                )),
                Err(PlanParseError::InvalidFieldValue { field: "status", .. })
            ));
            assert!(matches!(
                TaskGraph::from_str(&format!(
                    "tasks:\n- id: A\n  title: Ok\n  status: pending\n  depends_on: [{null_tok}]\n"
                )),
                Err(PlanParseError::InvalidFieldValue { field: "depends_on", .. })
            ));
            assert!(matches!(
                TaskGraph::from_str(&format!(
                    "tasks:\n- id: A\n  title: Ok\n  status: pending\n  depends_on:\n  - {null_tok}\n"
                )),
                Err(PlanParseError::InvalidFieldValue { field: "depends_on", .. })
            ));
        }
    }

    #[test]
    fn parses_next_line_flow_sequences_and_multiline_quoted_continuations() {
        // 1. Next-line indented flow-sequence opener with trailing comma.
        let next_line = "\
tasks:
- id: T-A
  title: Alpha
  status: pending
- id: T-B
  title: Beta
  status: pending
  depends_on:
    [T-A,
     ]
";
        let parsed = TaskGraph::from_str(next_line);
        assert!(parsed.is_ok(), "unexpected error: {parsed:?}");
        if let (Ok(graph), Ok(tb_id)) = (parsed, TaskId::from_str("T-B")) {
            let tb = graph.get(&tb_id);
            assert_eq!(
                tb.map(|t| t.depends_on().iter().map(TaskId::as_str).collect::<Vec<_>>()),
                Some(vec!["T-A"])
            );
        }

        // 2. Multiline double-quoted escaped continuation inside flow sequence.
        let escaped_quote = "\
tasks:
- id: T-A
  title: Alpha
  status: pending
- id: T-B
  title: Beta
  status: pending
  depends_on: [\"T-\\
    A\", # inline comment after comma
    ]
";
        let parsed_q = TaskGraph::from_str(escaped_quote);
        assert!(parsed_q.is_ok(), "unexpected error: {parsed_q:?}");
        if let (Ok(graph), Ok(tb_id)) = (parsed_q, TaskId::from_str("T-B")) {
            let tb = graph.get(&tb_id);
            assert_eq!(
                tb.map(|t| t.depends_on().iter().map(TaskId::as_str).collect::<Vec<_>>()),
                Some(vec!["T-A"])
            );
        }

        // 3. Multiline single-quoted scalar folds newline to space and reports InvalidFieldValue.
        let single_multiline = "\
tasks:
- id: T-A
  title: Alpha
  status: pending
- id: T-B
  title: Beta
  status: pending
  depends_on: ['T-
    A']
";
        assert!(matches!(
            TaskGraph::from_str(single_multiline),
            Err(PlanParseError::InvalidFieldValue { line: 8, field: "depends_on", .. })
        ));
    }

    #[test]
    fn preserves_physical_line_numbers_and_cap_order_in_multiline_flow_sequences() {
        use core::fmt::Write as _;

        // 1. Empty element on physical line 10 reports line 10 (not opener line 8).
        let empty_on_line_10 = "\
tasks:
- id: T-A
  title: Alpha
  status: pending
- id: T-B
  title: Beta
  status: pending
  depends_on: [
    T-A,
    ,
    T-A]
";
        assert!(matches!(
            TaskGraph::from_str(empty_on_line_10),
            Err(PlanParseError::YamlSyntax { line: 10, .. })
        ));

        // 2. Nested flow sequence after 65 valid elements (plain, single-quoted, or
        //    double-quoted 65th element) must not mask the earlier cap error.
        for quote in ["", "'", "\""] {
            let mut over_cap = String::from(
                "tasks:\n- id: T-BIG\n  title: Big\n  status: pending\n  depends_on: [\n",
            );
            for idx in 0..symbiote_plan::MAX_DEPENDS_PER_TASK {
                let _ = writeln!(over_cap, "    D-{idx},");
            }
            let _ = writeln!(over_cap, "    {quote}D-64{quote},");
            over_cap.push_str("    [nested]\n  ]\n");
            assert!(matches!(
                TaskGraph::from_str(&over_cap),
                Err(PlanParseError::InvalidFieldValue { field: "depends_on", .. })
            ));
        }

        // 3. Plain item with inline comment and missing comma or mid-item flow indicator.
        let plain_comment = "\
tasks:
- id: T-A
  title: Alpha
  status: pending
- id: T-B
  title: Beta
  status: pending
  depends_on: [T-A # comment
    ]
";
        assert!(TaskGraph::from_str(plain_comment).is_ok());

        let missing_comma = "\
tasks:
- id: T-A
  title: Alpha
  status: pending
- id: T-B
  title: Beta
  status: pending
  depends_on: ['T-A' 'T-A']
";
        assert!(matches!(
            TaskGraph::from_str(missing_comma),
            Err(PlanParseError::YamlSyntax { line: 8, .. })
        ));

        let mid_flow = "\
tasks:
- id: T-A
  title: Alpha
  status: pending
  depends_on: [T-A{bad}]
";
        assert!(matches!(
            TaskGraph::from_str(mid_flow),
            Err(PlanParseError::YamlSyntax { line: 5, .. })
        ));

        // 4. Unterminated multiline flow sequence hitting EOF or doc marker reports opener line.
        for unterminated in [
            "tasks:\n- id: T-A\n  title: Alpha\n  status: pending\n  depends_on: [\n    T-A,\n",
            "tasks:\n- id: T-A\n  title: Alpha\n  status: pending\n  depends_on: [\n    T-A,\n...\n",
            "tasks:\n- id: T-A\n  title: Alpha\n  status: pending\n  depends_on: [\n    T-A,\n---\n",
        ] {
            assert!(matches!(
                TaskGraph::from_str(unterminated),
                Err(PlanParseError::YamlSyntax { line: 5, .. })
            ));
        }
    }
}

mod parse_plan_yaml {
    use super::*;

    fn parse_str(raw: &str) -> Result<TaskGraph, PlanParseError> {
        let yaml = PlanYaml::try_new(String::from(raw))
            .map_err(|err| PlanParseError::InvalidYamlDocument(err.to_string()))?;
        parse_plan_yaml(&yaml)
    }

    #[test]
    fn parses_valid_decision_blocks_empty_mappings_and_nulls() -> TestResult {
        let doc = "\
tasks:
- id: T-Q-1
  title: Architectural decision
  status: completed
  assignee: https://github.com/dkubb
  decision:
    answer: (1) Gate atlas routing behind a feature; (2) Extract leaf crate with Fact::JobSubmitted
    decision_maker: Dan Kubb (https://github.com/dkubb)
    evidence: Explicit user answers recorded during triage.
- id: T-Q-2
  title: Decision before sibling field and multiline block scalars
  decision:
    evidence: |
      Recorded in review
      with line two
    answer: >-
      Keep single canonical
      domain type
    decision_maker:
      'Dan Kubb'
  status: completed
  depends_on: [T-Q-1]
- id: T-Q-3
  title: Inline empty and null decision variants
  status: pending
  decision: {} # empty decision mapping
- id: T-Q-4
  title: Explicit null decision
  status: pending
  decision: null
- id: T-Q-5
  title: Tilde null decision
  status: pending
  decision: ~
- id: T-Q-6
  title: Bare empty decision followed by sibling
  decision:
  status: pending
- id: T-Q-7
  title: Bare empty decision before document end
  status: pending
  decision:
...
";
        let graph = parse_str(doc)?;
        assert_eq!(graph.len(), 7);
        let q2 = graph.get(&TaskId::from_str("T-Q-2")?).ok_or("missing T-Q-2")?;
        assert_eq!(q2.status(), TaskStatus::Completed);
        assert_eq!(q2.depends_on(), &[TaskId::from_str("T-Q-1")?]);

        let at_dots = "\
tasks:
- id: T-D1
  title: Decision at dots
  status: completed
  decision:
    answer: Keep it
    decision_maker: Dan
    evidence: Triage notes
...
";
        assert_eq!(parse_str(at_dots)?.len(), 1);

        let at_eof = "\
tasks:
- id: T-D2
  title: Decision at EOF
  status: completed
  decision:
    answer: Keep it
    decision_maker: Dan
    evidence: Triage notes";
        assert_eq!(parse_str(at_eof)?.len(), 1);
        Ok(())
    }

    #[test]
    fn rejects_malformed_incomplete_unknown_and_duplicate_decision_blocks() {
        for inline_bad in ["approved", "[]", "'yes'"] {
            let raw = alloc::format!(
                "tasks:\n- id: T-1\n  title: Bad inline\n  status: completed\n  decision: {inline_bad}\n"
            );
            assert!(matches!(parse_str(&raw), Err(PlanParseError::YamlSyntax { line: 5, .. })));
        }

        assert!(matches!(
            parse_str(
                "tasks:\n- id: T-1\n  title: Bad indent\n  status: completed\n  decision:\n    answer: ok\n      decision_maker: Dan\n    evidence: note\n"
            ),
            Err(PlanParseError::YamlSyntax { line: 7, .. })
        ));
        assert!(matches!(
            parse_str(
                "tasks:\n- id: T-1\n  title: Bad dedent\n  status: completed\n  decision:\n      answer: ok\n    decision_maker: Dan\n      evidence: note\n"
            ),
            Err(PlanParseError::YamlSyntax { line: 7, .. })
        ));
        assert!(matches!(
            parse_str(
                "tasks:\n- id: T-1\n  title: Bad tab\n  status: completed\n  decision:\n\tanswer: ok\n"
            ),
            Err(PlanParseError::YamlSyntax { line: 6, .. })
        ));
        assert!(matches!(
            parse_str(
                "tasks:\n- id: T-1\n  title: Bad entry\n  status: completed\n  decision:\n    not-a-mapping\n"
            ),
            Err(PlanParseError::YamlSyntax { line: 6, .. })
        ));

        assert!(matches!(
            parse_str(
                "tasks:\n- id: T-1\n  title: Unknown subfield\n  status: completed\n  decision:\n    answer: ok\n    decision_maker: Dan\n    evidence: note\n    rationale: extra\n"
            ),
            Err(PlanParseError::InvalidFieldValue { line: 9, field: "decision", ref detail })
                if detail.contains("unknown decision field")
        ));

        assert!(matches!(
            parse_str(
                "tasks:\n- id: T-1\n  title: Dup subfield\n  status: completed\n  decision:\n    answer: first\n    answer: second\n    decision_maker: Dan\n    evidence: note\n"
            ),
            Err(PlanParseError::InvalidFieldValue { line: 7, field: "decision", ref detail })
                if detail.contains("duplicate decision field")
        ));

        for (omitted, snippet) in [
            ("answer", "    decision_maker: Dan\n    evidence: note\n"),
            ("decision_maker", "    answer: ok\n    evidence: note\n"),
            ("evidence", "    answer: ok\n    decision_maker: Dan\n"),
        ] {
            let raw = alloc::format!(
                "tasks:\n- id: T-1\n  title: Missing {omitted}\n  status: completed\n  decision:\n{snippet}"
            );
            assert!(matches!(
                parse_str(&raw),
                Err(PlanParseError::InvalidFieldValue { line: 5, field: "decision", ref detail })
                    if detail.contains(omitted)
            ));
        }

        assert!(matches!(
            parse_str(
                "tasks:\n- id: T-1\n  title: Null answer\n  status: completed\n  decision:\n    answer: null\n    decision_maker: Dan\n    evidence: note\n"
            ),
            Err(PlanParseError::InvalidFieldValue { line: 6, field: "decision", .. })
        ));
        assert!(matches!(
            parse_str(
                "tasks:\n- id: T-1\n  title: Blank evidence\n  status: completed\n  decision:\n    answer: ok\n    decision_maker: Dan\n    evidence: '   '\n"
            ),
            Err(PlanParseError::InvalidFieldValue { line: 8, field: "decision", .. })
        ));
        let oversized = "x".repeat(16_385);
        let raw_oversized = alloc::format!(
            "tasks:\n- id: T-1\n  title: Huge answer\n  status: completed\n  decision:\n    answer: {oversized}\n    decision_maker: Dan\n    evidence: note\n"
        );
        assert!(matches!(
            parse_str(&raw_oversized),
            Err(PlanParseError::InvalidFieldValue { line: 6, field: "decision", .. })
        ));

        assert!(matches!(
            parse_str(
                "tasks:\n- id: T-1\n  title: Dup decision\n  status: completed\n  decision: {}\n  decision: null\n"
            ),
            Err(PlanParseError::DuplicateField { line: 6, ref field }) if field == "decision"
        ));
    }

    #[test]
    fn covers_tab_indentation_doc_marker_comment_and_flow_edge_cases() {
        // Non-whitespace after `---` is not a doc marker.
        assert!(matches!(
            parse_str("---foo\ntasks: []\n"),
            Err(PlanParseError::YamlSyntax { line: 1, .. })
        ));
        // Duplicate top-level `tasks` key.
        assert!(matches!(
            parse_str("tasks: []\ntasks: []\n"),
            Err(PlanParseError::DuplicateTopLevelKey { line: 2, ref key }) if key == "tasks"
        ));
        // Tab indentation on top-level, trailing content, tasks list, task field, depends_on,
        // plain scalar continuation, empty scalar lookahead, quoted continuation, flow continuation,
        // and git_prerequisites.
        for bad in [
            "\ttasks: []\n",
            "tasks: []\n\tfoo: bar\n",
            "tasks: []\nnot_a_mapping\n",
            "tasks:\nfoo\n",
            "tasks:\nfoo:bar\n",
            "tasks:\n  - id: 'T-1'\n    title: 'A'\n    status: 'pending'\n\t- id: 'T-2'\n",
            "tasks:\n  - id: 'T-1'\n\ttitle: 'A'\n    status: 'pending'\n",
            "tasks:\n  - id: T-1\n    title: A\n    status: pending\n    depends_on:\n\t- T-0\n",
            "tasks:\n  - id: T-1\n    title: hello\n\tworld\n    status: pending\n",
            "tasks:\n  - id: T-1\n    title: A\n    description:\n\tfoo\n    status: pending\n",
            "tasks:\n  - id: T-1\n    title: \"hello\n\tworld\"\n    status: pending\n",
            "tasks:\n  - id: T-1\n    title: A\n    status: pending\n    depends_on: [\n\tT-0]\n",
            "tasks:\n  - id: T-1\n    title: A\n    status: pending\n    depends_on: [\n    T-0]\n",
            "tasks:\n  - id: T-1\n    title: A\n    status: pending\n    depends_on: [#foo]\n",
            "tasks:\n  - id: T-1\n    title: A\n    status: pending\n    depends_on: [T-0#bar]\n",
            "tasks:\n  - id: T-1\n    title: A\n    status: pending\n    depends_on: [&bad]\n",
            "tasks:\n  - id: T-1\n    title: A\n    status: pending\n    depends_on: [a: b]\n",
            "tasks:\n  - id: T-1\n    title: A\n    status: pending\n    depends_on: [] junk\n",
            "tasks:\n  - id: T-1\n    title: A\n    status: pending\n    depends_on: [\"\\z\"]\n",
            "tasks:\n  - id: T-1\n    title: A\n    status: pending\n    depends_on: [T-0\n",
            "tasks:\n  - id: T-1\n    title: A\n    status: pending\n    depends_on: [T-0] junk\n",
            "tasks:\n  - id: T-1\n    title: A\n    status: pending\n    git_prerequisites:\n\t- id: T-0\n",
            "tasks:\n  - id: T-1\n    title: A\n    status: pending\n    git_prerequisites:\n      - \tid: T-0\n",
            "tasks:\n  - id: T-1\n    title: A\n    status: pending\n    git_prerequisites:\n      - id: 'T-0'\n\trevision: '0123456789abcdef0123456789abcdef01234567'\n",
            "tasks:\n  - id: T-1\n    title: A\n    status: pending\n    git_prerequisites:\n      - id: null\n",
            "tasks:\n  - id: T-1\n    title: hello\n---\n    status: pending\n",
            "tasks:\n  - id: T-1\n    title: A\n    description:\n---\n    status: pending\n",
        ] {
            assert!(parse_str(bad).is_err(), "expected parse error for:\n{bad}");
        }

        // Tab after colon is valid YAML whitespace.
        assert_eq!(parse_str("tasks:\t[]\n").map(|g| g.tasks().len()), Ok(0));

        // `#` not preceded by whitespace is part of plain scalar, not a comment;
        // trailing tab before single-quoted line break is trimmed.
        let parsed = parse_str(
            "tasks:\n  - id: T-1\n    title: foo#bar\n    description: 'hello\t\n      world'\n    status: pending\n",
        );
        assert_eq!(parsed.as_ref().map(|g| g.tasks()[0].title().as_str()), Ok("foo#bar"));
        assert_eq!(
            parsed
                .as_ref()
                .ok()
                .and_then(|g| g.tasks()[0].description().map(TaskDescription::as_str)),
            Some("hello world")
        );
    }

    #[test]
    fn accepts_valid_evidence_waived_and_rejects_empty_or_duplicate() -> TestResult {
        let with_waiver = TaskGraph::from_str(
            "\
tasks:
- id: T-WAIVED
  title: Docs-only migration
  status: completed
  git_head_revision: 0123456789abcdef0123456789abcdef01234567
  evidence_waived: 'docs-only migration'
",
        )?;
        assert_eq!(with_waiver.len(), 1);
        assert_eq!(with_waiver.tasks()[0].id().as_str(), "T-WAIVED");

        let with_null_waiver = TaskGraph::from_str(
            "\
tasks:
- id: T-WAIVED
  title: Docs-only migration
  status: completed
  evidence_waived: null
",
        )?;
        assert_eq!(with_null_waiver, with_waiver);

        assert!(matches!(
            TaskGraph::from_str(
                "tasks:\n- id: T-1\n  title: Ok\n  status: completed\n  evidence_waived: ''\n"
            ),
            Err(PlanParseError::InvalidFieldValue { line: 5, field: "evidence_waived", .. })
        ));
        assert!(matches!(
            TaskGraph::from_str(
                "tasks:\n- id: T-1\n  title: Ok\n  status: completed\n  evidence_waived: 'first'\n  evidence_waived: 'second'\n"
            ),
            Err(PlanParseError::DuplicateField { line: 6, ref field }) if field == "evidence_waived"
        ));
        Ok(())
    }

    /// Bound to `spec/features/plan.feature` (`@PLAN-04`).
    #[test]
    fn rejects_forbidden_raw_control_characters_with_exact_physical_line() {
        // Form feed inside next-line multiline flow sequence must fail closed on line 9.
        let form_feed_flow = "\
tasks:
- id: T-A
  title: Alpha
  status: pending
- id: T-B
  title: Beta
  status: pending
  depends_on:
    [T-A\x0c]
";
        assert!(matches!(
            parse_str(form_feed_flow),
            Err(PlanParseError::YamlSyntax { line: 9, ref detail })
                if detail.contains("U+000C")
        ));

        // Every YAML 1.2 forbidden raw C0, DEL, and C1 control character fails closed.
        for (ch, code) in [
            ('\x00', "U+0000"),
            ('\x08', "U+0008"),
            ('\x0b', "U+000B"),
            ('\x0c', "U+000C"),
            ('\x0e', "U+000E"),
            ('\x1f', "U+001F"),
            ('\x7f', "U+007F"),
            ('\u{0080}', "U+0080"),
            ('\u{009f}', "U+009F"),
        ] {
            let raw = alloc::format!(
                "tasks:\n- id: T-A\n  title: Alpha\n  status: pending\n- id: T-B\n  title: Beta\n  status: pending\n  depends_on:\n    [T-A{ch}]\n"
            );
            assert!(matches!(
                parse_str(&raw),
                Err(PlanParseError::YamlSyntax { line: 9, ref detail })
                    if detail.contains(code)
            ));
        }
    }

    #[test]
    fn quoted_65th_depends_on_element_reports_cap_before_trailing_nested_syntax() {
        use core::fmt::Write as _;

        for quote in ["", "'", "\""] {
            for next_line_opener in [false, true] {
                let mut over_cap = String::from(
                    "tasks:\n- id: T-BIG\n  title: Big\n  status: pending\n  depends_on:",
                );
                if next_line_opener {
                    over_cap.push_str("\n    [\n");
                } else {
                    over_cap.push_str(" [\n");
                }
                for idx in 0..symbiote_plan::MAX_DEPENDS_PER_TASK {
                    let _ = writeln!(over_cap, "    D-{idx},");
                }
                let _ = writeln!(over_cap, "    {quote}D-64{quote},");
                over_cap.push_str("    [nested]\n  ]\n");
                assert!(matches!(
                    parse_str(&over_cap),
                    Err(PlanParseError::InvalidFieldValue { field: "depends_on", .. })
                ));
            }
        }
    }

    #[test]
    fn accepts_qualification_evidence_and_gh_pull_request_and_rejects_invalid_values() -> TestResult
    {
        let valid = parse_str(
            "\
tasks:
- id: T-1
  title: Qualified with PR
  status: completed
  qualification_evidence: |
    All checks passed
  gh_pull_request: owner/repo#1
- id: T-2
  title: Uppercase punctuation and long PR number
  status: pending
  qualification_evidence: 'verified'
  gh_pull_request: A.b_1-2/.a#00999999999999999999999999999999999999999 # comment
- id: T-3
  title: Two-char slugs and null fields
  status: pending
  qualification_evidence: null
  gh_pull_request: ab/cd#42
- id: T-4
  title: Null PR ref
  status: pending
  qualification_evidence: ~
  gh_pull_request: ~
",
        )?;
        assert_eq!(valid.len(), 4);

        // Exact 256-byte `gh_pull_request` succeeds; 257-byte fails closed.
        let owner_252 = "a".repeat(252);
        let len_256 = alloc::format!(
            "tasks:\n- id: T-MAX\n  title: Max PR\n  status: pending\n  gh_pull_request: {owner_252}/b#1\n"
        );
        assert_eq!(parse_str(&len_256)?.len(), 1);
        let owner_253 = "a".repeat(253);
        let len_257 = alloc::format!(
            "tasks:\n- id: T-OVER\n  title: Over PR\n  status: pending\n  gh_pull_request: {owner_253}/b#1\n"
        );
        assert!(matches!(
            parse_str(&len_257),
            Err(PlanParseError::InvalidFieldValue { line: 5, field: "gh_pull_request", .. })
        ));

        // Invalid `qualification_evidence` (blank or duplicate).
        assert!(matches!(
            parse_str(
                "tasks:\n- id: T-1\n  title: Ok\n  status: pending\n  qualification_evidence: '   '\n"
            ),
            Err(PlanParseError::InvalidFieldValue { line: 5, field: "qualification_evidence", .. })
        ));
        assert!(matches!(
            parse_str(
                "tasks:\n- id: T-1\n  title: Ok\n  status: pending\n  qualification_evidence: a\n  qualification_evidence: b\n"
            ),
            Err(PlanParseError::DuplicateField { line: 6, ref field })
                if field == "qualification_evidence"
        ));

        // Invalid `gh_pull_request` values and duplicates.
        for bad in [
            "''",
            "a/b#0",
            "a/b#00",
            "a/b#",
            "a/b#-1",
            "\"a/b#1 \"",
            "\" a/b#1\"",
            "./b#1",
            "../b#1",
            "a/.#1",
            "a/..#1",
            "/b#1",
            "a/#1",
            "a//b#1",
            "a/b#1#2",
            "a/b#1a",
            "a/b",
            "ab#1",
            "a@b/c#1",
            "a/b@c#1",
            "a~b/c#1",
        ] {
            let raw = alloc::format!(
                "tasks:\n- id: T-1\n  title: Ok\n  status: pending\n  gh_pull_request: {bad}\n"
            );
            assert!(
                matches!(
                    parse_str(&raw),
                    Err(PlanParseError::InvalidFieldValue {
                        line: 5,
                        field: "gh_pull_request",
                        ..
                    })
                ),
                "expected InvalidFieldValue for gh_pull_request={bad}"
            );
        }
        assert!(matches!(
            parse_str(
                "tasks:\n- id: T-1\n  title: Ok\n  status: pending\n  gh_pull_request: a/b#1\n  gh_pull_request: a/b#2\n"
            ),
            Err(PlanParseError::DuplicateField { line: 6, ref field }) if field == "gh_pull_request"
        ));
        Ok(())
    }

    #[test]
    fn accepts_and_rejects_gh_pull_request_ascii_and_slug_boundaries() -> TestResult {
        let valid = parse_str(
            "\
tasks:
- id: T-1
  title: ASCII endpoints in owner, repository, and number
  status: pending
  gh_pull_request: aZ09-._/zA90_.a#10
- id: T-2
  title: Multi-dot and trailing-dot slugs with leading zero number
  status: pending
  gh_pull_request: .../a.#09
",
        )?;
        assert_eq!(valid.len(), 2);

        for bad in ["a/b#1/", "'a/b#1:'", "'a[b/c#1'", "'a`b/c#1'", "'a{b/c#1'", "'a:b/c#1'"] {
            let raw = alloc::format!(
                "tasks:\n- id: T-1\n  title: Ok\n  status: pending\n  gh_pull_request: {bad}\n"
            );
            assert!(
                matches!(
                    parse_str(&raw),
                    Err(PlanParseError::InvalidFieldValue {
                        line: 5,
                        field: "gh_pull_request",
                        ..
                    })
                ),
                "expected InvalidFieldValue for gh_pull_request={bad}"
            );
        }
        Ok(())
    }

    #[test]
    fn rejects_known_unsupported_dag_chart_task_fields_and_top_level_keys() {
        for field in
            ["baseline_gates", "edge_decision", "functional_checkpoint", "provisional_prerequisite"]
        {
            let raw = alloc::format!(
                "tasks:\n- id: T-1\n  title: Ok\n  status: pending\n  {field}: []\n"
            );
            let err = parse_str(&raw);
            assert!(
                matches!(
                    err,
                    Err(PlanParseError::UnsupportedTaskField { line: 5, field: actual })
                        if actual == field
                ),
                "expected UnsupportedTaskField for {field}, got {err:?}"
            );
            if let Err(e) = err {
                let msg = e.to_string();
                assert!(msg.contains(field) && msg.contains("does not support"));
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
            for (raw, expected_line) in [
                (alloc::format!("{key}: x\ntasks: []\n"), 1),
                (alloc::format!("tasks:\n{key}: x\n"), 2),
                (alloc::format!("tasks: []\n{key}: x\n"), 2),
            ] {
                let err = parse_str(&raw);
                assert!(
                    matches!(
                        err,
                        Err(PlanParseError::UnsupportedTopLevelKey { line, key: actual })
                            if line == expected_line && actual == key
                    ),
                    "expected UnsupportedTopLevelKey for {key} on line {expected_line}, got {err:?}"
                );
                if let Err(e) = err {
                    let msg = e.to_string();
                    assert!(msg.contains(key) && msg.contains("does not support"));
                }
            }
        }

        // Duplicate detection covers every supported task field arm of `SupportedTaskField::as_str`.
        for (first, second, expected_field) in [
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
            assert!(
                matches!(
                    parse_str(&raw),
                    Err(PlanParseError::DuplicateField { line: 3, ref field })
                        if field == expected_field
                ),
                "expected DuplicateField for {expected_field}"
            );
        }
    }

    /// Each escape that `dag-chart` writes for a character that needs one is read back.
    ///
    /// The list is what `dag-chart` writes when a person gives it a description or evidence with
    /// such a character, for example the coloured output of a program.
    #[test]
    fn reads_each_escape_that_dag_chart_writes() {
        let escapes = [
            ("\\x01", '\u{1}'),
            ("\\a", '\u{7}'),
            ("\\b", '\u{8}'),
            ("\\v", '\u{b}'),
            ("\\f", '\u{c}'),
            ("\\e", '\u{1b}'),
            ("\\x7F", '\u{7f}'),
            ("\\x80", '\u{80}'),
            ("\\N", '\u{85}'),
            ("\\L", '\u{2028}'),
            ("\\P", '\u{2029}'),
        ];
        let read = |written: &str| {
            let yaml = format!(
                "tasks:\n- id: T-1\n  title: Gate\n  description: \"gate: {written}[32mok\"\n  status: pending\n"
            );
            let graph = TaskGraph::from_str(&yaml).ok()?;
            let description = graph.tasks().first()?.description()?;
            Some(description.as_str().to_string())
        };
        assert_eq!(read("\\n").as_deref(), Some("gate: \n[32mok"), "the setup is wrong");
        let refused: Vec<&str> = escapes
            .iter()
            .filter(|(written, wanted)| read(written) != Some(format!("gate: {wanted}[32mok")))
            .map(|(written, _)| *written)
            .collect();
        assert!(
            refused.is_empty(),
            "the parser refuses escapes that dag-chart writes: {refused:?}"
        );
    }

    #[test]
    fn preserves_exact_yaml_1_2_block_scalar_eof_line_termination() -> TestResult {
        // EOF without a trailing line break never invents `\n` under Clip or Keep:
        // non-trimming fields (`status`, `gh_pull_request`) and `id` accept EOF block
        // scalars across all six headers, and non-trimming `status` rejects Clip/Keep
        // whenever an explicit `\n`, `\r\n`, or `\r` terminates the content line while
        // preserving exact trailing blank-line counts under Keep and accepting Strip.
        for header in ["|", "|-", "|+", ">", ">-", ">+"] {
            let status_eof =
                format!("tasks:\n- id: T-1\n  title: Gate\n  status: {header}\n    pending");
            let graph = parse_str(&status_eof)?;
            assert_eq!(graph.tasks()[0].status(), TaskStatus::Pending, "header {header} at EOF");

            let pr_eof = format!(
                "tasks:\n- id: T-1\n  title: Gate\n  status: pending\n  gh_pull_request: {header}\n    dkubb/symbiote#1"
            );
            assert_eq!(parse_str(&pr_eof)?.len(), 1, "pr header {header} at EOF");

            let id_eof =
                format!("tasks:\n- title: Gate\n  status: pending\n  id: {header}\n    T-EOF");
            assert_eq!(
                parse_str(&id_eof)?.tasks()[0].id().as_str(),
                "T-EOF",
                "id header {header} at EOF"
            );
        }

        for eol in ["\n", "\r\n", "\r"] {
            for header in ["|-", ">-"] {
                let stripped = format!(
                    "tasks:{eol}- id: T-1{eol}  title: Gate{eol}  status: {header}{eol}    pending{eol}"
                );
                assert_eq!(parse_str(&stripped)?.tasks()[0].status(), TaskStatus::Pending);
            }
            for header in ["|", "|+", ">", ">+"] {
                let terminated = format!(
                    "tasks:{eol}- id: T-1{eol}  title: Gate{eol}  status: {header}{eol}    pending{eol}"
                );
                let expected_single =
                    TaskStatus::parse("pending\n").err().map(|err| err.to_string());
                assert!(
                    matches!(
                        parse_str(&terminated),
                        Err(PlanParseError::InvalidFieldValue { field: "status", ref detail, .. })
                            if Some(detail.as_str()) == expected_single.as_deref()
                    ),
                    "expected trailing break rejection for `{header}` with eol `{eol:?}`"
                );
                let with_blank = format!(
                    "tasks:{eol}- id: T-1{eol}  title: Gate{eol}  status: {header}{eol}    pending{eol}{eol}"
                );
                let expected_blank = if header.ends_with('+') {
                    TaskStatus::parse("pending\n\n").err().map(|err| err.to_string())
                } else {
                    expected_single.clone()
                };
                assert!(
                    matches!(
                        parse_str(&with_blank),
                        Err(PlanParseError::InvalidFieldValue { field: "status", ref detail, .. })
                            if Some(detail.as_str()) == expected_blank.as_deref()
                    ),
                    "expected exact trailing blank-line chomp for `{header}` with eol `{eol:?}`"
                );
            }
        }

        // Multi-line EOF block scalars without a trailing line break fold or preserve internal
        // line breaks accurately, and trailing blank lines (with or without final breaks) work
        // cleanly under Strip/Clip/Keep.
        for (header, expected) in [
            ("|", "Line1\nLine2"),
            ("|+", "Line1\nLine2"),
            ("|-", "Line1\nLine2"),
            (">", "Line1 Line2"),
            (">+", "Line1 Line2"),
            (">-", "Line1 Line2"),
        ] {
            let raw = format!(
                "tasks:\n- id: T-1\n  title: Gate\n  status: pending\n  description: {header}\n    Line1\n    Line2"
            );
            assert_eq!(
                parse_str(&raw)?.tasks()[0].description().map(TaskDescription::as_str),
                Some(expected),
                "multiline EOF header {header}"
            );
        }

        for body in [
            "    Gate\n\n",
            "    Gate\n    ",
            "    Gate\n\n    ",
            "    Gate\r\n\r\n",
            "    Gate\r\r",
        ] {
            for header in ["|", "|+", "|-", ">", ">+", ">-"] {
                let raw = format!(
                    "tasks:\n- id: T-1\n  title: Gate\n  status: pending\n  description: {header}\n{body}"
                );
                assert_eq!(
                    parse_str(&raw)?.tasks()[0].description().map(TaskDescription::as_str),
                    Some("Gate"),
                    "header {header} body {body:?}"
                );
            }
        }

        // Empty block scalar at EOF decodes to `""` and fails `TaskDescription` emptiness check.
        assert!(matches!(
            parse_str("tasks:\n- id: T-1\n  title: Gate\n  status: pending\n  description: |\n"),
            Err(PlanParseError::InvalidFieldValue { field: "description", .. })
        ));
        Ok(())
    }

    #[test]
    fn enforces_single_line_field_eof_block_scalars() -> TestResult {
        // Single-line fields accept EOF-without-newline Clip/Keep block scalars,
        // accept Strip block scalars with a trailing newline, and reject Clip/Keep
        // block scalars that actually end with a trailing newline.
        for (field, value) in [
            ("title", "Gate"),
            ("git_branch", "main"),
            ("assignee", "dkubb"),
            ("git_worktree_path", "/wt"),
        ] {
            let build_doc = |header: &str, suffix: &str| -> String {
                if field == "title" {
                    format!(
                        "tasks:\n- id: T-1\n  status: pending\n  title: {header}\n    {value}{suffix}"
                    )
                } else {
                    format!(
                        "tasks:\n- id: T-1\n  title: Safe\n  status: pending\n  {field}: {header}\n    {value}{suffix}"
                    )
                }
            };
            let read_field = |graph: &TaskGraph| -> Option<String> {
                let task = &graph.tasks()[0];
                match field {
                    "title" => Some(task.title().as_str().to_string()),
                    "git_branch" => task.git_branch().map(|v| v.as_str().to_string()),
                    "assignee" => task.assignee().map(|v| v.as_str().to_string()),
                    _ => task.git_worktree_path().map(|v| v.as_str().to_string()),
                }
            };

            for header in ["|", "|+", ">", ">+"] {
                let eof_doc = build_doc(header, "");
                let graph = parse_str(&eof_doc)?;
                assert_eq!(
                    read_field(&graph).as_deref(),
                    Some(value),
                    "EOF without newline should pass for `{field}` with `{header}`"
                );

                let newline_doc = build_doc(header, "\n");
                assert!(
                    matches!(
                        parse_str(&newline_doc),
                        Err(PlanParseError::InvalidFieldValue { field: actual, .. })
                            if actual == field
                    ),
                    "trailing newline under `{header}` must be rejected for `{field}`"
                );
            }
            for header in ["|-", ">-"] {
                let stripped_doc = build_doc(header, "\n");
                let graph = parse_str(&stripped_doc)?;
                assert_eq!(
                    read_field(&graph).as_deref(),
                    Some(value),
                    "Strip `{header}` with trailing newline should pass for `{field}`"
                );
            }
        }
        Ok(())
    }

    #[test]
    fn enforces_single_line_field_guards_before_trimming() -> TestResult {
        // Single-line domains MUST refuse every decoded control, line-separator, and
        // bidirectional control scalar at leading, interior, AND trailing positions
        // (before `trim_ascii()` can strip leading/trailing `\t`, `\n`, `\f`, or `\r`),
        // as well as literal raw HTAB inside quoted scalars.
        let disallowed_escapes = [
            "\\0", "\\a", "\\b", "\\t", "\\\t", "\t", "\\n", "\\v", "\\f", "\\r", "\\e", "\\N",
            "\\L", "\\P", "\\x00", "\\x01", "\\x09", "\\x0A", "\\x0C", "\\x0D", "\\x1F", "\\x7F",
            "\\x80", "\\x85", "\\x9F", "\\u202E",
        ];
        for field in ["title", "git_branch", "assignee", "git_worktree_path"] {
            let expected_line = if field == "title" { 3 } else { 4 };
            for esc in disallowed_escapes {
                for sample in [
                    alloc::format!("{esc}Gate"),
                    alloc::format!("a{esc}b"),
                    alloc::format!("Gate{esc}"),
                ] {
                    let doc = if field == "title" {
                        alloc::format!(
                            "tasks:\n- id: T-1\n  title: \"{sample}\"\n  status: pending\n"
                        )
                    } else {
                        alloc::format!(
                            "tasks:\n- id: T-1\n  title: Safe\n  {field}: \"{sample}\"\n  status: pending\n"
                        )
                    };
                    assert!(
                        matches!(
                            parse_str(&doc),
                            Err(PlanParseError::InvalidFieldValue { line, field: actual, .. })
                                if line == expected_line && actual == field
                        ),
                        "expected InvalidFieldValue on `{field}` line {expected_line} for sample `{sample}`"
                    );
                }
            }
            // Ordinary leading/trailing spaces (`0x20`) and `\ ` still trim to `"Gate"`,
            // and safe single-line escapes (`\ `, `\"`, `\/`, `\\`, `\_`, `\x41`) remain valid.
            for padded in ["  Gate  ", "\\ Gate\\ "] {
                let padded_doc = if field == "title" {
                    alloc::format!("tasks:\n- id: T-1\n  title: \"{padded}\"\n  status: pending\n")
                } else {
                    alloc::format!(
                        "tasks:\n- id: T-1\n  title: Safe\n  {field}: \"{padded}\"\n  status: pending\n"
                    )
                };
                let graph = parse_str(&padded_doc)?;
                let task = &graph.tasks()[0];
                let actual = match field {
                    "title" => Some(task.title().as_str()),
                    "git_branch" => task.git_branch().map(TaskBranch::as_str),
                    "assignee" => task.assignee().map(TaskAssignee::as_str),
                    _ => task.git_worktree_path().map(TaskWorktreePath::as_str),
                };
                assert_eq!(
                    actual,
                    Some("Gate"),
                    "expected trimmed value on `{field}` for `{padded}`"
                );
            }
            let safe_doc = if field == "title" {
                String::from(
                    "tasks:\n- id: T-1\n  title: \"a\\ b\\\"c\\/d\\\\e\\_f\\x41\"\n  status: pending\n",
                )
            } else {
                alloc::format!(
                    "tasks:\n- id: T-1\n  title: Safe\n  {field}: \"a\\ b\\\"c\\/d\\\\e\\_f\\x41\"\n  status: pending\n"
                )
            };
            assert!(parse_str(&safe_doc).is_ok(), "expected safe escapes to pass on `{field}`");
        }
        Ok(())
    }

    #[test]
    fn decodes_full_yaml_1_2_double_quoted_escape_set() -> TestResult {
        // Every single YAML 1.2 §5.7 escape indicator decodes to its exact scalar in TaskDescription.
        let single_escapes: [(&str, char); 18] = [
            ("\\0", '\0'),
            ("\\a", '\x07'),
            ("\\b", '\x08'),
            ("\\t", '\t'),
            ("\\\t", '\t'),
            ("\\n", '\n'),
            ("\\v", '\x0B'),
            ("\\f", '\x0C'),
            ("\\r", '\r'),
            ("\\e", '\x1B'),
            ("\\ ", ' '),
            ("\\\"", '"'),
            ("\\/", '/'),
            ("\\\\", '\\'),
            ("\\N", '\u{0085}'),
            ("\\_", '\u{00A0}'),
            ("\\L", '\u{2028}'),
            ("\\P", '\u{2029}'),
        ];
        for (esc, expected) in single_escapes {
            let doc = alloc::format!(
                "tasks:\n- id: T-1\n  title: Escape test\n  description: \"<{esc}>\"\n  status: pending\n"
            );
            let graph = parse_str(&doc)?;
            assert_eq!(
                graph.tasks()[0].description().map(TaskDescription::as_str),
                Some(alloc::format!("<{expected}>").as_str()),
                "failed for single escape `{esc}`"
            );
        }

        // Hex escapes across 2-, 4-, and 8-digit widths covering 0..=9, a..=f, and A..=F boundaries.
        let hex_escapes: [(&str, char); 11] = [
            ("\\x00", '\0'),
            ("\\x09", '\t'),
            ("\\x1a", '\x1A'),
            ("\\x1f", '\x1F'),
            ("\\x41", 'A'),
            ("\\x7F", '\x7F'),
            ("\\x80", '\u{0080}'),
            ("\\x9f", '\u{009F}'),
            ("\\xA0", '\u{00A0}'),
            ("\\xFf", '\u{00FF}'),
            ("\\U0001f680", '\u{1F680}'),
        ];
        for (esc, expected) in hex_escapes {
            let doc = alloc::format!(
                "tasks:\n- id: T-1\n  title: Hex test\n  description: \"<{esc}>\"\n  status: pending\n"
            );
            let graph = parse_str(&doc)?;
            assert_eq!(
                graph.tasks()[0].description().map(TaskDescription::as_str),
                Some(alloc::format!("<{expected}>").as_str()),
                "failed for hex escape `{esc}`"
            );
        }

        // Escaped space and escaped tab survive multiline double-quoted line folding.
        let folded_ws = parse_str(
            "tasks:\n- id: T-1\n  title: Fold ws\n  description: \"a\\  \n    b\\\t \n    c\"\n  status: pending\n",
        )?;
        assert_eq!(
            folded_ws.tasks()[0].description().map(TaskDescription::as_str),
            Some("a  b\t c")
        );

        // Audit text fields accept ANSI/control/separator YAML 1.2 escapes.
        let audit_doc = "\
tasks:
- id: T-1
  title: Audit escapes
  status: completed
  error: \"\\e[31mfail\\e[0m\\x07\\a\\b\\v\\f\\N\\L\\P\"
  evidence: \"\\e[32mok\\e[0m\\x01\\x7F\\x80\"
  evidence_waived: \"waived\\0\\t\\\t\\ \"
  qualification_evidence: \"qual\\_\\xA0\"
  decision:
    answer: \"ans\\e[32m\"
    decision_maker: \"maker\\N\"
    evidence: \"ev\\L\\P\"
";
        assert_eq!(parse_str(audit_doc)?.len(), 1);
        Ok(())
    }

    #[test]
    fn rejects_unknown_or_malformed_double_quoted_escapes_and_nbsp_ids() {
        // `\_` (U+00A0 NBSP) still fails `TaskId` and `TaskStatus` validation.
        assert!(matches!(
            parse_str("tasks:\n- id: \"T-1\\_\"\n  title: Ok\n  status: pending\n"),
            Err(PlanParseError::InvalidFieldValue { line: 2, field: "id", .. })
        ));
        assert!(matches!(
            parse_str("tasks:\n- id: T-1\n  title: Ok\n  status: \"pending\\_\"\n"),
            Err(PlanParseError::InvalidFieldValue { line: 4, field: "status", .. })
        ));

        // Unknown escapes and malformed `\x` escapes (truncated or non-hex around ASCII boundaries) fail closed.
        for bad in [
            "\"\\q\"",
            "\"\\z\"",
            "\"\\1\"",
            "\"\\x\"",
            "\"\\x1\"",
            "\"\\x1G\"",
            "\"\\xG1\"",
            "\"\\x/0\"",
            "\"\\x:0\"",
            "\"\\x@0\"",
            "\"\\x`0\"",
            "\"\\xg0\"",
            "\"\\u123/\"",
            "\"\\u123:\"",
            "\"\\u123@\"",
            "\"\\u123`\"",
            "\"\\u123g\"",
        ] {
            let doc = alloc::format!(
                "tasks:\n- id: T-1\n  title: Bad\n  description: {bad}\n  status: pending\n"
            );
            assert!(
                matches!(parse_str(&doc), Err(PlanParseError::YamlSyntax { line: 4, .. })),
                "expected YamlSyntax for `{bad}`"
            );
        }
    }
}
