//! Repository-local `skills/` artifact validation (naming, frontmatter,
//! `skills/README.md` index parity, and relative Markdown links).

use std::fs;
use std::path::Path;

use crate::collect_files;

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
        if !dir_name.starts_with("symbiote-")
            || !dir_name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        {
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

    let mut name: Option<String> = None;
    let mut description: Option<String> = None;
    let mut i = 0;
    while i < yaml_lines.len() {
        let line = yaml_lines[i];
        if line.starts_with(' ') || line.starts_with('\t') || line.trim().is_empty() {
            i += 1;
            continue;
        }
        if let Some((raw_key, raw_val)) = line.split_once(':') {
            let key = raw_key.trim();
            let val = raw_val.trim();
            let parsed_val = if matches!(val, ">" | ">-" | ">+" | "|" | "|-" | "|+") {
                let mut block = Vec::new();
                i += 1;
                while i < yaml_lines.len() {
                    let next = yaml_lines[i];
                    if next.starts_with(' ') || next.starts_with('\t') {
                        let trimmed = next.trim();
                        if !trimmed.is_empty() {
                            block.push(trimmed);
                        }
                        i += 1;
                    } else if next.trim().is_empty() {
                        i += 1;
                    } else {
                        break;
                    }
                }
                block.join(" ")
            } else {
                i += 1;
                val.trim_matches('"').trim_matches('\'').trim().to_owned()
            };

            match key {
                "name" if !parsed_val.is_empty() => name = Some(parsed_val),
                "description" if !parsed_val.is_empty() => description = Some(parsed_val),
                _ => {}
            }
            continue;
        }
        i += 1;
    }

    let name = name.ok_or_else(|| "missing non-empty `name` field".to_owned())?;
    let description =
        description.ok_or_else(|| "missing non-empty `description` field".to_owned())?;
    Ok(SkillFrontmatter { name, description })
}

pub(super) fn extract_relative_markdown_links(markdown: &str) -> Vec<(usize, String)> {
    let mut links = Vec::new();
    let mut in_fence = false;

    for (line_idx, raw_line) in markdown.lines().enumerate() {
        let trimmed = raw_line.trim_start();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }

        let bytes = raw_line.as_bytes();
        let mut i = 0;
        let mut in_inline_code = false;
        while i < bytes.len() {
            if bytes[i] == b'`' {
                in_inline_code = !in_inline_code;
                i += 1;
                continue;
            }
            if !in_inline_code
                && bytes[i] == b']'
                && i + 1 < bytes.len()
                && bytes[i + 1] == b'('
                && let Some(close_rel) = raw_line[i + 2..].find(')')
            {
                let raw_target = &raw_line[i + 2..i + 2 + close_rel];
                if let Some(local_path) = normalize_relative_link_target(raw_target) {
                    links.push((line_idx + 1, local_path));
                }
                i = i + 2 + close_rel + 1;
                continue;
            }
            i += 1;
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
    if without_title.is_empty()
        || without_title.starts_with('#')
        || without_title.starts_with("http://")
        || without_title.starts_with("https://")
        || without_title.starts_with("mailto:")
        || without_title.starts_with("file://")
    {
        return None;
    }
    let path_only =
        without_title.split('#').next().unwrap_or("").split('?').next().unwrap_or("").trim();
    if path_only.is_empty() { None } else { Some(path_only.to_owned()) }
}
