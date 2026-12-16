//! GitHub Actions workflow lockfile pinning (`.github/workflows/actions.lock`)
//! and `-latest` runner/image tag enforcement.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs;
use std::path::Path;
use std::sync::LazyLock;

use regex_lite::Regex;
use yaml_rust2::parser::{Event, MarkedEventReceiver, Parser};
use yaml_rust2::scanner::Marker;
use yaml_rust2::{Yaml, YamlLoader};

use crate::collect_files;

const LOCKFILE_REL_PATH: &str = ".github/workflows/actions.lock";

static LOCKFILE_COMMIT_RE: LazyLock<Regex> = LazyLock::new(|| {
    #[expect(
        clippy::expect_used,
        reason = "compile-time static regex literal verified by unit tests"
    )]
    Regex::new(r"^sha1-[0-9a-f]{40}$").expect("LOCKFILE_COMMIT_RE must compile")
});

static HEX_SHA40_RE: LazyLock<Regex> = LazyLock::new(|| {
    #[expect(
        clippy::expect_used,
        reason = "compile-time static regex literal verified by unit tests"
    )]
    Regex::new(r"^[0-9A-Fa-f]{40}$").expect("HEX_SHA40_RE must compile")
});

static LOCKFILE_PIN_KEY_RE: LazyLock<Regex> = LazyLock::new(|| {
    #[expect(
        clippy::expect_used,
        reason = "compile-time static regex literal verified by unit tests"
    )]
    // Explicit ASCII classes: lowercase GitHub `owner/repo` + non-whitespace printable ASCII ref (excluding `@`).
    Regex::new(
        r"^([a-z0-9_-][a-z0-9._-]{0,99}/[a-z0-9_-][a-z0-9._-]{0,99})@([\x21-\x3f\x41-\x7e]{1,256})$",
    )
    .expect("LOCKFILE_PIN_KEY_RE must compile")
});

/// Anchored validator for external `uses: owner/repo[/subpath]@<ref>` values.
/// Rejects empty, `.`, `..`, whitespace, and non-ASCII segments while capturing
/// `(owner, repo, git_ref)`.
static EXTERNAL_USES_PIN_RE: LazyLock<Regex> = LazyLock::new(|| {
    #[expect(
        clippy::expect_used,
        reason = "compile-time static regex literal verified by unit tests"
    )]
    Regex::new(concat!(
        r"^",
        r"([A-Za-z0-9_-][A-Za-z0-9._-]{0,99})",
        r"/",
        r"([A-Za-z0-9_-][A-Za-z0-9._-]{0,99})",
        r"(?:/(?:\.{0,2}[A-Za-z0-9_-][A-Za-z0-9._-]{0,99}|\.{3,100}[A-Za-z0-9._-]{0,99})){0,16}",
        r"@",
        r"([\x21-\x3f\x41-\x7e]{1,256})",
        r"$",
    ))
    .expect("EXTERNAL_USES_PIN_RE must compile")
});

/// Validates an explicit `SemVer` 2.0.0 `v<version>` tag (with optional slash-delimited
/// prefix segments such as `verify/v0.5.1`). Rejects leading zeros in core and pure-numeric
/// prerelease identifiers, `.`/`..` path segments, and non-ASCII characters.
static EXPLICIT_VERSION_TAG_RE: LazyLock<Regex> = LazyLock::new(|| {
    #[expect(
        clippy::expect_used,
        reason = "compile-time static regex literal verified by unit tests"
    )]
    Regex::new(concat!(
        r"^",
        r"(?:(?:\.{0,2}[0-9A-Za-z_-][0-9A-Za-z._-]*|\.{3,}[0-9A-Za-z._-]*)/)*",
        r"v",
        r"(?:",
        r"(?:0|[1-9][0-9]*)(?:\.(?:0|[1-9][0-9]*)){0,2}",
        r"|",
        r"(?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*)",
        r"(?:-(?:(?:0|[1-9][0-9]*)|[0-9-]*[A-Za-z][0-9A-Za-z-]*|-[0-9-]*[0-9][0-9-]*|[0-9]+-[0-9-]*)(?:\.(?:(?:0|[1-9][0-9]*)|[0-9-]*[A-Za-z][0-9A-Za-z-]*|-[0-9-]*[0-9][0-9-]*|[0-9]+-[0-9-]*))*)?",
        r"(?:\+-*[0-9A-Za-z][0-9A-Za-z-]*(?:\.-*[0-9A-Za-z][0-9A-Za-z-]*)*)?",
        r")",
        r"$",
    ))
    .expect("EXPLICIT_VERSION_TAG_RE must compile")
});

// Intentionally unanchored token scanner matching `-latest` or `:latest`
// runner/image tags delimited by YAML whitespace or flow/quote punctuation.
static LATEST_TAG_TOKEN_RE: LazyLock<Regex> = LazyLock::new(|| {
    #[expect(
        clippy::expect_used,
        reason = "compile-time static regex literal verified by unit tests"
    )]
    Regex::new(r#"(?i)([^ \t\n\r\x0c\[\]{},"']*[-:]latest):*(?:$|[ \t\n\r\x0c\[\]{},"'])"#)
        .expect("LATEST_TAG_TOKEN_RE must compile")
});

/// Floating Git refs forbidden in workflow `uses:` clauses.
const FLOATING_GIT_REFS: &[&str] =
    &["canary", "dev", "develop", "edge", "head", "latest", "main", "master", "next", "nightly"];

/// Enforce that `.github/workflows/actions.lock` exists, parses cleanly with
/// immutable `sha1-<40-char-hex>` commit pins, and matches every `.yml`/`.yaml`
/// workflow under `.github/workflows/` with zero floating refs, zero orphaned
/// or stale lockfile entries, and zero `-latest`/`:latest` runner or image tags.
pub(crate) fn check_github_workflows_pinned(repo_root: &Path) -> Result<(), String> {
    let workflows_dir = repo_root.join(".github/workflows");
    if !workflows_dir.is_dir() {
        return Err(format!(
            "missing GitHub Actions workflows directory `{}`",
            workflows_dir.display()
        ));
    }

    let lockfile_path = repo_root.join(LOCKFILE_REL_PATH);
    if !lockfile_path.is_file() {
        return Err(format!(
            "missing GitHub Actions lockfile `{}`; run `gh actions-lock` to generate it",
            lockfile_path.display()
        ));
    }
    let lockfile_content = fs::read_to_string(&lockfile_path)
        .map_err(|err| format!("failed to read `{}`: {err}", lockfile_path.display()))?;
    let lockfile = parse_actions_lockfile(&lockfile_path, &lockfile_content)?;

    let workflow_files = collect_workflow_files(&workflows_dir)?;
    let mut discovered_workflows: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();

    for file in workflow_files {
        let content = fs::read_to_string(&file)
            .map_err(|err| format!("failed to read `{}`: {err}", file.display()))?;
        let used_pins = inspect_workflow_yaml(&content).map_err(|reason| {
            format!("workflow pinning violation in `{}`: {reason}", file.display())
        })?;
        let rel_path =
            file.strip_prefix(repo_root).unwrap_or(&file).to_string_lossy().replace('\\', "/");
        discovered_workflows.insert(rel_path, used_pins);
    }

    verify_lockfile_parity(&lockfile_path, &discovered_workflows, &lockfile)
}

fn collect_workflow_files(workflows_dir: &Path) -> Result<Vec<std::path::PathBuf>, String> {
    let mut files = Vec::new();
    collect_files(workflows_dir, &mut files)?;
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

    Ok(workflow_files)
}

#[derive(Debug)]
struct LockedDependency {
    uses: BTreeSet<String>,
}

#[derive(Debug)]
struct ActionsLockfile {
    workflows: BTreeMap<String, BTreeSet<String>>,
    dependencies: BTreeMap<String, LockedDependency>,
}

fn parse_actions_lockfile(path: &Path, content: &str) -> Result<ActionsLockfile, String> {
    let docs = YamlLoader::load_from_str(content)
        .map_err(|err| format!("invalid actions lockfile YAML in `{}`: {err}", path.display()))?;
    let [root_doc] = docs.as_slice() else {
        return Err(format!(
            "invalid actions lockfile `{}`: expected a single YAML document",
            path.display()
        ));
    };
    let Yaml::Hash(root) = root_doc else {
        return Err(format!(
            "invalid actions lockfile `{}`: top-level value must be a YAML mapping",
            path.display()
        ));
    };

    let version_val = hash_get_str(root, "version").ok_or_else(|| {
        format!("invalid actions lockfile `{}`: missing required `version` field", path.display())
    })?;
    let Some(version_str) = version_val.as_str().map(str::trim) else {
        return Err(format!(
            "invalid actions lockfile `{}`: `version` must be a non-empty string",
            path.display()
        ));
    };
    if version_str.is_empty() {
        return Err(format!(
            "invalid actions lockfile `{}`: `version` must be a non-empty string",
            path.display()
        ));
    }

    let workflows = parse_lockfile_workflows(path, root)?;
    let dependencies = parse_lockfile_dependencies(path, root)?;

    Ok(ActionsLockfile { workflows, dependencies })
}

fn hash_get_str<'a>(map: &'a yaml_rust2::yaml::Hash, key: &str) -> Option<&'a Yaml> {
    map.get(&Yaml::String(key.to_owned()))
}

fn parse_lockfile_workflows(
    path: &Path,
    root: &yaml_rust2::yaml::Hash,
) -> Result<BTreeMap<String, BTreeSet<String>>, String> {
    let mut workflows = BTreeMap::new();
    let Some(wf_yaml) = hash_get_str(root, "workflows") else {
        return Ok(workflows);
    };
    let Yaml::Hash(wf_map) = wf_yaml else {
        return Err(format!(
            "invalid actions lockfile `{}`: `workflows` must be a YAML mapping",
            path.display()
        ));
    };

    for (k, v) in wf_map {
        let Some(wf_path) = k.as_str().map(str::trim) else {
            return Err(format!(
                "invalid actions lockfile `{}`: workflow key under `workflows` must be a string",
                path.display()
            ));
        };
        if wf_path.is_empty() || wf_path.starts_with('/') || wf_path.contains("..") {
            return Err(format!(
                "invalid actions lockfile `{}`: invalid workflow path `{wf_path}`",
                path.display()
            ));
        }
        let Yaml::Array(items) = v else {
            return Err(format!(
                "invalid actions lockfile `{}`: `workflows[\"{wf_path}\"]` must be a YAML sequence",
                path.display()
            ));
        };
        let mut pins = BTreeSet::new();
        for item in items {
            let Some(pin) = item.as_str().map(str::trim) else {
                return Err(format!(
                    "invalid actions lockfile `{}`: `workflows[\"{wf_path}\"]` contains a non-string entry",
                    path.display()
                ));
            };
            validate_lockfile_pin_key(path, pin)?;
            pins.insert(pin.to_owned());
        }
        workflows.insert(wf_path.to_owned(), pins);
    }

    Ok(workflows)
}

fn parse_lockfile_dependencies(
    path: &Path,
    root: &yaml_rust2::yaml::Hash,
) -> Result<BTreeMap<String, LockedDependency>, String> {
    let mut dependencies = BTreeMap::new();
    let Some(deps_yaml) = hash_get_str(root, "dependencies") else {
        return Ok(dependencies);
    };
    let Yaml::Hash(dep_map) = deps_yaml else {
        return Err(format!(
            "invalid actions lockfile `{}`: `dependencies` must be a YAML mapping",
            path.display()
        ));
    };

    for (k, v) in dep_map {
        let Some(dep_key) = k.as_str().map(str::trim) else {
            return Err(format!(
                "invalid actions lockfile `{}`: dependency key under `dependencies` must be a string",
                path.display()
            ));
        };
        let (_, expected_ref) = validate_lockfile_pin_key(path, dep_key)?;
        let Yaml::Hash(entry) = v else {
            return Err(format!(
                "invalid actions lockfile `{}`: `dependencies[\"{dep_key}\"]` must be a YAML mapping",
                path.display()
            ));
        };
        let dep = parse_single_locked_dependency(path, dep_key, expected_ref, entry)?;
        dependencies.insert(dep_key.to_owned(), dep);
    }

    Ok(dependencies)
}

fn parse_single_locked_dependency(
    path: &Path,
    dep_key: &str,
    expected_ref: &str,
    entry: &yaml_rust2::yaml::Hash,
) -> Result<LockedDependency, String> {
    let ref_str = hash_get_str(entry, "ref")
        .and_then(Yaml::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            format!(
                "invalid actions lockfile `{}`: `dependencies[\"{dep_key}\"]` is missing a non-empty `ref` string",
                path.display()
            )
        })?;
    if ref_str != expected_ref {
        return Err(format!(
            "invalid actions lockfile `{}`: `dependencies[\"{dep_key}\"].ref` (`{ref_str}`) does not match key ref `{expected_ref}`",
            path.display()
        ));
    }

    let commit_str = hash_get_str(entry, "commit")
        .and_then(Yaml::as_str)
        .map(str::trim)
        .ok_or_else(|| {
            format!(
                "invalid actions lockfile `{}`: `dependencies[\"{dep_key}\"]` is missing a `commit` SHA string",
                path.display()
            )
        })?;
    if !is_valid_lockfile_commit(commit_str) {
        return Err(format!(
            "invalid actions lockfile `{}`: `dependencies[\"{dep_key}\"].commit` (`{commit_str}`) must be `sha1-<40-char-lowercase-hex>`",
            path.display()
        ));
    }

    let owner_id = hash_get_str(entry, "owner_id").and_then(Yaml::as_i64).unwrap_or(0);
    if owner_id <= 0 {
        return Err(format!(
            "invalid actions lockfile `{}`: `dependencies[\"{dep_key}\"]` must declare a positive integer `owner_id`",
            path.display()
        ));
    }

    let repo_id = hash_get_str(entry, "repo_id").and_then(Yaml::as_i64).unwrap_or(0);
    if repo_id <= 0 {
        return Err(format!(
            "invalid actions lockfile `{}`: `dependencies[\"{dep_key}\"]` must declare a positive integer `repo_id`",
            path.display()
        ));
    }

    if let Some(host_yaml) = hash_get_str(entry, "hostname")
        && host_yaml.as_str().map(str::trim).is_none_or(str::is_empty)
    {
        return Err(format!(
            "invalid actions lockfile `{}`: `dependencies[\"{dep_key}\"].hostname` must be a non-empty string",
            path.display()
        ));
    }

    let mut uses = BTreeSet::new();
    if let Some(uses_yaml) = hash_get_str(entry, "uses") {
        let Yaml::Array(items) = uses_yaml else {
            return Err(format!(
                "invalid actions lockfile `{}`: `dependencies[\"{dep_key}\"].uses` must be a YAML sequence",
                path.display()
            ));
        };
        for item in items {
            let Some(child) = item.as_str().map(str::trim) else {
                return Err(format!(
                    "invalid actions lockfile `{}`: `dependencies[\"{dep_key}\"].uses` contains a non-string entry",
                    path.display()
                ));
            };
            validate_lockfile_pin_key(path, child)?;
            uses.insert(child.to_owned());
        }
    }

    Ok(LockedDependency { uses })
}

fn validate_lockfile_pin_key<'a>(path: &Path, key: &'a str) -> Result<(&'a str, &'a str), String> {
    let Some((nwo, _)) = key.rsplit_once('@') else {
        return Err(format!(
            "invalid actions lockfile `{}`: pin key `{key}` is missing `@<ref>`",
            path.display()
        ));
    };
    let mut parts = nwo.split('/');
    if !matches!((parts.next(), parts.next(), parts.next()), (Some(_), Some(_), None)) {
        return Err(format!(
            "invalid actions lockfile `{}`: pin key `{key}` must have `owner/repo@ref` format",
            path.display()
        ));
    }
    let Some(caps) = LOCKFILE_PIN_KEY_RE.captures(key) else {
        return Err(format!(
            "invalid actions lockfile `{}`: pin key `{key}` must use lowercase `owner/repo@ref` without whitespace",
            path.display()
        ));
    };
    let (Some(matched_nwo), Some(matched_ref)) = (caps.get(1), caps.get(2)) else {
        return Err(format!(
            "invalid actions lockfile `{}`: pin key `{key}` must use lowercase `owner/repo@ref` without whitespace",
            path.display()
        ));
    };
    Ok((matched_nwo.as_str(), matched_ref.as_str()))
}

fn is_valid_lockfile_commit(commit: &str) -> bool {
    LOCKFILE_COMMIT_RE.is_match(commit)
}

fn verify_lockfile_parity(
    lockfile_path: &Path,
    discovered_workflows: &BTreeMap<String, BTreeSet<String>>,
    lockfile: &ActionsLockfile,
) -> Result<(), String> {
    for (wf_path, used_pins) in discovered_workflows {
        let locked_pins = lockfile.workflows.get(wf_path);
        if !used_pins.is_empty() && locked_pins.is_none() {
            return Err(format!(
                "workflow `{wf_path}` is missing from `{}`; run `gh actions-lock`",
                lockfile_path.display()
            ));
        }

        for pin in used_pins {
            if !locked_pins.is_some_and(|set| set.contains(pin)) {
                return Err(format!(
                    "workflow `{wf_path}` uses unlocked action `{pin}` missing from `workflows[\"{wf_path}\"]` in `{}`; run `gh actions-lock`",
                    lockfile_path.display()
                ));
            }
            if !lockfile.dependencies.contains_key(pin) {
                return Err(format!(
                    "workflow `{wf_path}` uses action `{pin}` missing from `dependencies` in `{}`; run `gh actions-lock`",
                    lockfile_path.display()
                ));
            }
        }

        if let Some(locked_set) = locked_pins {
            for locked_pin in locked_set {
                if !used_pins.contains(locked_pin) {
                    return Err(format!(
                        "stale action entry `{locked_pin}` for workflow `{wf_path}` in `{}`; run `gh actions-lock`",
                        lockfile_path.display()
                    ));
                }
                if !lockfile.dependencies.contains_key(locked_pin) {
                    return Err(format!(
                        "workflow `{wf_path}` lockfile entry `{locked_pin}` is missing from `dependencies` in `{}`",
                        lockfile_path.display()
                    ));
                }
            }
        }
    }

    for wf_path in lockfile.workflows.keys() {
        if !discovered_workflows.contains_key(wf_path) {
            return Err(format!(
                "stale workflow `{wf_path}` in `{}` does not exist on disk; run `gh actions-lock`",
                lockfile_path.display()
            ));
        }
    }

    let mut reachable: BTreeSet<String> = BTreeSet::new();
    let mut queue: VecDeque<String> = VecDeque::new();
    for pins in lockfile.workflows.values() {
        for pin in pins {
            if reachable.insert(pin.clone()) {
                queue.push_back(pin.clone());
            }
        }
    }

    while let Some(dep_key) = queue.pop_front() {
        let Some(dep) = lockfile.dependencies.get(&dep_key) else {
            return Err(format!(
                "missing `dependencies` entry for `{dep_key}` in `{}`",
                lockfile_path.display()
            ));
        };
        for child in &dep.uses {
            if !lockfile.dependencies.contains_key(child) {
                return Err(format!(
                    "transitive dependency `{child}` referenced by `{dep_key}` is missing from `dependencies` in `{}`",
                    lockfile_path.display()
                ));
            }
            if reachable.insert(child.clone()) {
                queue.push_back(child.clone());
            }
        }
    }

    for dep_key in lockfile.dependencies.keys() {
        if !reachable.contains(dep_key) {
            return Err(format!(
                "orphaned dependency `{dep_key}` in `{}` is not referenced by any workflow; run `gh actions-lock`",
                lockfile_path.display()
            ));
        }
    }

    Ok(())
}

fn is_40_char_hex_sha(git_ref: &str) -> bool {
    HEX_SHA40_RE.is_match(git_ref)
}

fn is_explicit_version_tag(git_ref: &str) -> bool {
    EXPLICIT_VERSION_TAG_RE.is_match(git_ref)
}

fn is_floating_git_ref(git_ref: &str) -> bool {
    let lower = git_ref.to_ascii_lowercase();
    FLOATING_GIT_REFS.binary_search(&lower.as_str()).is_ok()
        || lower.ends_with("/latest")
        || lower.ends_with("-latest")
}

/// Validates a workflow `uses:` value and returns its canonical `owner/repo@ref`
/// lockfile key for external GitHub Actions, or `Ok(None)` for local/docker refs.
fn parse_external_uses_pin(line_no: usize, raw_value: &str) -> Result<Option<String>, String> {
    let value = raw_value.trim();
    if value.is_empty() {
        return Err(format!("line {line_no}: empty `uses:` value"));
    }
    if value.starts_with("./") || value.starts_with("$/") || value.starts_with("docker://") {
        return Ok(None);
    }
    if value.contains("${{") {
        return Err(format!(
            "line {line_no}: `uses: {value}` uses a dynamic expression that cannot be locked in `{LOCKFILE_REL_PATH}`"
        ));
    }
    let Some((_, raw_ref)) = value.rsplit_once('@') else {
        return Err(format!(
            "line {line_no}: `uses: {value}` is missing `@<version-or-sha>` ref backed by `{LOCKFILE_REL_PATH}`"
        ));
    };
    if raw_ref.is_empty() || raw_ref.bytes().any(|b| b.is_ascii_whitespace()) {
        return Err(format!(
            "line {line_no}: `uses: {value}` has an empty or whitespace-containing ref"
        ));
    }

    let Some(caps) = EXTERNAL_USES_PIN_RE.captures(value) else {
        return Err(format!(
            "line {line_no}: `uses: {value}` must specify a valid `owner/repo[/path]@<ref>`"
        ));
    };
    let (Some(owner), Some(repo), Some(git_ref)) = (
        caps.get(1).map(|m| m.as_str()),
        caps.get(2).map(|m| m.as_str()),
        caps.get(3).map(|m| m.as_str()),
    ) else {
        return Err(format!(
            "line {line_no}: `uses: {value}` must specify a valid `owner/repo[/path]@<ref>`"
        ));
    };

    if is_floating_git_ref(git_ref) {
        return Err(format!(
            "line {line_no}: `uses: {value}` uses forbidden floating ref `@{git_ref}`; pin an explicit version tag or 40-character commit SHA backed by `{LOCKFILE_REL_PATH}`"
        ));
    }

    let canonical_ref = if is_40_char_hex_sha(git_ref) {
        git_ref.to_ascii_lowercase()
    } else if is_explicit_version_tag(git_ref) {
        git_ref.to_owned()
    } else {
        return Err(format!(
            "line {line_no}: `uses: {value}` must pin an explicit version tag (such as `v1.2.3`) or 40-character commit SHA backed by `{LOCKFILE_REL_PATH}`"
        ));
    };

    let nwo = format!("{}/{}", owner.to_ascii_lowercase(), repo.to_ascii_lowercase());
    Ok(Some(format!("{nwo}@{canonical_ref}")))
}

fn find_latest_tag_violation(line_no: usize, text: &str) -> Option<String> {
    let caps = LATEST_TAG_TOKEN_RE.captures(text)?;
    let token = caps.get(1)?.as_str();
    Some(format!("line {line_no}: forbidden floating `latest` runner or image tag `{token}`"))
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

struct WorkflowPinningVisitor {
    frames: Vec<YamlFrame>,
    scalar_anchors: BTreeMap<usize, String>,
    used_pins: BTreeSet<String>,
    violation: Option<String>,
}

impl WorkflowPinningVisitor {
    fn new() -> Self {
        Self {
            frames: Vec::new(),
            scalar_anchors: BTreeMap::new(),
            used_pins: BTreeSet::new(),
            violation: None,
        }
    }

    fn current_mapping_key(&self) -> Option<&str> {
        match self.frames.last() {
            Some(YamlFrame::Mapping { expecting_key: false, current_key: Some((key, _)) }) => {
                Some(key.as_str())
            }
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
        if self.current_mapping_key() == Some("uses") {
            match parse_external_uses_pin(line_no, value) {
                Ok(Some(pin)) => {
                    self.used_pins.insert(pin);
                }
                Ok(None) => {}
                Err(err) => {
                    self.violation = Some(err);
                    return;
                }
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

impl MarkedEventReceiver for WorkflowPinningVisitor {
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

fn inspect_workflow_yaml(workflow_yaml: &str) -> Result<BTreeSet<String>, String> {
    let mut visitor = WorkflowPinningVisitor::new();
    let mut parser = Parser::new_from_str(workflow_yaml);
    if let Err(err) = parser.load(&mut visitor, true) {
        if let Some(violation) = visitor.violation {
            return Err(violation);
        }
        let line_no = err.marker().line().max(1);
        return Err(format!("line {line_no}: invalid workflow YAML: {}", err.info()));
    }
    if let Some(violation) = visitor.violation {
        return Err(violation);
    }
    Ok(visitor.used_pins)
}

#[cfg(test)]
pub(super) fn find_workflow_pinning_violation(workflow_yaml: &str) -> Option<String> {
    inspect_workflow_yaml(workflow_yaml).err()
}
