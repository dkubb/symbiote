//! Repository-local `skills/` artifact validation (naming, frontmatter,
//! `skills/README.md` index parity, and relative Markdown links).

use std::fs;
use std::path::Path;
use std::sync::LazyLock;

use regex_lite::Regex;
use yaml_rust2::{Yaml, YamlLoader};

use crate::collect_files;

use super::xtask_docs::{is_closing_fence, parse_opening_fence};

static SKILL_DIR_NAME_RE: LazyLock<Regex> = LazyLock::new(|| {
    #[expect(
        clippy::expect_used,
        reason = "compile-time static regex literal verified by unit tests"
    )]
    Regex::new(r"^symbiote-[a-z0-9-]{1,128}$").expect("SKILL_DIR_NAME_RE must compile")
});

// Intentionally unanchored inline scanner: consumes inline code spans (including
// unclosed trailing backticks) so `](target)` links inside backticks are skipped.
static MARKDOWN_LINK_OR_CODE_RE: LazyLock<Regex> = LazyLock::new(|| {
    #[expect(
        clippy::expect_used,
        reason = "compile-time static regex literal verified by unit tests"
    )]
    Regex::new(r"`[^`]*(?:`|$)|\]\(([^)]*)\)").expect("MARKDOWN_LINK_OR_CODE_RE must compile")
});

// Anchored prefix matcher for external URI schemes (case-insensitive per RFC 3986)
// and in-document fragment links.
pub(super) static EXTERNAL_OR_FRAGMENT_LINK_RE: LazyLock<Regex> = LazyLock::new(|| {
    #[expect(
        clippy::expect_used,
        reason = "compile-time static regex literal verified by unit tests"
    )]
    Regex::new(r"^(?i:https?://|mailto:|file://)|^#")
        .expect("EXTERNAL_OR_FRAGMENT_LINK_RE must compile")
});

/// Verify repository-local `skills/` artifacts:
/// - every skill directory name starts with `symbiote-`,
/// - every `skills/*/SKILL.md` declares valid YAML frontmatter with matching `name`
///   and non-empty `description`,
/// - every skill is listed in `skills/README.md` when present, and
/// - every local relative Markdown link inside `skills/` resolves to an existing file.
pub(crate) fn check_skills_artifacts(repo_root: &Path) -> Result<(), String> {
    let skills_dir = repo_root.join("skills");
    if !skills_dir.is_dir() {
        return Err(format!("missing skills directory `{}`", skills_dir.display()));
    }

    let readme_path = skills_dir.join("README.md");
    let readme_content = if readme_path.is_file() {
        Some(
            fs::read_to_string(&readme_path)
                .map_err(|err| format!("failed to read `{}`: {err}", readme_path.display()))?,
        )
    } else {
        None
    };

    let mut subdirs = Vec::new();
    let entries = fs::read_dir(&skills_dir)
        .map_err(|err| format!("failed to read `{}`: {err}", skills_dir.display()))?;
    for entry in entries {
        let entry = entry.map_err(|err| format!("failed to read skills entry: {err}"))?;
        let path = entry.path();
        if path.is_dir() {
            subdirs.push(path);
        }
    }
    subdirs.sort();

    for subdir in subdirs {
        let dir_name = subdir
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| format!("non-UTF-8 skill directory `{}`", subdir.display()))?;
        if !SKILL_DIR_NAME_RE.is_match(dir_name) {
            return Err(format!(
                "skill directory `{dir_name}` must start with `symbiote-` and use lowercase hyphenated names"
            ));
        }

        let skill_md = subdir.join("SKILL.md");
        if !skill_md.is_file() {
            return Err(format!(
                "skill directory `{dir_name}` is missing `{}`",
                skill_md.display()
            ));
        }
        let content = fs::read_to_string(&skill_md)
            .map_err(|err| format!("failed to read `{}`: {err}", skill_md.display()))?;
        let frontmatter = parse_skill_frontmatter(&content)
            .map_err(|err| format!("invalid frontmatter in `{}`: {err}", skill_md.display()))?;
        if frontmatter.name != dir_name {
            return Err(format!(
                "skill frontmatter `name: {}` does not match directory `{dir_name}` in `{}`",
                frontmatter.name,
                skill_md.display(),
            ));
        }
        if let Some(readme) = &readme_content {
            let expected_entry = format!("{dir_name}/SKILL.md");
            if !readme.contains(&expected_entry) {
                return Err(format!(
                    "skill `{dir_name}` (`{expected_entry}`) is missing from `{}`",
                    readme_path.display(),
                ));
            }
        }
    }

    let mut md_files = Vec::new();
    collect_files(&skills_dir, &mut md_files)?;
    md_files.sort();
    for md_file in md_files {
        if md_file.extension().and_then(|e| e.to_str()) != Some("md") {
            continue;
        }
        let content = fs::read_to_string(&md_file)
            .map_err(|err| format!("failed to read `{}`: {err}", md_file.display()))?;
        let base_dir = md_file.parent().ok_or_else(|| {
            format!("markdown file `{}` has no parent directory", md_file.display())
        })?;
        for (line_num, target) in extract_relative_markdown_links(&content) {
            let resolved = base_dir.join(&target);
            if !resolved.exists() {
                return Err(format!(
                    "broken relative link `{target}` in `{}:{line_num}` (resolved `{}`)",
                    md_file.display(),
                    resolved.display(),
                ));
            }
        }
    }

    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct SkillFrontmatter {
    pub(super) name: String,
    pub(super) description: String,
}

pub(super) fn parse_skill_frontmatter(markdown: &str) -> Result<SkillFrontmatter, String> {
    let mut lines = markdown.lines();
    if lines.next().map(str::trim) != Some("---") {
        return Err("missing opening `---` YAML frontmatter delimiter on line 1".to_owned());
    }

    let mut yaml_lines = Vec::new();
    let mut closed = false;
    for line in lines {
        if line.trim() == "---" {
            closed = true;
            break;
        }
        yaml_lines.push(line);
    }
    if !closed {
        return Err("missing closing `---` YAML frontmatter delimiter".to_owned());
    }

    let yaml_src = yaml_lines.join("\n");
    let docs = YamlLoader::load_from_str(&yaml_src)
        .map_err(|err| format!("invalid YAML frontmatter: {err}"))?;
    let [Yaml::Hash(map)] = docs.as_slice() else {
        return Err("YAML frontmatter must be a single top-level mapping".to_owned());
    };

    let name = map
        .get(&Yaml::String("name".to_owned()))
        .and_then(Yaml::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| "missing non-empty `name` field".to_owned())?;
    let description = map
        .get(&Yaml::String("description".to_owned()))
        .and_then(Yaml::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| "missing non-empty `description` field".to_owned())?;

    Ok(SkillFrontmatter { name, description })
}

pub(super) fn extract_relative_markdown_links(markdown: &str) -> Vec<(usize, String)> {
    let mut links = Vec::new();
    let mut active_fence: Option<(u8, usize)> = None;

    for (line_idx, raw_line) in markdown.lines().enumerate() {
        if let Some((fence_byte, fence_len)) = active_fence {
            if is_closing_fence(raw_line, fence_byte, fence_len) {
                active_fence = None;
            }
            continue;
        }
        if let Some(fence) = parse_opening_fence(raw_line) {
            active_fence = Some(fence);
            continue;
        }

        for caps in MARKDOWN_LINK_OR_CODE_RE.captures_iter(raw_line) {
            let Some(raw_target) = caps.get(1).map(|m| m.as_str()) else {
                continue;
            };
            if let Some(local_path) = normalize_relative_link_target(raw_target) {
                links.push((line_idx + 1, local_path));
            }
        }
    }

    links
}

fn normalize_relative_link_target(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let without_title = if let Some(inner) = trimmed.strip_prefix('<') {
        inner.split('>').next().unwrap_or("")
    } else {
        trimmed.split_whitespace().next().unwrap_or("")
    };
    if without_title.is_empty() || EXTERNAL_OR_FRAGMENT_LINK_RE.is_match(without_title) {
        return None;
    }
    let path_only =
        without_title.split('#').next().unwrap_or("").split('?').next().unwrap_or("").trim();
    if path_only.is_empty() { None } else { Some(path_only.to_owned()) }
}
