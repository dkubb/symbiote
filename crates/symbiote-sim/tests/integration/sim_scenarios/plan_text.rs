//! `plan.yaml` in each form that YAML has for it.
//!
//! Each seed makes a small plan, and writes it several times in forms of its own choice: plain,
//! quoted, literal and folded text, lines that are folded or continue after a backslash, each
//! escape that `dag-chart` writes, dependencies as a list or in brackets over many lines, the
//! fields in any order, comments, empty lines, markers, a byte order mark, and each kind of line
//! end. The text of a field has the characters that matter to YAML. Then one thing in the plan is
//! made wrong.
//!
//! Oracles:
//! - each form gives the same plan, with the exact text of each field;
//! - fields that a run does not use can be there in each form, and change nothing;
//! - a line end after the text of a title, branch, path or assignee is refused, and not cut;
//! - a plan with one wrong thing is refused for that thing, and a character that may not be there
//!   is refused with its line.

use core::fmt::Write as _;
use core::str::FromStr as _;

use symbiote_plan::{
    PlanParseError, PlanTask, TaskAssignee, TaskBranch, TaskDescription, TaskGraph, TaskId,
    TaskStatus, TaskTitle, TaskWorktreePath,
};
use symbiote_sim::{OracleError, SimError, SimRng};

const FORMS: usize = 4;
const STYLES: usize = 5;
const PARTS: [&str; 44] = [
    "a", "word", "x1", "é", "日本", "😀", " ", "  ", ":", ": ", "#", " #", "- ", "-", "'", "''",
    "\"", "\\", "\\n", "|", ">", "[", "]", "{", "}", ",", "&", "*", "!", "%", "@", "`", "?", "~",
    "null", "true", "12", "---", "...", "=", "<<", "\u{a0}", "/", "$",
];
const MORE_PARTS: [&str; 17] = [
    "\n", "\n", "\n\n", "\n\n\n", "\n  ", "\n- ", "\n#", "\n---\n", "\n...\n", "\t", "\r",
    "\u{1b}", "\u{7}", "\u{b}", "\u{7f}", "\u{85}", "\u{2028}",
];

/// Values that YAML does not allow. The deep lines are deeper than each field.
const BAD_VALUES: [&str; 18] = [
    "a\n                              b # note\n                              c",
    "a # note\n                              b",
    "a: b",
    "a:",
    "- a",
    "'a",
    "\"a",
    "'a' b",
    "\"a\" b",
    "\"\\q\"",
    "\"\\x1g\"",
    "\"\\uD800\"",
    "[a]",
    "{a: b}",
    "&a b",
    "*a",
    "|0",
    ">-+",
];

/// Fields that may not have a line end after their text.
const EXACT: [&str; 10] = [
    "title",
    "status",
    "assignee",
    "git_branch",
    "git_worktree_path",
    "git_base_revision",
    "git_head_revision",
    "gh_pull_request",
    "revision",
    "first_consumer",
];

/// Keys that `dag-chart` has at the top of a file, and that a run does not know.
const TOP_UNSUPPORTED: [&str; 8] = [
    "baseline: a\n",
    "scope: a\n",
    "status: a\n",
    "title: a\n",
    "working_rules: a\n",
    "pull_requests: a\n",
    "instructions: a\n",
    "evidence_policy: a\n",
];

/// Values with a line end or another control character at one end of the text.
const BAD_ENDS: [&str; 6] = [
    "\"a\\n\"",
    "\"\\na\"",
    "\"a\\t\"",
    "\"\\u2028a\"",
    "|\n                              a",
    ">+\n                              a\n",
];

/// How often each case was reached in a seed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct PlanTextReport {
    /// Texts in plain, single-quoted, double-quoted, literal and folded form.
    styles: [usize; STYLES],
    folds: usize,
    escapes: usize,
    refused: usize,
}

const fn fail(field: &'static str) -> SimError {
    SimError::Oracle(OracleError::StateMismatch { field })
}

fn check(holds: bool, field: &'static str) -> Result<(), SimError> {
    if holds { Ok(()) } else { Err(fail(field)) }
}

fn made<T, E>(result: Result<T, E>) -> Result<T, SimError> {
    result.map_err(|_err| fail("plan_text_setup"))
}

fn pick<T: Copy>(rng: &mut SimRng, from: &[T]) -> T {
    from[rng.next_usize_below(from.len())]
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Value {
    Text(String),
    /// Written as it is.
    Raw(&'static str),
    Names(Vec<String>),
    Fields(Vec<(&'static str, String)>),
    Entries(Vec<Vec<(&'static str, String)>>),
}

type Field = (&'static str, Value);

/// The one thing that is wrong with a plan, by the error that it must give.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Wrong {
    Syntax,
    TopUnknown,
    TopUnsupported,
    TopTwice,
    FieldUnknown,
    FieldUnsupported,
    FieldTwice,
    FieldMissing,
    FieldValue,
    Graph,
    Other,
}

const fn wrong_of(err: &PlanParseError) -> (Wrong, Option<usize>) {
    match err {
        PlanParseError::YamlSyntax { line, .. } => (Wrong::Syntax, Some(*line)),
        PlanParseError::UnknownTopLevelKey { line, .. } => (Wrong::TopUnknown, Some(*line)),
        PlanParseError::UnsupportedTopLevelKey { line, .. } => (Wrong::TopUnsupported, Some(*line)),
        PlanParseError::DuplicateTopLevelKey { line, .. } => (Wrong::TopTwice, Some(*line)),
        PlanParseError::UnknownTaskField { line, .. } => (Wrong::FieldUnknown, Some(*line)),
        PlanParseError::UnsupportedTaskField { line, .. } => (Wrong::FieldUnsupported, Some(*line)),
        PlanParseError::DuplicateField { line, .. } => (Wrong::FieldTwice, Some(*line)),
        PlanParseError::MissingRequiredField { line, .. } => (Wrong::FieldMissing, Some(*line)),
        PlanParseError::InvalidFieldValue { line, .. } => (Wrong::FieldValue, Some(*line)),
        PlanParseError::InvalidGraph(_) => (Wrong::Graph, None),
        PlanParseError::InvalidYamlDocument(_) | PlanParseError::MissingTasksSection => {
            (Wrong::Other, None)
        }
    }
}

/// A character that a file may only have as an escape.
const fn needs_escape(ch: char) -> bool {
    ch.is_ascii_control() || matches!(ch, '\u{80}'..='\u{9f}' | '\u{2028}' | '\u{2029}')
}

fn text(rng: &mut SimRng, is_line: bool) -> String {
    loop {
        let mut out = String::new();
        for _ in 0..=rng.next_usize_below(8) {
            let is_more = !is_line && rng.chance_percent(35);
            out.push_str(if is_more { pick(rng, &MORE_PARTS) } else { pick(rng, &PARTS) });
        }
        let trimmed = out.trim_ascii();
        if !trimmed.is_empty() {
            return trimmed.to_owned();
        }
    }
}

/// Writes one text after `key:` or `-`, in a form that can hold it.
struct Writer<'a> {
    out: String,
    rng: &'a mut SimRng,
    report: &'a mut PlanTextReport,
    /// The field must have its text without a line end.
    is_exact: bool,
}

impl Writer<'_> {
    fn spaces(&mut self, count: usize) {
        let _ = write!(self.out, "{:count$}", "");
    }

    /// Lines that mean nothing. A comment is never deeper than `depth`.
    fn noise(&mut self, depth: usize) {
        while self.rng.chance_percent(12) {
            if self.rng.chance_percent(50) {
                let depth = self.rng.next_usize_below(depth + 1);
                self.spaces(depth);
                self.out.push_str("# note: 'a\" [\n");
            } else {
                self.out.push('\n');
            }
        }
    }

    fn end_line(&mut self) {
        if self.rng.chance_percent(10) {
            self.out.push_str("  # end, \"of\" line");
        }
        self.out.push('\n');
    }

    fn deeper(&mut self, depth: usize) -> usize {
        depth + 1 + self.rng.next_usize_below(4)
    }

    /// The line breaks for `breaks` line ends in a folded text, and the next indentation.
    fn folded_break(&mut self, breaks: usize, depth: usize) {
        for _ in 0..=breaks {
            self.out.push('\n');
        }
        let deeper = self.deeper(depth);
        self.spaces(deeper);
        self.report.folds += 1;
    }

    /// Writes `text` with folds at some of its single spaces and at each of its line ends.
    fn folding(&mut self, text: &str, depth: usize, is_single: bool) {
        let chars: Vec<char> = text.chars().collect();
        let mut at = 0;
        while at < chars.len() {
            let ch = chars[at];
            if ch == '\n' {
                let breaks = chars[at..].iter().take_while(|ch| **ch == '\n').count();
                self.folded_break(breaks, depth);
                at += breaks;
                continue;
            }
            let is_lone_space = ch == ' '
                && at > 0
                && !matches!(chars[at - 1], ' ' | '\t' | '\n')
                && chars.get(at + 1).is_some_and(|next| !matches!(next, ' ' | '\t' | '\n' | '#'));
            if is_lone_space && self.rng.chance_percent(20) {
                self.folded_break(0, depth);
            } else if ch == '\'' && is_single {
                self.out.push_str("''");
            } else {
                self.out.push(ch);
            }
            at += 1;
        }
    }

    fn double_quoted(&mut self, text: &str, depth: usize) {
        self.out.push('"');
        let chars: Vec<char> = text.chars().collect();
        for (at, ch) in chars.iter().copied().enumerate() {
            let is_space = matches!(ch, ' ' | '\t');
            if at > 0 && !is_space && self.rng.chance_percent(5) {
                self.out.push_str("\\\n");
                let deeper = self.deeper(depth);
                self.spaces(deeper);
                self.report.folds += 1;
            }
            let named = match ch {
                '"' => Some("\\\""),
                '\\' => Some("\\\\"),
                '\n' => Some("\\n"),
                '\r' => Some("\\r"),
                '\t' => Some("\\t"),
                '\u{7}' => Some("\\a"),
                '\u{b}' => Some("\\v"),
                '\u{1b}' => Some("\\e"),
                '\u{85}' => Some("\\N"),
                '\u{2028}' => Some("\\L"),
                '/' if self.rng.chance_percent(50) => Some("\\/"),
                _ => None,
            };
            let code = u32::from(ch);
            let is_coded = self.rng.chance_percent(10) || (named.is_none() && needs_escape(ch));
            if is_coded {
                let _ = match self.rng.next_usize_below(3) {
                    0 if code < 0x100 => write!(self.out, "\\x{code:02X}"),
                    1 if code < 0x1_0000 => write!(self.out, "\\u{code:04x}"),
                    _ => write!(self.out, "\\U{code:08X}"),
                };
                self.report.escapes += 1;
            } else if let Some(named) = named {
                self.out.push_str(named);
                self.report.escapes += 1;
            } else {
                self.out.push(ch);
            }
        }
        self.out.push('"');
    }

    fn block(&mut self, text: &str, depth: usize, is_literal: bool) {
        self.out.push(if is_literal { '|' } else { '>' });
        let by = 1 + self.rng.next_usize_below(4);
        let has_indent = self.rng.chance_percent(30);
        let chomp = if self.is_exact { "-" } else { pick(self.rng, &["", "-", "+"]) };
        if has_indent && self.rng.chance_percent(50) {
            let _ = write!(self.out, "{by}{chomp}");
        } else if has_indent {
            let _ = write!(self.out, "{chomp}{by}");
        } else {
            self.out.push_str(chomp);
        }
        self.end_line();
        let mut is_first = true;
        for line in text.split('\n') {
            if !is_literal && !is_first && !line.is_empty() {
                // One more line end, because the first one of a group is a space.
                self.out.push('\n');
            }
            is_first = false;
            if line.is_empty() {
                self.out.push('\n');
                continue;
            }
            self.spaces(depth + by);
            let mut words = line.split(' ').peekable();
            let mut last = "";
            while let Some(word) = words.next() {
                self.out.push_str(word);
                if let Some(next) = words.peek() {
                    let can_fold = !is_literal
                        && !word.is_empty()
                        && !next.is_empty()
                        && !next.starts_with('\t')
                        && !last.ends_with('\t');
                    if can_fold && self.rng.chance_percent(20) {
                        self.out.push('\n');
                        self.spaces(depth + by);
                        self.report.folds += 1;
                    } else {
                        self.out.push(' ');
                    }
                }
                last = word;
            }
            self.out.push('\n');
        }
        for _ in 0..self.rng.next_usize_below(3) {
            self.out.push('\n');
        }
    }

    /// The forms that can hold `text`.
    fn forms(text: &str) -> [bool; STYLES] {
        let has_escape = text.chars().any(|ch| needs_escape(ch) && !matches!(ch, '\n' | '\t'));
        let lines: Vec<&str> = text.split('\n').collect();
        let is_white = |ch: char| matches!(ch, ' ' | '\t');
        let has_white_at_end =
            lines.iter().any(|line| line.starts_with(is_white) || line.ends_with(is_white));
        let is_null = matches!(text, "~" | "null");
        let bytes = text.as_bytes();
        let next_is_white = bytes.get(1).is_none_or(u8::is_ascii_whitespace);
        let starts_plain = match bytes[0] {
            b'-' | b'?' | b':' => !next_is_white,
            first => !b"[]{},&*!|>'\"%@`#".contains(&first),
        };
        let has_mark = lines.iter().any(|line| {
            line.starts_with('#')
                || line.contains(" #")
                || line.contains("\t#")
                || line.contains(": ")
                || line.contains(":\t")
                || line.ends_with(':')
        });
        let is_folded_safe = !has_escape && !has_white_at_end;
        [
            is_folded_safe && starts_plain && !has_mark && !is_null,
            is_folded_safe,
            true,
            !has_escape,
            is_folded_safe,
        ]
    }

    fn text(&mut self, text: &str, depth: usize) {
        let forms = Self::forms(text);
        let style = loop {
            let style = self.rng.next_usize_below(STYLES);
            if forms[style] {
                break style;
            }
        };
        self.report.styles[style] += 1;
        if self.rng.chance_percent(12) {
            self.end_line();
            let deeper = self.deeper(depth);
            self.spaces(deeper);
        } else {
            let by = 1 + self.rng.next_usize_below(2);
            self.spaces(by);
        }
        match style {
            0 => {
                self.folding(text, depth, false);
                self.end_line();
            }
            1 => {
                self.out.push('\'');
                self.folding(text, depth, true);
                self.out.push('\'');
                self.end_line();
            }
            2 => {
                self.double_quoted(text, depth);
                self.end_line();
            }
            _ => self.block(text, depth, style == 3),
        }
    }

    fn flow_gap(&mut self, depth: usize) {
        if self.rng.chance_percent(20) {
            self.end_line();
            let deeper = self.deeper(depth);
            self.spaces(deeper);
        } else {
            let by = self.rng.next_usize_below(2);
            self.spaces(by);
        }
    }

    fn names(&mut self, names: &[String], depth: usize) {
        if names.is_empty() || self.rng.chance_percent(50) {
            if self.rng.chance_percent(20) {
                self.end_line();
                let deeper = self.deeper(depth);
                self.spaces(deeper);
            } else {
                self.out.push(' ');
            }
            self.out.push('[');
            for (at, name) in names.iter().enumerate() {
                self.flow_gap(depth);
                let quote = pick(self.rng, &["", "'", "\""]);
                let _ = write!(self.out, "{quote}{name}{quote}");
                self.flow_gap(depth);
                if at + 1 < names.len() || self.rng.chance_percent(30) {
                    self.out.push(',');
                }
            }
            self.flow_gap(depth);
            self.out.push(']');
            self.end_line();
            return;
        }
        self.end_line();
        let deeper = depth + self.rng.next_usize_below(4);
        for name in names {
            self.noise(depth);
            self.spaces(deeper);
            self.out.push('-');
            self.text(name, deeper);
        }
    }

    /// A list entry with fields, on the line of its dash or below it.
    fn entry(&mut self, fields: &[Field], dash: usize) {
        self.spaces(dash);
        self.out.push('-');
        let by = 1 + self.rng.next_usize_below(3);
        let depth = dash + 1 + by;
        let is_below = self.rng.chance_percent(15);
        if is_below {
            self.end_line();
        } else {
            self.spaces(by);
        }
        for (at, field) in fields.iter().enumerate() {
            if at > 0 || is_below {
                self.noise(depth);
                self.spaces(depth);
            }
            self.field(field, depth);
        }
    }

    fn field(&mut self, (key, value): &Field, depth: usize) {
        let _ = write!(self.out, "{key}:");
        self.is_exact = EXACT.contains(key);
        match value {
            Value::Text(text) => self.text(text, depth),
            Value::Raw(raw) => {
                let _ = write!(self.out, " {raw}");
                self.end_line();
            }
            Value::Names(names) => self.names(names, depth),
            Value::Fields(fields) => {
                self.end_line();
                let deeper = self.deeper(depth);
                for (key, text) in fields {
                    self.noise(depth);
                    self.spaces(deeper);
                    self.field(&(*key, Value::Text(text.clone())), deeper);
                }
            }
            Value::Entries(entries) => {
                self.end_line();
                let deeper = depth + self.rng.next_usize_below(3);
                for entry in entries {
                    self.noise(depth);
                    let fields: Vec<Field> =
                        entry.iter().map(|(key, text)| (*key, Value::Text(text.clone()))).collect();
                    self.entry(&fields, deeper);
                }
            }
        }
    }

    fn plan(&mut self, tasks: &[Vec<Field>], after: &str) {
        self.noise(4);
        if self.rng.chance_percent(30) {
            self.out.push_str("---");
            self.end_line();
            self.noise(4);
        }
        self.out.push_str("tasks:");
        self.end_line();
        let dash = self.rng.next_usize_below(4);
        for task in tasks {
            self.noise(dash);
            let mut fields = task.clone();
            self.rng.shuffle(&mut fields);
            self.entry(&fields, dash);
        }
        self.noise(0);
        self.out.push_str(after);
        if after.is_empty() && self.rng.chance_percent(30) {
            self.out.push_str("...");
            self.end_line();
            self.noise(4);
        }
    }
}

fn write(
    rng: &mut SimRng,
    report: &mut PlanTextReport,
    tasks: &[Vec<Field>],
    after: &str,
) -> String {
    let mark = if rng.chance_percent(15) { "\u{feff}" } else { "" };
    let line_end = pick(rng, &["\n", "\n", "\r\n", "\r"]);
    let mut writer = Writer { out: String::new(), rng, report, is_exact: false };
    writer.plan(tasks, after);
    format!("{mark}{}", writer.out.replace('\n', line_end))
}

fn hex(rng: &mut SimRng) -> String {
    let len = pick(rng, &[40, 64]);
    (0..len).map(|_| pick(rng, &['0', '3', '9', 'a', 'c', 'f'])).collect()
}

/// Fields that `dag-chart` writes and that a run does not use.
fn unused_fields(rng: &mut SimRng) -> Vec<Field> {
    let mut fields = Vec::new();
    for key in ["error", "evidence", "evidence_waived", "qualification_evidence"] {
        if rng.chance_percent(15) {
            fields.push((key, Value::Text(text(rng, false))));
        }
    }
    for key in ["git_base_revision", "git_head_revision"] {
        if rng.chance_percent(15) {
            fields.push((key, Value::Text(hex(rng))));
        }
    }
    if rng.chance_percent(15) {
        fields.push(("gh_pull_request", Value::Text("some-one/a.repo_1#120".to_owned())));
    }
    if rng.chance_percent(20) {
        let value = match rng.next_usize_below(4) {
            0 => Value::Raw("{}"),
            1 => Value::Raw("null"),
            _ => {
                let mut answers: Vec<_> = ["answer", "decision_maker", "evidence"]
                    .map(|key| (key, text(rng, false)))
                    .into();
                rng.shuffle(&mut answers);
                Value::Fields(answers)
            }
        };
        fields.push(("decision", value));
    }
    if rng.chance_percent(20) {
        let value = if rng.chance_percent(20) {
            Value::Raw("[]")
        } else {
            let entries = (0..=rng.next_usize_below(2)).map(|at| {
                vec![
                    ("id", format!("P-{at}")),
                    ("revision", hex(rng)),
                    ("first_consumer", hex(rng)),
                ]
            });
            Value::Entries(entries.collect())
        };
        fields.push(("git_prerequisites", value));
    }
    fields
}

/// A plan, and the fields that say the same.
fn plan(rng: &mut SimRng) -> Result<(TaskGraph, Vec<Vec<Field>>), SimError> {
    let statuses =
        [TaskStatus::Pending, TaskStatus::Active, TaskStatus::Completed, TaskStatus::Error];
    let mut tasks = Vec::new();
    let mut written = Vec::new();
    for at in 0..=rng.next_usize_below(4) {
        let id = format!("T-{at}");
        let title = text(rng, true);
        let status = pick(rng, &statuses);
        let needs: Vec<String> =
            (0..at).filter(|_| rng.chance_percent(50)).map(|at| format!("T-{at}")).collect();
        let ids: Result<Vec<_>, _> = needs.iter().map(|id| TaskId::from_str(id)).collect();
        let mut task =
            PlanTask::new(made(TaskId::from_str(&id))?, made(TaskTitle::from_str(&title))?, status)
                .with_depends_on(made(ids)?);
        let mut fields = vec![
            ("id", Value::Text(id)),
            ("title", Value::Text(title)),
            ("status", Value::Text(status.as_str().to_owned())),
        ];
        if !needs.is_empty() || rng.chance_percent(20) {
            fields.push(("depends_on", Value::Names(needs)));
        }
        if rng.chance_percent(70) {
            let text = text(rng, false);
            task = task.with_description(made(TaskDescription::from_str(&text))?);
            fields.push(("description", Value::Text(text)));
        } else if rng.chance_percent(30) {
            fields.push(("description", Value::Raw(pick(rng, &["", "~", "null", "NULL"]))));
        }
        if rng.chance_percent(30) {
            let text = text(rng, true);
            task = task.with_git_branch(made(TaskBranch::from_str(&text))?);
            fields.push(("git_branch", Value::Text(text)));
        }
        if rng.chance_percent(30) {
            let text = text(rng, true);
            task = task.with_git_worktree_path(made(TaskWorktreePath::from_str(&text))?);
            fields.push(("git_worktree_path", Value::Text(text)));
        }
        if rng.chance_percent(30) {
            let text = text(rng, true);
            task = task.with_assignee(made(TaskAssignee::from_str(&text))?);
            fields.push(("assignee", Value::Text(text)));
        }
        fields.extend(unused_fields(rng));
        tasks.push(task);
        written.push(fields);
    }
    Ok((made(TaskGraph::try_new(tasks))?, written))
}

fn replace(task: &mut Vec<Field>, key: &'static str, value: Value) {
    task.retain(|field| field.0 != key);
    task.push((key, value));
}

/// Makes one thing in the plan wrong, and says which error it must give.
fn spoil(rng: &mut SimRng, tasks: &mut Vec<Vec<Field>>) -> (Wrong, &'static str) {
    let at = rng.next_usize_below(tasks.len());
    let same = Value::Text("same".to_owned());
    let task = &mut tasks[at];
    match rng.next_usize_below(14) {
        0 => {
            let key = pick(rng, &["id", "title", "status"]);
            task.retain(|field| field.0 != key);
            (Wrong::FieldMissing, "")
        }
        1 => {
            let twice = task[rng.next_usize_below(task.len())].clone();
            task.push(twice);
            (Wrong::FieldTwice, "")
        }
        2 => {
            task.push((pick(rng, &["titles", "Title", "'title'", "depends"]), same));
            (Wrong::FieldUnknown, "")
        }
        3 => {
            let keys = [
                "baseline_gates",
                "edge_decision",
                "functional_checkpoint",
                "provisional_prerequisite",
            ];
            task.push((pick(rng, &keys), same));
            (Wrong::FieldUnsupported, "")
        }
        4 => {
            let key = pick(rng, &["id", "title", "status"]);
            let raw = pick(rng, &["", "~", "null"]);
            replace(task, key, Value::Raw(raw));
            (Wrong::FieldValue, "")
        }
        5 => {
            let (key, bad) = pick(
                rng,
                &[
                    ("status", "done"),
                    ("id", "a b"),
                    ("title", "a\u{1b}b"),
                    ("git_base_revision", "12ab"),
                    ("gh_pull_request", "some-one/repo#0"),
                    ("assignee", "a\u{202e}b"),
                ],
            );
            replace(task, key, Value::Text(bad.to_owned()));
            (Wrong::FieldValue, "")
        }
        6 => {
            let of = pick(rng, &["T-9", "T-0"]);
            // The first task is before each other one, so that it cannot need one of them.
            let needs = tasks.last().map_or_else(Vec::new, |_| vec![of.to_owned()]);
            tasks[0].retain(|field| field.0 != "depends_on");
            tasks[0].push(("depends_on", Value::Names(needs)));
            (Wrong::Graph, "")
        }
        7 => {
            let again = tasks[at].clone();
            tasks.push(again);
            (Wrong::Graph, "")
        }
        8 => (Wrong::TopTwice, "tasks: []\n"),
        9 => (Wrong::TopUnsupported, pick(rng, &TOP_UNSUPPORTED)),
        11 => {
            replace(task, "title", Value::Raw(pick(rng, &BAD_VALUES)));
            (Wrong::Syntax, "")
        }
        12 => {
            let key = pick(rng, &["title", "git_branch", "git_worktree_path", "assignee"]);
            replace(task, key, Value::Raw(pick(rng, &BAD_ENDS)));
            (Wrong::FieldValue, "")
        }
        10 => (Wrong::TopUnknown, pick(rng, &["task: a\n", "Tasks: a\n", "x: a\n"])),
        _ => {
            let key = pick(rng, &["decision", "git_prerequisites"]);
            task.retain(|field| field.0 != key);
            let short = vec![("evidence", "a".to_owned()), ("answer", "b".to_owned())];
            let short_entry = vec![("id", "P-1".to_owned())];
            task.push(if key == "decision" {
                (key, Value::Fields(short))
            } else {
                (key, Value::Entries(vec![short_entry]))
            });
            (Wrong::FieldValue, "")
        }
    }
}

/// A title in a block at the end of the file has a line end only if the file has one there.
fn check_last_line(rng: &mut SimRng) -> Result<(), SimError> {
    let title = made(TaskTitle::from_str(&text(rng, true)))?;
    let is_strip = rng.chance_percent(30);
    let chomp = if is_strip { "-" } else { pick(rng, &["", "+"]) };
    let style = pick(rng, &["|", ">"]);
    let has_end = rng.chance_percent(50);
    let end = if has_end { pick(rng, &["\n", "\r\n", "\r", "\n\n"]) } else { "" };
    let yaml = format!(
        "tasks:\n- id: T-0\n  status: pending\n  title: {style}{chomp}\n    {}{end}",
        title.as_str()
    );
    let read = TaskGraph::from_str(&yaml).map_err(|err| wrong_of(&err).0);
    if has_end && !is_strip {
        return check(read == Err(Wrong::FieldValue), "plan_text_line_end_accepted");
    }
    let task = PlanTask::new(made(TaskId::from_str("T-0"))?, title, TaskStatus::Pending);
    check(read == Ok(made(TaskGraph::try_new(vec![task]))?), "plan_text_last_line")
}

/// Writes a plan in many forms, and with one wrong thing.
pub(crate) fn run_plan_text_chaos(seed: u64) -> Result<PlanTextReport, SimError> {
    let mut rng = SimRng::from_u64(seed ^ 0x51a7_c03e_9b1d_2f64);
    let mut report = PlanTextReport::default();
    let (graph, tasks) = plan(&mut rng)?;
    for _ in 0..FORMS {
        check_last_line(&mut rng)?;
        let mut yaml = write(&mut rng, &mut report, &tasks, "");
        if rng.chance_percent(20) {
            // The last line can be without a line end.
            let _ = yaml.pop();
        }
        let read = TaskGraph::from_str(&yaml).map_err(|_err| fail("plan_text_refused"))?;
        check(read == graph, "plan_text_changed")?;

        // One character that may not be there, at any place.
        let bad = pick(&mut rng, &['\u{0}', '\u{1b}', '\u{7f}', '\u{85}', '\u{2028}', '\u{2029}']);
        let mark = usize::from(yaml.starts_with('\u{feff}'));
        let count = yaml.chars().count() - mark;
        let place = mark + rng.next_usize_below(count + 1);
        let before: String = yaml.chars().take(place).collect();
        let is_in_line_end = before.ends_with('\r') && yaml[before.len()..].starts_with('\n');
        if !is_in_line_end {
            let ends = before.replace("\r\n", "\n").replace('\r', "\n");
            let line = 1 + ends.chars().filter(|ch| *ch == '\n').count();
            let spoiled = format!("{before}{bad}{}", &yaml[before.len()..]);
            let refused = TaskGraph::from_str(&spoiled).map_err(|err| wrong_of(&err));
            check(refused == Err((Wrong::Syntax, Some(line))), "plan_text_bad_character")?;
            report.refused += 1;
        }

        let mut spoiled = tasks.clone();
        let (wrong, after) = spoil(&mut rng, &mut spoiled);
        let yaml = write(&mut rng, &mut report, &spoiled, after);
        let lines = yaml.replace("\r\n", "\n").replace('\r', "\n").lines().count();
        let refused = TaskGraph::from_str(&yaml).map_err(|err| wrong_of(&err));
        let Err((found, line)) = refused else {
            return Err(fail("plan_text_wrong_plan_accepted"));
        };
        check(found == wrong, "plan_text_wrong_reason")?;
        check(line.is_none_or(|line| (1..=lines).contains(&line)), "plan_text_wrong_line")?;
        report.refused += 1;
    }
    Ok(report)
}

/// Bound to `spec/features/sim.feature` (`@SIM-50`).
#[test]
fn a_plan_means_the_same_in_each_form() {
    let mut total = PlanTextReport::default();
    for seed in 1..=200 {
        let ran = run_plan_text_chaos(seed);
        assert!(ran.is_ok(), "plan text seed {seed}: {ran:?}");
        let ran = ran.unwrap_or_default();
        for (sum, count) in total.styles.iter_mut().zip(ran.styles) {
            *sum += count;
        }
        total.folds += ran.folds;
        total.escapes += ran.escapes;
        total.refused += ran.refused;
    }
    assert!(total.styles.iter().all(|count| *count > 0), "{total:?}");
    assert!(total.folds > 0 && total.escapes > 0 && total.refused > 0, "{total:?}");
}
