//! GitHub Actions workflow pinning and `-latest` runner-tag enforcement.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use yaml_rust2::parser::{Event, MarkedEventReceiver, Parser};
use yaml_rust2::scanner::Marker;

use crate::collect_files;

/// Enforce that every `.github/workflows/*.yml` and `.yaml` file pins every
/// external `uses:` action to a 40-character commit SHA with a version comment
/// and contains zero `-latest` runner tags.
pub(crate) fn check_github_workflows_pinned(repo_root: &Path) -> Result<(), String> {
    let workflows_dir = repo_root.join(".github/workflows");
    if !workflows_dir.is_dir() {
        return Err(format!(
            "missing GitHub Actions workflows directory `{}`",
            workflows_dir.display()
        ));
    }

    let mut files = Vec::new();
    collect_files(&workflows_dir, &mut files)?;
    files.sort();

    let workflow_files: Vec<_> = files
        .into_iter()
        .filter(|path| {
            path.extension().and_then(|e| e.to_str()).is_some_and(|ext| {
                ext.eq_ignore_ascii_case("yml") || ext.eq_ignore_ascii_case("yaml")
            })
        })
        .collect();

    if workflow_files.is_empty() {
        return Err(format!(
            "no `.yml` or `.yaml` workflow files found under `{}`",
            workflows_dir.display()
        ));
    }

    for file in workflow_files {
        let content = fs::read_to_string(&file)
            .map_err(|err| format!("failed to read `{}`: {err}", file.display()))?;
        if let Some(reason) = find_workflow_pinning_violation(&content) {
            return Err(format!("workflow pinning violation in `{}`: {reason}", file.display()));
        }
    }

    Ok(())
}

fn split_yaml_comment(line: &str) -> (&str, Option<&str>) {
    let bytes = line.as_bytes();
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    for (idx, &b) in bytes.iter().enumerate() {
        if in_double {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_double = false;
            }
            continue;
        }
        if in_single {
            if b == b'\'' {
                in_single = false;
            }
            continue;
        }
        match b {
            b'"' => in_double = true,
            b'\'' => in_single = true,
            b'#' if idx == 0 || bytes[idx - 1].is_ascii_whitespace() => {
                return (&line[..idx], Some(&line[idx + 1..]));
            }
            _ => {}
        }
    }
    (line, None)
}

fn is_valid_semver_numeric_id(seg: &str) -> bool {
    !seg.is_empty()
        && seg.bytes().all(|b| b.is_ascii_digit())
        && (seg.len() == 1 || !seg.starts_with('0'))
}

fn is_valid_semver_dotted_ids(part: &str, reject_numeric_leading_zeros: bool) -> bool {
    !part.is_empty()
        && part.split('.').all(|seg| {
            !seg.is_empty()
                && seg.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
                && seg.bytes().any(|b| b.is_ascii_alphanumeric())
                && (!reject_numeric_leading_zeros
                    || !seg.bytes().all(|b| b.is_ascii_digit())
                    || seg.len() == 1
                    || !seg.starts_with('0'))
        })
}

/// Validates a trailing `# v<version>` comment on a pinned GitHub Action `uses:`.
///
/// Accepts strict `vX.Y.Z` `SemVer` (with optional prerelease and build metadata) as well
/// as major-only `vX` and major.minor `vX.Y` tags used by upstream actions that do not
/// publish patch tags (such as `dtolnay/rust-toolchain` `# v1`). Rejects leading zeros
/// in core and numeric prerelease identifiers per `SemVer` 2.0.0.
fn is_version_comment(comment: &str) -> bool {
    let Some(first) = comment.split_whitespace().next() else {
        return false;
    };
    let Some(after_v) = first.strip_prefix('v') else {
        return false;
    };
    let (without_build, build) = match after_v.split_once('+') {
        Some((head, tail)) => (head, Some(tail)),
        None => (after_v, None),
    };
    let (core, prerelease) = match without_build.split_once('-') {
        Some((head, tail)) => (head, Some(tail)),
        None => (without_build, None),
    };
    let core_parts: Vec<&str> = core.split('.').collect();
    let has_suffix = prerelease.is_some() || build.is_some();
    let core_len_valid =
        if has_suffix { core_parts.len() == 3 } else { (1..=3).contains(&core_parts.len()) };
    let core_valid =
        core_len_valid && core_parts.iter().all(|part| is_valid_semver_numeric_id(part));
    let prerelease_valid = prerelease.is_none_or(|p| is_valid_semver_dotted_ids(p, true));
    let build_valid = build.is_none_or(|b| is_valid_semver_dotted_ids(b, false));
    core_valid && prerelease_valid && build_valid
}

fn validate_uses_pin(line_no: usize, value: &str, comment_part: Option<&str>) -> Option<String> {
    let value = value.trim();
    if value.starts_with("./") {
        return None;
    }
    let Some((action, git_ref)) = value.rsplit_once('@') else {
        return Some(format!("line {line_no}: `uses: {value}` is missing `@<40-char-sha>` pin"));
    };
    if action.is_empty() || git_ref.len() != 40 || !git_ref.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Some(format!("line {line_no}: `uses: {value}` must pin a 40-character commit SHA"));
    }
    if !comment_part.is_some_and(is_version_comment) {
        return Some(format!(
            "line {line_no}: `uses: {value}` must include a trailing `# v<version>` comment"
        ));
    }
    None
}

fn find_latest_tag_violation(line_no: usize, text: &str) -> Option<String> {
    for raw_token in text
        .split(|c: char| c.is_whitespace() || matches!(c, '[' | ']' | '{' | '}' | ',' | '"' | '\''))
    {
        let token = raw_token.trim_end_matches(':');
        if token.is_empty() {
            continue;
        }
        let lower = token.to_ascii_lowercase();
        if lower.ends_with("-latest") || lower.ends_with(":latest") {
            return Some(format!(
                "line {line_no}: forbidden floating `latest` runner or image tag `{token}`"
            ));
        }
    }
    None
}

#[derive(Debug)]
enum YamlFrame {
    Sequence,
    Mapping { expecting_key: bool, current_key: Option<(String, usize)> },
}

fn is_mapping_key(frame: &YamlFrame, expected: &str) -> bool {
    matches!(
        frame,
        YamlFrame::Mapping { current_key: Some((key, _)), .. } if key == expected
    )
}

fn is_any_mapping_key(frame: &YamlFrame) -> bool {
    matches!(frame, YamlFrame::Mapping { current_key: Some(_), .. })
}

fn is_exempt_display_or_run_path(frames: &[YamlFrame]) -> bool {
    match frames {
        // Workflow display name: `name: ...`
        [f0] => is_mapping_key(f0, "name"),
        // Job display name: `jobs.<job_id>.name: ...`
        [f0, f1, f2] => {
            is_mapping_key(f0, "jobs") && is_any_mapping_key(f1) && is_mapping_key(f2, "name")
        }
        // Composite action step display name or script: `runs.steps[*].(name|run): ...`
        [f0, f1, YamlFrame::Sequence, f3] => {
            is_mapping_key(f0, "runs")
                && is_mapping_key(f1, "steps")
                && (is_mapping_key(f3, "name") || is_mapping_key(f3, "run"))
        }
        // Workflow job step display name or script: `jobs.<job_id>.steps[*].(name|run): ...`
        [f0, f1, f2, YamlFrame::Sequence, f4] => {
            is_mapping_key(f0, "jobs")
                && is_any_mapping_key(f1)
                && is_mapping_key(f2, "steps")
                && (is_mapping_key(f4, "name") || is_mapping_key(f4, "run"))
        }
        _ => false,
    }
}

struct WorkflowPinningVisitor<'a> {
    lines: Vec<&'a str>,
    frames: Vec<YamlFrame>,
    scalar_anchors: BTreeMap<usize, String>,
    violation: Option<String>,
}

impl<'a> WorkflowPinningVisitor<'a> {
    fn new(workflow_yaml: &'a str) -> Self {
        Self {
            lines: workflow_yaml.lines().collect(),
            frames: Vec::new(),
            scalar_anchors: BTreeMap::new(),
            violation: None,
        }
    }

    fn comment_on_line(&self, line_no: usize) -> Option<&'a str> {
        let line = self.lines.get(line_no.checked_sub(1)?)?;
        split_yaml_comment(line).1
    }

    fn current_mapping_key(&self) -> Option<(&str, usize)> {
        match self.frames.last() {
            Some(YamlFrame::Mapping {
                expecting_key: false,
                current_key: Some((key, key_line)),
            }) => Some((key.as_str(), *key_line)),
            _ => None,
        }
    }

    fn finish_parent_entry(&mut self) {
        if let Some(YamlFrame::Mapping { expecting_key, current_key }) = self.frames.last_mut() {
            *expecting_key = !*expecting_key;
            *current_key = None;
        }
    }

    fn inspect_scalar_value(&mut self, value: &str, line_no: usize) {
        if let Some((key, key_line)) = self.current_mapping_key()
            && key == "uses"
        {
            let comment = self.comment_on_line(line_no).or_else(|| self.comment_on_line(key_line));
            if let Some(err) = validate_uses_pin(line_no, value, comment) {
                self.violation = Some(err);
                return;
            }
        }
        if !is_exempt_display_or_run_path(&self.frames)
            && let Some(err) = find_latest_tag_violation(line_no, value)
        {
            self.violation = Some(err);
        }
    }

    fn handle_scalar_or_alias(&mut self, value: Option<String>, line_no: usize) {
        if let Some(YamlFrame::Mapping { expecting_key, current_key }) = self.frames.last_mut()
            && *expecting_key
        {
            *current_key = value.map(|key| (key, line_no));
            *expecting_key = false;
            return;
        }
        if let Some(val) = value {
            self.inspect_scalar_value(&val, line_no);
        }
        if let Some(YamlFrame::Mapping { expecting_key, current_key }) = self.frames.last_mut() {
            *expecting_key = true;
            *current_key = None;
        }
    }
}

impl MarkedEventReceiver for WorkflowPinningVisitor<'_> {
    fn on_event(&mut self, ev: Event, mark: Marker) {
        if self.violation.is_some() {
            return;
        }
        let line_no = mark.line().max(1);
        match ev {
            Event::DocumentStart => {
                self.frames.clear();
                self.scalar_anchors.clear();
            }
            Event::MappingStart(_, _) => {
                self.frames.push(YamlFrame::Mapping { expecting_key: true, current_key: None });
            }
            Event::SequenceStart(_, _) => {
                self.frames.push(YamlFrame::Sequence);
            }
            Event::MappingEnd | Event::SequenceEnd => {
                self.frames.pop();
                self.finish_parent_entry();
            }
            Event::Scalar(value, _, anchor_id, _) => {
                if anchor_id != 0 {
                    self.scalar_anchors.insert(anchor_id, value.clone());
                }
                self.handle_scalar_or_alias(Some(value), line_no);
            }
            Event::Alias(anchor_id) => {
                let value = self.scalar_anchors.get(&anchor_id).cloned();
                self.handle_scalar_or_alias(value, line_no);
            }
            Event::Nothing | Event::StreamStart | Event::StreamEnd | Event::DocumentEnd => {}
        }
    }
}

pub(super) fn find_workflow_pinning_violation(workflow_yaml: &str) -> Option<String> {
    let mut visitor = WorkflowPinningVisitor::new(workflow_yaml);
    let mut parser = Parser::new_from_str(workflow_yaml);
    if let Err(err) = parser.load(&mut visitor, true) {
        if let Some(violation) = visitor.violation {
            return Some(violation);
        }
        let line_no = err.marker().line().max(1);
        return Some(format!("line {line_no}: invalid workflow YAML: {}", err.info()));
    }
    visitor.violation
}
