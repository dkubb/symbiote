//! Strict, zero-dependency pure-Rust `dag-chart` `plan.yaml` parser.

use alloc::borrow::ToOwned;
use alloc::collections::BTreeSet;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::fmt;
use core::str::FromStr;

use crate::domain::{
    MAX_DEPENDS_PER_TASK, MAX_PLAN_TASKS, MAX_PLAN_YAML_BYTES, PlanTask, PlanYaml, TaskAssignee,
    TaskBranch, TaskDescription, TaskId, TaskStatus, TaskTitle, TaskWorktreePath,
};
use crate::graph::{TaskGraph, TaskGraphError};

/// Rejection returned when parsing a `dag-chart` [`PlanYaml`] fails syntax, schema, or DAG checks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlanParseError {
    /// Raw YAML text violated [`PlanYaml`] byte bounds.
    InvalidYamlDocument(String),
    /// YAML syntax error at a 1-based line number.
    YamlSyntax {
        /// 1-based line number where the syntax error occurred.
        line: usize,
        /// Human-readable syntax diagnostic.
        detail: String,
    },
    /// Document did not declare a top-level `tasks:` section.
    MissingTasksSection,
    /// Document declared an unrecognized top-level YAML key.
    UnknownTopLevelKey {
        /// 1-based line number of the unrecognized key.
        line: usize,
        /// Unrecognized key text.
        key: String,
    },
    /// Document declared a top-level YAML key more than once.
    DuplicateTopLevelKey {
        /// 1-based line number of the duplicate key.
        line: usize,
        /// Duplicated top-level key text.
        key: String,
    },
    /// A task mapping declared an unrecognized field outside the `dag-chart` schema.
    UnknownTaskField {
        /// 1-based line number of the unrecognized field.
        line: usize,
        /// Unrecognized field name.
        field: String,
    },
    /// A task mapping declared the same field more than once.
    DuplicateField {
        /// 1-based line number of the duplicate field.
        line: usize,
        /// Duplicated field name.
        field: String,
    },
    /// A task mapping omitted a required field (`id`, `title`, or `status`).
    MissingRequiredField {
        /// 1-based line number where the task began.
        line: usize,
        /// Required field name.
        field: &'static str,
    },
    /// A task field value failed domain validation.
    InvalidFieldValue {
        /// 1-based line number of the field.
        line: usize,
        /// Field name.
        field: &'static str,
        /// Domain validation diagnostic.
        detail: String,
    },
    /// Parsed tasks violated [`TaskGraph`] bounds, references, or acyclicity.
    InvalidGraph(TaskGraphError),
}

impl fmt::Display for PlanParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidYamlDocument(detail) => write!(f, "invalid plan YAML document: {detail}"),
            Self::YamlSyntax { line, detail } => {
                write!(f, "YAML syntax error on line {line}: {detail}")
            }
            Self::MissingTasksSection => {
                f.write_str("plan YAML must declare a top-level `tasks:` section")
            }
            Self::UnknownTopLevelKey { line, key } => {
                write!(f, "unknown top-level YAML key `{key}` on line {line}")
            }
            Self::DuplicateTopLevelKey { line, key } => {
                write!(f, "duplicate top-level YAML key `{key}` on line {line}")
            }
            Self::UnknownTaskField { line, field } => {
                write!(f, "unknown task field `{field}` on line {line}")
            }
            Self::DuplicateField { line, field } => {
                write!(f, "duplicate task field `{field}` on line {line}")
            }
            Self::MissingRequiredField { line, field } => {
                write!(f, "task starting on line {line} is missing required field `{field}`")
            }
            Self::InvalidFieldValue { line, field, detail } => {
                write!(f, "invalid value for `{field}` on line {line}: {detail}")
            }
            Self::InvalidGraph(err) => write!(f, "task plan validation failed: {err}"),
        }
    }
}

impl core::error::Error for PlanParseError {}

impl From<TaskGraphError> for PlanParseError {
    #[inline]
    fn from(err: TaskGraphError) -> Self {
        Self::InvalidGraph(err)
    }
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
/// supports plain, single-quoted (`''`), double-quoted, and block (`|` / `>`)
/// scalars, inline and block `depends_on` sequences, and auxiliary `dag-chart`
/// metadata (`decision`, `error`, `evidence`, `git_base_revision`,
/// `git_head_revision`, and `git_prerequisites`) while rejecting unknown keys,
/// duplicate fields, missing required fields, malformed syntax, and task or
/// dependency overflows.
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

fn split_yaml_lines(raw: &str) -> Result<Vec<&str>, PlanParseError> {
    let mut lines = Vec::new();
    let bytes = raw.as_bytes();
    let mut start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'\n' => {
                lines.push(&raw[start..i]);
                i += 1;
                start = i;
            }
            b'\r' => {
                lines.push(&raw[start..i]);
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
        lines.push(&raw[start..]);
    }
    Ok(lines)
}

fn reject_extra_top_level_key(line: usize, key: &str) -> PlanParseError {
    if key == "tasks" {
        PlanParseError::DuplicateTopLevelKey { line, key: key.to_owned() }
    } else {
        PlanParseError::UnknownTopLevelKey { line, key: key.to_owned() }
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
    if top_key != "tasks" {
        return Err(PlanParseError::UnknownTopLevelKey { line: line_no, key: top_key.to_owned() });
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
    lines: Vec<&'a str>,
    pos: usize,
}

impl<'a> LineCursor<'a> {
    fn peek(&self) -> Option<(usize, &'a str)> {
        self.lines.get(self.pos).map(|&line| (self.pos + 1, line))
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
        let indent = leading_spaces(line_text, line_no)?;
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
    let mut seen_fields: BTreeSet<&'static str> = BTreeSet::new();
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

fn canonical_field_name(key: &str) -> Option<&'static str> {
    match key {
        "id" => Some("id"),
        "title" => Some("title"),
        "description" => Some("description"),
        "status" => Some("status"),
        "depends_on" => Some("depends_on"),
        "git_branch" => Some("git_branch"),
        "git_worktree_path" => Some("git_worktree_path"),
        "assignee" => Some("assignee"),
        "decision" => Some("decision"),
        "error" => Some("error"),
        "evidence" => Some("evidence"),
        "git_base_revision" => Some("git_base_revision"),
        "git_head_revision" => Some("git_head_revision"),
        "git_prerequisites" => Some("git_prerequisites"),
        _ => None,
    }
}

fn parse_optional_scalar_field(
    cursor: &mut LineCursor<'_>,
    line_no: usize,
    raw_val: &str,
    field_indent: usize,
    field: &'static str,
    builder: &mut RawTaskBuilder,
) -> Result<(), PlanParseError> {
    let ParsedScalar::String(val) = parse_scalar(cursor, line_no, raw_val, field_indent)? else {
        return Ok(());
    };
    let map_err = |err: alloc::string::String| PlanParseError::InvalidFieldValue {
        line: line_no,
        field,
        detail: err,
    };
    match field {
        "description" => {
            builder.description =
                Some(TaskDescription::try_new(val).map_err(|e| map_err(e.to_string()))?);
        }
        "git_branch" => {
            builder.git_branch =
                Some(TaskBranch::try_new(val).map_err(|e| map_err(e.to_string()))?);
        }
        "git_worktree_path" => {
            builder.git_worktree_path =
                Some(TaskWorktreePath::try_new(val).map_err(|e| map_err(e.to_string()))?);
        }
        "assignee" => {
            builder.assignee =
                Some(TaskAssignee::try_new(val).map_err(|e| map_err(e.to_string()))?);
        }
        "error" | "evidence" => {
            let _validated = TaskDescription::try_new(val).map_err(|e| map_err(e.to_string()))?;
        }
        _ => {
            validate_git_object_id(&val, line_no, field)?;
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
    seen_fields: &mut BTreeSet<&'static str>,
) -> Result<(), PlanParseError> {
    let (raw_key, raw_val) = split_key_value(content, line_no)?;
    let Some(field) = canonical_field_name(raw_key) else {
        return Err(PlanParseError::UnknownTaskField { line: line_no, field: raw_key.to_owned() });
    };
    if !seen_fields.insert(field) {
        return Err(PlanParseError::DuplicateField { line: line_no, field: field.to_owned() });
    }

    match field {
        "id" => {
            let val = parse_required_scalar(cursor, line_no, raw_val, field_indent, "id")?;
            builder.id =
                Some(TaskId::try_new(val).map_err(|err| PlanParseError::InvalidFieldValue {
                    line: line_no,
                    field: "id",
                    detail: err.to_string(),
                })?);
        }
        "title" => {
            let val = parse_required_scalar(cursor, line_no, raw_val, field_indent, "title")?;
            builder.title =
                Some(TaskTitle::try_new(val).map_err(|err| PlanParseError::InvalidFieldValue {
                    line: line_no,
                    field: "title",
                    detail: err.to_string(),
                })?);
        }
        "status" => {
            let val = parse_required_scalar(cursor, line_no, raw_val, field_indent, "status")?;
            builder.status = Some(TaskStatus::from_str(&val).map_err(|err| {
                PlanParseError::InvalidFieldValue {
                    line: line_no,
                    field: "status",
                    detail: err.to_string(),
                }
            })?);
        }
        "depends_on" => {
            parse_depends_on_field(cursor, line_no, raw_val, field_indent, builder)?;
        }
        "decision" => {
            parse_decision(cursor, line_no, raw_val, field_indent)?;
        }
        "git_prerequisites" => {
            parse_git_prerequisites(cursor, line_no, raw_val, field_indent)?;
        }
        _ => {
            parse_optional_scalar_field(cursor, line_no, raw_val, field_indent, field, builder)?;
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
    if first.is_empty() || had_comment {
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
enum BlockChomp {
    Strip,
    Clip,
    Keep,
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

fn fold_block_lines(raw_lines: &[String]) -> String {
    let mut folded = String::new();
    let mut prev_more_indented: Option<bool> = None;
    let mut pending_blanks = 0usize;

    for line in raw_lines {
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

fn parse_block_scalar(
    cursor: &mut LineCursor<'_>,
    field_indent: usize,
    style: BlockScalarStyle,
) -> Result<String, PlanParseError> {
    let mut raw_lines: Vec<String> = Vec::new();
    let mut content_indent: Option<usize> =
        style.explicit_indent.map(|offset| field_indent + offset);
    let mut max_leading_blank_spaces = 0usize;

    while let Some((line_no, line_text)) = cursor.peek() {
        if line_text.bytes().all(|b| b == b' ') {
            if let Some(ci) = content_indent {
                if line_text.len() > ci {
                    raw_lines.push(line_text[ci..].to_owned());
                } else {
                    raw_lines.push(String::new());
                }
            } else {
                max_leading_blank_spaces = max_leading_blank_spaces.max(line_text.len());
                raw_lines.push(String::new());
            }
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
        raw_lines.push(line_text[base_indent..].to_owned());
        cursor.advance();
    }

    let mut trailing_blanks = 0usize;
    while raw_lines.last().is_some_and(String::is_empty) {
        drop(raw_lines.pop());
        trailing_blanks += 1;
    }

    let mut out = match style.fold {
        BlockFold::Literal => raw_lines.join("\n"),
        BlockFold::Folded => fold_block_lines(&raw_lines),
    };

    if !out.is_empty() {
        match style.chomp {
            BlockChomp::Strip => {}
            BlockChomp::Clip => out.push('\n'),
            BlockChomp::Keep => {
                for _ in 0..=trailing_blanks {
                    out.push('\n');
                }
            }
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
    digits: usize,
    line_no: usize,
) -> Result<char, PlanParseError> {
    let mut value = 0u32;
    for _ in 0..digits {
        let Some((_, hex_ch)) = chars.next() else {
            return Err(PlanParseError::YamlSyntax {
                line: line_no,
                detail: "truncated Unicode escape in double-quoted scalar".to_owned(),
            });
        };
        let Some(nibble) = hex_ch.to_digit(16) else {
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
                    match escaped {
                        '"' => out.push('"'),
                        '\\' => out.push('\\'),
                        '/' => out.push('/'),
                        'n' => out.push('\n'),
                        'r' => out.push('\r'),
                        't' => out.push('\t'),
                        'u' => out.push(decode_hex_unicode(&mut chars, 4, current_line)?),
                        'U' => out.push(decode_hex_unicode(&mut chars, 8, current_line)?),
                        _ => {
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

#[cfg(test)]
mod tests {
    use alloc::boxed::Box;
    use alloc::format;
    use alloc::string::{String, ToString};
    use alloc::vec;
    use alloc::vec::Vec;
    use core::error::Error;
    use core::fmt::Write as _;
    use core::str::FromStr;

    use crate::domain::{
        MAX_DEPENDS_PER_TASK, MAX_PLAN_TASKS, MAX_PLAN_YAML_BYTES, PlanFilter, PlanYaml,
        TaskBranch, TaskDescription, TaskId, TaskStatus, TaskWorktreePath,
    };
    use crate::graph::{TaskGraph, TaskGraphError};

    use super::{PlanParseError, parse_plan_yaml};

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
            assert_eq!(
                ta.git_worktree_path().map(TaskWorktreePath::as_str),
                Some("worktrees/root")
            );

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
            let omitted =
                TaskGraph::from_str("tasks:\n- id: A\n  title: Build\n  status: pending\n")?;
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
            assert_eq!(task.assignee().map(crate::domain::TaskAssignee::as_str), Some("NULL"));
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
                TaskGraph::from_str(
                    "tasks:\n- id: T-1\n  title: Ok\n  status: pending\n  - nested\n"
                ),
                Err(PlanParseError::YamlSyntax { .. })
            ));
            assert!(matches!(
                TaskGraph::from_str(
                    "tasks:\n- id: T-1\n  title: Ok\n  status: pending\nextra: 1\n"
                ),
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
                TaskGraph::from_str(
                    "tasks:\n- id: T-1\n  title: Ok\n  status: error\n  error: ''\n"
                ),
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
                TaskGraph::from_str(
                    "tasks:\n- id: T-1\n  title: 'unterminated\n  status: pending\n"
                ),
                Err(PlanParseError::YamlSyntax { line: 3, .. })
            ));
            assert!(matches!(
                TaskGraph::from_str(
                    "tasks:\n- id: T-1\n  title: 'ok' trailing\n  status: pending\n"
                ),
                Err(PlanParseError::YamlSyntax { line: 3, .. })
            ));
            assert!(matches!(
                TaskGraph::from_str(
                    "tasks:\n- id: T-1\n  title: \"unterminated\n  status: pending\n"
                ),
                Err(PlanParseError::YamlSyntax { line: 3, .. })
            ));
            assert!(matches!(
                TaskGraph::from_str(
                    "tasks:\n- id: T-1\n  title: \"ok\" trailing\n  status: pending\n"
                ),
                Err(PlanParseError::YamlSyntax { line: 3, .. })
            ));
            assert!(matches!(
                TaskGraph::from_str(
                    "tasks:\n- id: T-1\n  title: \"bad\\xescape\"\n  status: pending\n"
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
                let doc = format!(
                    "tasks:\n- id: T-1\n  title: Ok\n  status: pending\n  depends_on: {bad}\n"
                );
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
                    Err(PlanParseError::InvalidFieldValue {
                        line: 5,
                        field: "git_base_revision",
                        ..
                    })
                ));
                let head_doc = format!(
                    "tasks:\n- id: T-1\n  title: Ok\n  status: pending\n  git_head_revision: {bad_oid}\n"
                );
                assert!(matches!(
                    TaskGraph::from_str(&head_doc),
                    Err(PlanParseError::InvalidFieldValue {
                        line: 5,
                        field: "git_head_revision",
                        ..
                    })
                ));
                let prereq_rev_doc = format!(
                    "tasks:\n- id: T-1\n  title: Ok\n  status: pending\n  git_prerequisites:\n  - id: T-0\n    revision: {bad_oid}\n    first_consumer: {SHA1_B}\n"
                );
                assert!(matches!(
                    TaskGraph::from_str(&prereq_rev_doc),
                    Err(PlanParseError::InvalidFieldValue {
                        line: 7,
                        field: "git_prerequisites",
                        ..
                    })
                ));
                let prereq_fc_doc = format!(
                    "tasks:\n- id: T-1\n  title: Ok\n  status: pending\n  git_prerequisites:\n  - id: T-0\n    revision: {SHA1_A}\n    first_consumer: {bad_oid}\n"
                );
                assert!(matches!(
                    TaskGraph::from_str(&prereq_fc_doc),
                    Err(PlanParseError::InvalidFieldValue {
                        line: 8,
                        field: "git_prerequisites",
                        ..
                    })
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
                TaskGraph::from_str(
                    "tasks:\n- id: T-A\n  title: A\n  status: \"completed\\u00A0\"\n"
                ),
                Err(PlanParseError::InvalidFieldValue { line: 4, field: "status", .. })
            ));
            assert!(matches!(
                TaskGraph::from_str(
                    "tasks:\n- id: T-A\n  title: A\n  status: \"completed\\u2003\"\n"
                ),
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
                TaskGraph::from_str(
                    "tasks:\n- id: \"T-A\\u00A0\"\n  title: A\n  status: pending\n"
                ),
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
            for bad in ["\"\\u12", "\"\\u123G\"", "\"\\uD800\"", "\"\\U00110000\""] {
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
                TaskGraph::from_str(
                    "tasks:\n- id: T-1\n  title: \"escaped\\\n  status: pending\"\n"
                ),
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
                for idx in 0..crate::domain::MAX_DEPENDS_PER_TASK {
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
                TaskGraph::from_str(form_feed_flow),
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
                    TaskGraph::from_str(&raw),
                    Err(PlanParseError::YamlSyntax { line: 9, ref detail })
                        if detail.contains(code)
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
    }
}

#[cfg(test)]
mod proptests {
    use alloc::format;
    use alloc::string::String;

    use proptest::prelude::*;

    use crate::domain::TaskStatus;
    use crate::graph::TaskGraph;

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
                Err(super::PlanParseError::YamlSyntax { line: 7, .. })
            );
            prop_assert!(is_syntax_err);
        }

        #[test]
        fn quoted_65th_depends_on_element_reports_cap_before_trailing_nested_syntax(
            quote_idx in 0usize..3,
            next_line_opener in any::<bool>(),
        ) {
            use core::fmt::Write as _;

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
            for idx in 0..crate::domain::MAX_DEPENDS_PER_TASK {
                let _ = writeln!(yaml, "    D-{idx},");
            }
            let _ = writeln!(yaml, "    {q}D-64{q},");
            yaml.push_str("    [nested]\n  ]\n");
            let is_cap_err = matches!(
                yaml.parse::<TaskGraph>(),
                Err(super::PlanParseError::InvalidFieldValue { field: "depends_on", .. })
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
            if let Some(ch) = char::from_u32(ctrl_code) {
                let blanks = "\n".repeat(extra_blank_lines);
                let expected_line = 9 + extra_blank_lines;
                let yaml = format!(
                    "tasks:\n- id: T-A\n  title: Alpha\n  status: pending\n- id: T-B\n  title: Beta\n  status: pending\n  depends_on:\n{blanks}    [T-A{ch}]\n"
                );
                let is_expected = matches!(
                    yaml.parse::<TaskGraph>(),
                    Err(super::PlanParseError::YamlSyntax { line, .. }) if line == expected_line
                );
                prop_assert!(is_expected);
            }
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
                        task.git_branch().map(crate::domain::TaskBranch::as_str),
                        Some(token)
                    );
                    prop_assert_eq!(
                        task.git_worktree_path().map(crate::domain::TaskWorktreePath::as_str),
                        Some(token)
                    );
                    prop_assert_eq!(
                        task.assignee().map(crate::domain::TaskAssignee::as_str),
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
                Err(super::PlanParseError::YamlSyntax { line, .. }) if line == expected_line
            );
            prop_assert!(matches_line);
        }
    }

    mod parse_plan_yaml {
        use alloc::borrow::ToOwned;
        use alloc::string::{String, ToString};
        use core::fmt::Write as _;

        use proptest::prelude::*;

        use crate::domain::{PlanYaml, TaskStatus};
        use crate::parser::{PlanParseError, parse_plan_yaml};

        fn parse_str(raw: &str) -> Result<crate::graph::TaskGraph, PlanParseError> {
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
        }
    }
}
