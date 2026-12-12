//! Mechanical SDLC ratchet checks invoked by `cargo xtask verify`.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use crate::collect_files;

/// Polysemous English or external-protocol terms that appear in `spec/GLOSSARY.md`
/// `Forbidden Synonyms` but legitimately occur in canonical glossary definitions,
/// English verbs, or external HTTP/CLI boundaries without replacing a domain term.
const CONTEXT_SENSITIVE_SYNONYMS: &[&str] = &[
    "action",
    "committed",
    "dag",
    "entry",
    "item",
    "message",
    "prompt",
    "record",
    "request",
    "run",
    "slot",
    "status",
    "step",
    "stored",
    "version",
];

/// Forbidden personal filesystem prefixes constructed via `concat!` so this
/// detector file itself stays free of literal personal-path substrings.
const FORBIDDEN_PERSONAL_PATH_PREFIXES: &[&str] =
    &[concat!("/", "Users", "/"), concat!("/", "home", "/")];

/// Run all mechanical SDLC ratchet checks against `repo_root`.
pub(crate) fn run_all(repo_root: &Path) -> Result<(), String> {
    check_glossary_forbidden_synonyms(repo_root)?;
    check_no_personal_paths(repo_root)?;
    Ok(())
}

/// Enforce the `Forbidden Synonyms` column from `spec/GLOSSARY.md` across
/// `spec/features/*.feature` and Rust doc comments (`///`, `//!`) in `crates/` and `apps/`.
pub(crate) fn check_glossary_forbidden_synonyms(repo_root: &Path) -> Result<(), String> {
    let glossary_path = repo_root.join("spec/GLOSSARY.md");
    let glossary_md = fs::read_to_string(&glossary_path)
        .map_err(|err| format!("failed to read `{}`: {err}", glossary_path.display()))?;
    let synonyms = parse_glossary_forbidden_synonyms(&glossary_md);
    if synonyms.is_empty() {
        return Err(format!("no forbidden synonyms parsed from `{}`", glossary_path.display()));
    }

    let mut feature_files = Vec::new();
    collect_files(&repo_root.join("spec/features"), &mut feature_files)?;
    feature_files.sort();
    for file in feature_files {
        if file.extension().and_then(|e| e.to_str()) != Some("feature") {
            continue;
        }
        let content = fs::read_to_string(&file)
            .map_err(|err| format!("failed to read `{}`: {err}", file.display()))?;
        for (line_idx, line) in content.lines().enumerate() {
            if let Some((synonym, canonical)) = find_glossary_synonym_in_line(line, &synonyms) {
                return Err(format!(
                    "glossary forbidden synonym `{synonym}` (use `{canonical}`) found in `{}:{}`",
                    file.display(),
                    line_idx + 1,
                ));
            }
        }
    }

    for root in ["crates", "apps"] {
        let mut rs_files = Vec::new();
        collect_files(&repo_root.join(root), &mut rs_files)?;
        rs_files.sort();
        for file in rs_files {
            if file.extension().and_then(|e| e.to_str()) != Some("rs") {
                continue;
            }
            let content = fs::read_to_string(&file)
                .map_err(|err| format!("failed to read `{}`: {err}", file.display()))?;
            for (line_idx, line) in content.lines().enumerate() {
                let Some(doc_line) = extract_rust_doc_comment_line(line) else {
                    continue;
                };
                if let Some((synonym, canonical)) =
                    find_glossary_synonym_in_line(doc_line, &synonyms)
                {
                    return Err(format!(
                        "glossary forbidden synonym `{synonym}` (use `{canonical}`) found in doc comment `{}:{}`",
                        file.display(),
                        line_idx + 1,
                    ));
                }
            }
        }
    }

    Ok(())
}

/// Parse `(synonym -> canonical_terms)` directly from the `Forbidden Synonyms` column
/// of `spec/GLOSSARY.md`.
fn parse_glossary_forbidden_synonyms(glossary_md: &str) -> BTreeMap<String, Vec<String>> {
    let mut map: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for line in glossary_md.lines() {
        let trimmed = line.trim();
        if !trimmed.starts_with('|') {
            continue;
        }
        let cells: Vec<&str> = trimmed.trim_matches('|').split('|').map(str::trim).collect();
        if cells.len() < 4 {
            continue;
        }
        if cells[0].eq_ignore_ascii_case("Term")
            || cells[0].chars().all(|ch| ch == '-' || ch == ':' || ch.is_ascii_whitespace())
        {
            continue;
        }
        let canonical = cells[0].trim_matches('`').trim();
        if canonical.is_empty() {
            continue;
        }
        for synonym in extract_backtick_tokens(cells[3]) {
            let lowered = synonym.to_ascii_lowercase();
            if lowered.is_empty() {
                continue;
            }
            let entry = map.entry(lowered).or_default();
            if !entry.iter().any(|existing| existing == canonical) {
                entry.push(canonical.to_owned());
            }
        }
    }
    map
}

fn extract_backtick_tokens(cell: &str) -> Vec<&str> {
    let mut tokens = Vec::new();
    let mut rest = cell;
    while let Some(start) = rest.find('`') {
        let after_start = &rest[start + 1..];
        let Some(end) = after_start.find('`') else {
            break;
        };
        let token = after_start[..end].trim();
        if !token.is_empty() {
            tokens.push(token);
        }
        rest = &after_start[end + 1..];
    }
    tokens
}

fn is_context_sensitive_synonym(word: &str) -> bool {
    CONTEXT_SENSITIVE_SYNONYMS.binary_search(&word).is_ok()
}

fn extract_rust_doc_comment_line(line: &str) -> Option<&str> {
    let trimmed = line.trim_start();
    if let Some(rest) = trimmed.strip_prefix("///") {
        if rest.starts_with('/') {
            return None;
        }
        return Some(rest);
    }
    trimmed.strip_prefix("//!")
}

fn find_glossary_synonym_in_line(
    line: &str,
    synonyms: &BTreeMap<String, Vec<String>>,
) -> Option<(String, String)> {
    let lower = line.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    for (synonym, canonical_terms) in synonyms {
        if is_context_sensitive_synonym(synonym) {
            continue;
        }
        let nlen = synonym.len();
        for (idx, _) in lower.match_indices(synonym.as_str()) {
            let prev_ok = idx == 0 || !is_word_or_hyphen_char(bytes[idx - 1]);
            let next_idx = idx + nlen;
            let next_ok = next_idx == bytes.len() || !is_word_or_hyphen_char(bytes[next_idx]);
            if !prev_ok || !next_ok {
                continue;
            }
            let before = &lower[..idx];
            let after = &lower[next_idx..];
            if before.ends_with("::") || before.ends_with('.') || after.starts_with("::") {
                continue;
            }
            return Some((synonym.clone(), canonical_terms.join(" / ")));
        }
    }
    None
}

const fn is_word_or_hyphen_char(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-'
}

/// Reject hardcoded macOS and Linux user-home path prefixes across
/// `crates/`, `apps/`, `spec/`, and `xtask/src/` to keep repository artifacts OSS-safe.
pub(crate) fn check_no_personal_paths(repo_root: &Path) -> Result<(), String> {
    for root in ["crates", "apps", "spec", "xtask/src"] {
        let mut files = Vec::new();
        collect_files(&repo_root.join(root), &mut files)?;
        files.sort();
        for file in files {
            let content = fs::read_to_string(&file)
                .map_err(|err| format!("failed to read `{}`: {err}", file.display()))?;
            for (line_idx, line) in content.lines().enumerate() {
                if let Some(prefix) = find_personal_path_in_line(line) {
                    return Err(format!(
                        "hardcoded personal path prefix `{prefix}` found in `{}:{}`",
                        file.display(),
                        line_idx + 1,
                    ));
                }
            }
        }
    }
    Ok(())
}

fn find_personal_path_in_line(line: &str) -> Option<&'static str> {
    FORBIDDEN_PERSONAL_PATH_PREFIXES.iter().copied().find(|prefix| line.contains(prefix))
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::{
        CONTEXT_SENSITIVE_SYNONYMS, check_glossary_forbidden_synonyms, check_no_personal_paths,
        extract_rust_doc_comment_line, find_glossary_synonym_in_line, find_personal_path_in_line,
        parse_glossary_forbidden_synonyms,
    };

    static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(label: &str) -> Result<Self, String> {
            let id = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir()
                .join(format!("symbiote-xtask-{label}-{}-{id}", std::process::id()));
            fs::create_dir_all(&path)
                .map_err(|err| format!("failed to create temp dir `{}`: {err}", path.display()))?;
            Ok(Self { path })
        }

        fn write(&self, rel: &str, content: &str) -> Result<(), String> {
            let target = self.path.join(rel);
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent).map_err(|err| {
                    format!("failed to create parent `{}`: {err}", parent.display())
                })?;
            }
            fs::write(&target, content)
                .map_err(|err| format!("failed to write `{}`: {err}", target.display()))
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            drop(fs::remove_dir_all(&self.path));
        }
    }

    #[test]
    fn context_sensitive_list_is_sorted_for_binary_search() {
        for pair in CONTEXT_SENSITIVE_SYNONYMS.windows(2) {
            assert!(pair[0] < pair[1], "unsorted entry: `{}` >= `{}`", pair[0], pair[1]);
        }
    }

    #[test]
    fn parses_forbidden_synonyms_from_glossary_markdown() {
        let md = "\
| Term | Role | Definition (Strict STE) | Forbidden Synonyms |
| --- | --- | --- | --- |
| `EventLog` | Noun | Append-only history. | `ledger`, `journal`, `audit_trail` |
| `Token` | Noun | Colored mark. | `message`, `envelope` |
| `Proposal` | Noun | Input claim. | `request`, `envelope` |
";
        let map = parse_glossary_forbidden_synonyms(md);
        assert_eq!(map.get("ledger").map(Vec::as_slice), Some(&["EventLog".to_owned()][..]));
        assert_eq!(map.get("audit_trail").map(Vec::as_slice), Some(&["EventLog".to_owned()][..]));
        assert_eq!(
            map.get("envelope").map(Vec::as_slice),
            Some(&["Token".to_owned(), "Proposal".to_owned()][..])
        );
    }

    #[test]
    fn glossary_synonym_matching_catches_unambiguous_leaks_and_skips_valid_identifiers() {
        let md = "\
| Term | Role | Definition | Forbidden Synonyms |
| --- | --- | --- | --- |
| `EventLog` | Noun | History. | `ledger`, `journal`, `audit_trail` |
| `Terminal` | Noun | Endpoint. | `dead_end`, `drop_sink` |
| `Context` | Noun | Items. | `memory`, `bag` |
| `SessionDisposition` | Noun | Output. | `sched_result`, `status` |
| `Fact` | Noun | Event. | `entry`, `record` |
| `PetriNet` | Noun | Net. | `graph`, `dag` |
";
        let synonyms = parse_glossary_forbidden_synonyms(md);

        assert_eq!(
            find_glossary_synonym_in_line("Append facts to the ledger.", &synonyms),
            Some(("ledger".to_owned(), "EventLog".to_owned()))
        );
        assert_eq!(
            find_glossary_synonym_in_line("Record in `audit_trail` store.", &synonyms),
            Some(("audit_trail".to_owned(), "EventLog".to_owned()))
        );
        assert_eq!(
            find_glossary_synonym_in_line("Route to a dead_end place.", &synonyms),
            Some(("dead_end".to_owned(), "Terminal".to_owned()))
        );
        assert_eq!(
            find_glossary_synonym_in_line("Keep Context in memory.", &synonyms),
            Some(("memory".to_owned(), "Context".to_owned()))
        );
        assert_eq!(
            find_glossary_synonym_in_line("Return sched_result value.", &synonyms),
            Some(("sched_result".to_owned(), "SessionDisposition".to_owned()))
        );
        assert_eq!(
            find_glossary_synonym_in_line("Write to the LEDGER store.", &synonyms),
            Some(("ledger".to_owned(), "EventLog".to_owned()))
        );

        // Zero false positives on valid Rust identifiers, hyphenated compounds, and qualified paths.
        assert_eq!(
            find_glossary_synonym_in_line("Check ArtifactStatus and CausalRecord.", &synonyms),
            None
        );
        assert_eq!(
            find_glossary_synonym_in_line("Pure in-memory PatternCatalog.", &synonyms),
            None
        );
        assert_eq!(
            find_glossary_synonym_in_line("Use dag-chart and WorkflowGraph.", &synonyms),
            None
        );
        assert_eq!(find_glossary_synonym_in_line("See crate::ledger::Helper.", &synonyms), None);
    }

    #[test]
    fn extracts_only_triple_slash_and_inner_doc_comments() {
        assert_eq!(extract_rust_doc_comment_line("/// Hello"), Some(" Hello"));
        assert_eq!(extract_rust_doc_comment_line("  //! Module doc"), Some(" Module doc"));
        assert_eq!(extract_rust_doc_comment_line("//// Not a doc comment"), None);
        assert_eq!(extract_rust_doc_comment_line("// Regular comment"), None);
        assert_eq!(extract_rust_doc_comment_line("let ledger = 1;"), None);
    }

    #[test]
    fn glossary_check_rejects_feature_and_docstring_leaks() -> Result<(), String> {
        let dir = TempDir::new("glossary")?;
        dir.write(
            "spec/GLOSSARY.md",
            "| Term | Role | Def | Forbidden Synonyms |\n| --- | --- | --- | --- |\n| `EventLog` | Noun | History. | `ledger` |\n",
        )?;
        dir.write("spec/features/clean.feature", "Feature: EventLog\n  Scenario: Admit\n")?;
        dir.write("crates/demo/src/lib.rs", "/// Clean EventLog doc.\npub struct Demo;\n")?;
        assert_eq!(check_glossary_forbidden_synonyms(&dir.path), Ok(()));

        dir.write("crates/demo/src/lib.rs", "/// Writes to the ledger.\npub struct Demo;\n")?;
        assert!(check_glossary_forbidden_synonyms(&dir.path).is_err());

        dir.write("crates/demo/src/lib.rs", "//! Module ledger docs.\npub struct Demo;\n")?;
        assert!(check_glossary_forbidden_synonyms(&dir.path).is_err());

        dir.write("crates/demo/src/lib.rs", "/// Clean EventLog doc.\npub struct Demo;\n")?;
        dir.write("spec/features/leak.feature", "Feature: Bad\n  Given a ledger\n")?;
        assert!(check_glossary_forbidden_synonyms(&dir.path).is_err());

        dir.write("spec/GLOSSARY.md", "# Empty glossary\n")?;
        assert!(check_glossary_forbidden_synonyms(&dir.path).is_err());

        Ok(())
    }

    #[test]
    fn personal_path_detector_matches_user_home_prefixes_only() {
        let mac_path = concat!("let p = \"", "/", "Users", "/alice/project\";");
        let linux_path = concat!("let p = \"", "/", "home", "/bob/project\";");

        assert_eq!(find_personal_path_in_line(mac_path), Some(concat!("/", "Users", "/")));
        assert_eq!(find_personal_path_in_line(linux_path), Some(concat!("/", "home", "/")));
        assert_eq!(find_personal_path_in_line("let p = \"/usr/local/bin/rti\";"), None);
        assert_eq!(find_personal_path_in_line("let p = \"../relative/path\";"), None);
        assert_eq!(find_personal_path_in_line("export RTI_BIN=\"${RTI_BIN:-rti}\""), None);
    }

    #[test]
    fn personal_path_check_rejects_leaks_across_all_checked_roots() -> Result<(), String> {
        let dir = TempDir::new("personal-paths")?;
        dir.write("crates/demo/src/lib.rs", "pub const BIN: &str = \"rti\";\n")?;
        dir.write("apps/cli/src/main.rs", "fn main() {}\n")?;
        dir.write("spec/features/demo.feature", "Feature: Demo\n")?;
        dir.write("xtask/src/main.rs", "fn main() {}\n")?;
        assert_eq!(check_no_personal_paths(&dir.path), Ok(()));

        let mac_leak = concat!("const P: &str = \"", "/", "Users", "/alice/bin\";\n");
        let linux_leak = concat!("const P: &str = \"", "/", "home", "/bob/bin\";\n");

        for (rel, payload) in [
            ("crates/demo/src/lib.rs", mac_leak),
            ("apps/cli/src/main.rs", linux_leak),
            ("spec/features/demo.feature", mac_leak),
            ("xtask/src/main.rs", linux_leak),
        ] {
            let clean = TempDir::new("personal-path-case")?;
            clean.write(rel, payload)?;
            assert!(
                check_no_personal_paths(&clean.path).is_err(),
                "expected personal-path error for `{rel}`"
            );
        }

        Ok(())
    }
}
