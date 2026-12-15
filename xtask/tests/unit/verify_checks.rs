use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use super::{
    CONTEXT_SENSITIVE_SYNONYMS, GlossaryScope, check_gherkin_no_implementation_leakage,
    check_gherkin_scenario_tag_parity, check_glossary_forbidden_synonyms,
    check_no_load_snapshot_unwrap_or_default, check_no_oracle_fingerprint_sort,
    check_no_oracle_fingerprint_sort_in_source, check_no_personal_paths, check_skills_artifacts,
    check_tests_before_proptests, check_tests_before_proptests_in_source,
    check_verin_crates_enable_verus_with_allowlist, check_verus_feature_forwarding,
    extract_gherkin_step_text, extract_relative_markdown_links, extract_rust_doc_comment_line,
    extract_scenario_tags, find_gherkin_implementation_leakage_in_step,
    find_glossary_synonym_in_line, find_load_snapshot_unwrap_or_default,
    find_personal_path_in_line, parse_crate_verus_manifest, parse_glossary_forbidden_synonyms,
    parse_skill_frontmatter,
};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);
const MAX_TEMP_DIR_ATTEMPTS: usize = 64;

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Result<Self, String> {
        Self::create_in(&std::env::temp_dir(), label, &TEMP_COUNTER, MAX_TEMP_DIR_ATTEMPTS)
    }

    fn create_in(
        base: &Path,
        label: &str,
        counter: &AtomicU64,
        max_attempts: usize,
    ) -> Result<Self, String> {
        let pid = std::process::id();
        for _ in 0..max_attempts {
            let id = counter.fetch_add(1, Ordering::Relaxed);
            let path = base.join(format!("symbiote-xtask-{label}-{pid}-{id}"));
            match fs::create_dir(&path) {
                Ok(()) => return Ok(Self { path }),
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                Err(err) => {
                    return Err(format!("failed to create temp dir `{}`: {err}", path.display()));
                }
            }
        }
        Err(format!(
            "failed to create exclusive temp dir under `{}` after {max_attempts} attempts",
            base.display()
        ))
    }

    fn write(&self, rel: &str, content: &str) -> Result<(), String> {
        let target = self.path.join(rel);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)
                .map_err(|err| format!("failed to create parent `{}`: {err}", parent.display()))?;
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
fn parses_forbidden_synonyms_from_glossary_markdown() -> Result<(), String> {
    let md = "\
| Term | Role | Scope | Definition (Strict STE) | Forbidden Synonyms |
| --- | --- | --- | --- | --- |
| `EventLog` | Noun | `core` | Append-only history. | `ledger`, `journal`, `audit_trail` |
| `Token` | Noun | `core` | Colored mark. | `message`, `envelope` |
| `Proposal` | Noun | `core` | Input claim. | `request`, `envelope` |
| `ChildEnvPolicy` | Noun | `adapter-cli` | Env policy. | `env_whitelist` |
";
    let scoped = parse_glossary_forbidden_synonyms(md)?;
    let core = scoped.get(&GlossaryScope::Core).ok_or("missing core scope")?;
    assert_eq!(core.get("ledger").map(Vec::as_slice), Some(&["EventLog".to_owned()][..]));
    assert_eq!(core.get("audit_trail").map(Vec::as_slice), Some(&["EventLog".to_owned()][..]));
    assert_eq!(
        core.get("envelope").map(Vec::as_slice),
        Some(&["Token".to_owned(), "Proposal".to_owned()][..])
    );
    let adapter_cli = scoped.get(&GlossaryScope::AdapterCli).ok_or("missing adapter-cli scope")?;
    assert_eq!(
        adapter_cli.get("env_whitelist").map(Vec::as_slice),
        Some(&["ChildEnvPolicy".to_owned()][..])
    );
    Ok(())
}

#[test]
fn parse_glossary_rejects_missing_scope_unknown_scope_and_duplicate_terms() {
    let missing_scope = "\
| Term | Role | Definition | Forbidden Synonyms |
| --- | --- | --- | --- |
| `EventLog` | Noun | History. | `ledger` |
";
    assert!(parse_glossary_forbidden_synonyms(missing_scope).is_err());

    let bad_scope = "\
| Term | Role | Scope | Definition | Forbidden Synonyms |
| --- | --- | --- | --- | --- |
| `EventLog` | Noun | `unknown` | History. | `ledger` |
";
    assert!(parse_glossary_forbidden_synonyms(bad_scope).is_err());

    let dup_term = "\
| Term | Role | Scope | Definition | Forbidden Synonyms |
| --- | --- | --- | --- | --- |
| `EventLog` | Noun | `core` | History. | `ledger` |
| `EventLog` | Noun | `runtime` | Duplicate. | `journal` |
";
    assert!(parse_glossary_forbidden_synonyms(dup_term).is_err());
}

#[test]
fn glossary_synonym_matching_catches_unambiguous_leaks_and_skips_valid_identifiers()
-> Result<(), String> {
    let md = "\
| Term | Role | Scope | Definition | Forbidden Synonyms |
| --- | --- | --- | --- | --- |
| `EventLog` | Noun | `core` | History. | `ledger`, `journal`, `audit_trail` |
| `Terminal` | Noun | `core` | Endpoint. | `dead_end`, `drop_sink` |
| `Context` | Noun | `core` | Items. | `prompt`, `memory`, `bag` |
| `SessionDisposition` | Noun | `core` | Output. | `sched_result`, `status` |
| `Fact` | Noun | `core` | Event. | `entry`, `record` |
| `PetriNet` | Noun | `core` | Net. | `graph`, `dag` |
";
    let scoped = parse_glossary_forbidden_synonyms(md)?;
    let synonyms = scoped.get(&GlossaryScope::Core).ok_or("missing core scope")?;

    assert_eq!(
        find_glossary_synonym_in_line("Append facts to the ledger.", synonyms),
        Some(("ledger".to_owned(), "EventLog".to_owned()))
    );
    assert_eq!(
        find_glossary_synonym_in_line("Record in `audit_trail` store.", synonyms),
        Some(("audit_trail".to_owned(), "EventLog".to_owned()))
    );
    assert_eq!(
        find_glossary_synonym_in_line("Route to a dead_end place.", synonyms),
        Some(("dead_end".to_owned(), "Terminal".to_owned()))
    );
    assert_eq!(
        find_glossary_synonym_in_line("Keep Context in memory.", synonyms),
        Some(("memory".to_owned(), "Context".to_owned()))
    );
    assert_eq!(
        find_glossary_synonym_in_line("Render the prompt text.", synonyms),
        Some(("prompt".to_owned(), "Context".to_owned()))
    );
    assert_eq!(
        find_glossary_synonym_in_line("Build an acyclic DAG.", synonyms),
        Some(("dag".to_owned(), "PetriNet".to_owned()))
    );
    assert_eq!(
        find_glossary_synonym_in_line("Return sched_result value.", synonyms),
        Some(("sched_result".to_owned(), "SessionDisposition".to_owned()))
    );
    assert_eq!(
        find_glossary_synonym_in_line("Write to the LEDGER store.", synonyms),
        Some(("ledger".to_owned(), "EventLog".to_owned()))
    );

    // Zero false positives on valid Rust identifiers, hyphenated compounds, and qualified paths.
    assert_eq!(
        find_glossary_synonym_in_line("Check ArtifactStatus and CausalRecord.", synonyms),
        None
    );
    assert_eq!(find_glossary_synonym_in_line("Pure in-memory PatternCatalog.", synonyms), None);
    assert_eq!(find_glossary_synonym_in_line("Use dag-chart and WorkflowGraph.", synonyms), None);
    assert_eq!(find_glossary_synonym_in_line("See crate::ledger::Helper.", synonyms), None);
    Ok(())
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
            "| Term | Role | Scope | Def | Forbidden Synonyms |\n| --- | --- | --- | --- | --- |\n| `EventLog` | Noun | `core` | History. | `ledger` |\n",
        )?;
    dir.write("spec/features/event-log.feature", "Feature: EventLog\n  Scenario: Admit\n")?;
    dir.write(
        "crates/symbiote-event-log/src/lib.rs",
        "/// Clean EventLog doc.\npub struct Demo;\n",
    )?;
    assert_eq!(check_glossary_forbidden_synonyms(&dir.path), Ok(()));

    dir.write(
        "crates/symbiote-event-log/src/lib.rs",
        "/// Writes to the ledger.\npub struct Demo;\n",
    )?;
    assert!(check_glossary_forbidden_synonyms(&dir.path).is_err());

    dir.write(
        "crates/symbiote-event-log/src/lib.rs",
        "//! Module ledger docs.\npub struct Demo;\n",
    )?;
    assert!(check_glossary_forbidden_synonyms(&dir.path).is_err());

    dir.write(
        "crates/symbiote-event-log/src/lib.rs",
        "/// Clean EventLog doc.\npub struct Demo;\n",
    )?;
    dir.write("spec/features/event-log.feature", "Feature: Bad\n  Given a ledger\n")?;
    assert!(check_glossary_forbidden_synonyms(&dir.path).is_err());

    dir.write("spec/GLOSSARY.md", "# Empty glossary\n")?;
    assert!(check_glossary_forbidden_synonyms(&dir.path).is_err());

    Ok(())
}

#[test]
fn glossary_scope_rejects_dag_in_petri_and_accepts_dag_in_plan() -> Result<(), String> {
    let dir = TempDir::new("glossary-scoped")?;
    dir.write(
        "spec/GLOSSARY.md",
        "\
| Term | Role | Scope | Def | Forbidden Synonyms |
| --- | --- | --- | --- | --- |
| `PetriNet` | Noun | `core` | Net. | `dag` |
| `Context` | Noun | `core` | Context. | `prompt` |
| `Pattern` | Noun | `atlas` | Pattern. | `template` |
| `PlanTask` | Noun | `plan` | Task. | `plan_item` |
| `ChildEnvPolicy` | Noun | `adapter-cli` | Env policy. | `env_whitelist` |
| `Runtime` | Noun | `runtime` | Runtime. | `engine` |
",
    )?;
    // `dag` is allowed in `symbiote-plan` and `plan.feature`; `prompt` is allowed in `adapter-cli`.
    dir.write("spec/features/plan.feature", "Feature: TaskGraph\n  Rule: Acyclic DAG\n")?;
    dir.write("crates/symbiote-plan/src/lib.rs", "/// Validates an acyclic DAG.\npub struct G;\n")?;
    dir.write(
        "crates/symbiote-adapter-cli/src/lib.rs",
        "/// Builds a CLI prompt.\npub struct P;\n",
    )?;
    dir.write("crates/symbiote-petri/src/lib.rs", "/// Clean PetriNet doc.\npub struct N;\n")?;
    assert_eq!(check_glossary_forbidden_synonyms(&dir.path), Ok(()));

    // `dag` in `crates/symbiote-petri` doc comments must be rejected.
    dir.write("crates/symbiote-petri/src/lib.rs", "/// Builds a Petri DAG.\npub struct N;\n")?;
    let petri_err = check_glossary_forbidden_synonyms(&dir.path)
        .err()
        .ok_or("expected `dag` rejection in `crates/symbiote-petri`")?;
    assert!(petri_err.contains("`dag`"), "unexpected error: {petri_err}");

    // Restore petri; crate-local `adapter-cli` synonym rejected in adapter-cli, allowed in petri.
    dir.write("crates/symbiote-petri/src/lib.rs", "/// Uses env_whitelist note.\npub struct N;\n")?;
    assert_eq!(check_glossary_forbidden_synonyms(&dir.path), Ok(()));
    dir.write(
        "crates/symbiote-adapter-cli/src/lib.rs",
        "/// Uses env_whitelist.\npub struct P;\n",
    )?;
    assert!(check_glossary_forbidden_synonyms(&dir.path).is_err());

    // Restore adapter-cli; `plan` synonym rejected in `symbiote-plan` and `apps/symbiote`, allowed in `symbiote-atlas`.
    dir.write(
        "crates/symbiote-adapter-cli/src/lib.rs",
        "/// Builds a CLI prompt.\npub struct P;\n",
    )?;
    dir.write(
        "crates/symbiote-atlas/src/lib.rs",
        "/// Mentions plan_item safely.\npub struct A;\n",
    )?;
    assert_eq!(check_glossary_forbidden_synonyms(&dir.path), Ok(()));
    dir.write("apps/symbiote/src/lib.rs", "/// Uses plan_item.\npub struct App;\n")?;
    assert!(check_glossary_forbidden_synonyms(&dir.path).is_err());

    // Restore app; `atlas` synonym rejected in `symbiote-atlas`, allowed in `symbiote-plan`.
    dir.write("apps/symbiote/src/lib.rs", "/// Clean app doc.\npub struct App;\n")?;
    dir.write(
        "crates/symbiote-plan/src/lib.rs",
        "/// Renders a YAML template DAG.\npub struct G;\n",
    )?;
    assert_eq!(check_glossary_forbidden_synonyms(&dir.path), Ok(()));
    dir.write(
        "crates/symbiote-atlas/src/lib.rs",
        "/// Renders a workflow template.\npub struct A;\n",
    )?;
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

#[test]
fn tests_before_proptests_accepts_valid_layouts_and_ignores_literals() {
    let valid_top_level = "\
fn f<'a>(s: &'a str) -> char {
    let _ = \"mod proptests {} mod tests {}\";
    let _ = r#\"mod proptests {} mod tests {}\"#;
    // mod proptests {} mod tests {}
    /* nested /* mod proptests {} */ mod tests {} */
    '{'
}
#[cfg(test)]
mod tests {}
#[cfg(test)]
mod proptests {}
";
    assert_eq!(check_tests_before_proptests_in_source(valid_top_level), Ok(()));

    let sibling_modules = "\
mod alpha {
    mod tests {}
    mod proptests {}
}
mod beta {
    mod tests {}
    mod proptests {}
}
";
    assert_eq!(check_tests_before_proptests_in_source(sibling_modules), Ok(()));

    let nested_different_levels = "\
mod proptests {
    mod tests {}
}
";
    assert_eq!(check_tests_before_proptests_in_source(nested_different_levels), Ok(()));
    assert_eq!(check_tests_before_proptests_in_source("mod tests; mod proptests;"), Ok(()));
    assert_eq!(check_tests_before_proptests_in_source("mod proptests {}"), Ok(()));
}

#[test]
fn tests_before_proptests_rejects_reversed_order_at_same_lexical_level() {
    let reversed_top = "\
#[cfg(test)]
mod proptests {}

#[cfg(test)]
mod tests {}
";
    assert_eq!(check_tests_before_proptests_in_source(reversed_top), Err((2, 5)));

    let reversed_nested = "\
mod inner {
    mod proptests {}
    mod tests {}
}
";
    assert_eq!(check_tests_before_proptests_in_source(reversed_nested), Err((2, 3)));

    let reversed_same_line = "mod proptests {} mod tests {}";
    assert_eq!(check_tests_before_proptests_in_source(reversed_same_line), Err((1, 1)));

    let reversed_external = "mod proptests;\nmod tests;\n";
    assert_eq!(check_tests_before_proptests_in_source(reversed_external), Err((1, 2)));
}

#[test]
fn tests_before_proptests_scans_crates_and_apps_trees() -> Result<(), String> {
    let dir = TempDir::new("mod-order")?;
    dir.write("crates/demo/src/lib.rs", "mod tests {}\nmod proptests {}\n")?;
    dir.write("apps/cli/src/main.rs", "mod tests {}\nmod proptests {}\n")?;
    assert_eq!(check_tests_before_proptests(&dir.path), Ok(()));

    dir.write("apps/cli/src/main.rs", "mod proptests {}\nmod tests {}\n")?;
    assert!(check_tests_before_proptests(&dir.path).is_err());

    Ok(())
}

#[test]
fn parses_single_and_multiline_verus_manifest_features() -> Result<(), String> {
    let toml = r#"
[package]
name = "symbiote-sim"

[package.metadata.verus]
verify = true # enabled

[features]
default = []
verus = [
    "verin/verus",
    # forwarded workspace crates
    "symbiote-petri/verus",
    "petri_alias?/verus",
    "dep:vstd",
]

[dependencies]
symbiote-petri = { path = "../symbiote-petri", default-features = false }
petri_alias = { package = "symbiote-atlas", path = "../symbiote-atlas", optional = true }

[dev-dependencies]
symbiote-kernel = { path = "../symbiote-kernel" }
"#;
    let parsed = parse_crate_verus_manifest(toml, &toml::Table::new())?;
    assert_eq!(parsed.package_name, "symbiote-sim");
    assert!(parsed.verus_verified);
    assert_eq!(
        parsed.verus_candidate_deps,
        vec![
            ("petri_alias".to_owned(), "symbiote-atlas".to_owned(), false),
            ("symbiote-petri".to_owned(), "symbiote-petri".to_owned(), false),
        ]
    );
    assert_eq!(
        parsed.verus_feature_entries,
        Some(vec![
            "verin/verus".to_owned(),
            "symbiote-petri/verus".to_owned(),
            "petri_alias?/verus".to_owned(),
            "dep:vstd".to_owned(),
        ])
    );

    let dotted = r#"
package.name = "symbiote-dotted"
package.metadata.verus.verify = true
features.verus = ["ctx/verus"]
dependencies.ctx.package = "symbiote-context"
[target.'cfg(unix)'.dependencies]
petri = { package = "symbiote-petri", path = "../symbiote-petri" }
"#;
    let parsed_dotted = parse_crate_verus_manifest(dotted, &toml::Table::new())?;
    assert_eq!(parsed_dotted.package_name, "symbiote-dotted");
    assert!(parsed_dotted.verus_verified);
    assert_eq!(
        parsed_dotted.verus_candidate_deps,
        vec![
            ("ctx".to_owned(), "symbiote-context".to_owned(), false),
            ("petri".to_owned(), "symbiote-petri".to_owned(), false),
        ]
    );
    assert!(parse_crate_verus_manifest("[package\nname = \"bad\"\n", &toml::Table::new()).is_err());
    Ok(())
}

#[test]
fn verus_feature_forwarding_enforces_cross_crate_forwarding() -> Result<(), String> {
    let dir = TempDir::new("verus-forwarding")?;
    dir.write("Cargo.toml", "[workspace]\nmembers = [\"crates/*\", \"apps/*\"]\n")?;
    dir.write(
            "crates/symbiote-petri/Cargo.toml",
            "[package]\nname = \"symbiote-petri\"\n[package.metadata.verus]\nverify = true\n[features]\nverus = [\"verin/verus\", \"dep:vstd\"]\n",
        )?;
    dir.write(
            "crates/symbiote-unverified/Cargo.toml",
            "[package]\nname = \"symbiote-unverified\"\n[dependencies]\nsymbiote-petri = { path = \"../symbiote-petri\" }\n",
        )?;
    dir.write(
            "crates/symbiote-atlas/Cargo.toml",
            "[package]\nname = \"symbiote-atlas\"\n[package.metadata.verus]\nverify = true\n[features]\nverus = [\n    \"verin/verus\",\n    \"symbiote-petri/verus\",\n    \"dep:vstd\",\n]\n[dependencies]\nsymbiote-petri = { path = \"../symbiote-petri\" }\nsymbiote-unverified = { path = \"../symbiote-unverified\" }\n[dev-dependencies]\nsymbiote-extra = { path = \"../symbiote-extra\" }\n",
        )?;
    dir.write(
            "crates/symbiote-extra/Cargo.toml",
            "[package]\nname = \"symbiote-extra\"\n[package.metadata.verus]\nverify = true\n[features]\nverus = [\"verin/verus\"]\n",
        )?;
    assert_eq!(check_verus_feature_forwarding(&dir.path), Ok(()));

    // Removing `"symbiote-petri/verus"` from a verified downstream crate must fail.
    dir.write(
            "crates/symbiote-atlas/Cargo.toml",
            "[package]\nname = \"symbiote-atlas\"\n[package.metadata.verus]\nverify = true\n[features]\nverus = [\"verin/verus\", \"dep:vstd\"]\n[dependencies]\nsymbiote-petri = { path = \"../symbiote-petri\" }\n",
        )?;
    assert!(check_verus_feature_forwarding(&dir.path).is_err());

    // Missing `[features] verus` altogether must also fail.
    dir.write(
            "crates/symbiote-atlas/Cargo.toml",
            "[package]\nname = \"symbiote-atlas\"\n[package.metadata.verus]\nverify = true\n[dependencies]\nsymbiote-petri = { path = \"../symbiote-petri\" }\n",
        )?;
    assert!(check_verus_feature_forwarding(&dir.path).is_err());

    // Optional weak forwarding (`?/verus`) and renamed dependencies are accepted when present.
    dir.write(
            "crates/symbiote-atlas/Cargo.toml",
            "[package]\nname = \"symbiote-atlas\"\n[package.metadata.verus]\nverify = true\n[features]\nverus = [\"petri?/verus\"]\n[dependencies]\npetri = { package = \"symbiote-petri\", path = \"../symbiote-petri\", optional = true }\n",
        )?;
    assert_eq!(check_verus_feature_forwarding(&dir.path), Ok(()));

    // Workspace-inherited renamed `symbiote-*` and `verin` dependencies must also forward `/verus`.
    dir.write(
            "Cargo.toml",
            "[workspace]\nmembers = [\"crates/*\", \"apps/*\"]\n[workspace.dependencies]\nverin_ws = { package = \"verin\", version = \"0.0.0\" }\npetri_ws = { package = \"symbiote-petri\", path = \"crates/symbiote-petri\" }\n",
        )?;
    dir.write(
            "crates/symbiote-atlas/Cargo.toml",
            "[package]\nname = \"symbiote-atlas\"\n[package.metadata.verus]\nverify = true\n[features]\nverus = [\"verin_ws/verus\"]\n[dependencies]\nverin_ws = { workspace = true }\npetri_ws = { workspace = true }\n",
        )?;
    assert!(check_verus_feature_forwarding(&dir.path).is_err());

    dir.write(
            "crates/symbiote-atlas/Cargo.toml",
            "[package]\nname = \"symbiote-atlas\"\n[package.metadata.verus]\nverify = true\n[features]\nverus = [\"petri_ws/verus\"]\n[dependencies]\nverin_ws = { workspace = true }\npetri_ws = { workspace = true }\n",
        )?;
    assert!(check_verus_feature_forwarding(&dir.path).is_err());

    dir.write(
            "crates/symbiote-atlas/Cargo.toml",
            "[package]\nname = \"symbiote-atlas\"\n[package.metadata.verus]\nverify = true\n[features]\nverus = [\"verin_ws/verus\", \"petri_ws/verus\"]\n[dependencies]\nverin_ws = { workspace = true }\npetri_ws = { workspace = true }\n",
        )?;
    assert_eq!(check_verus_feature_forwarding(&dir.path), Ok(()));

    Ok(())
}

#[test]
fn verus_feature_forwarding_ignores_differing_directory_basename() -> Result<(), String> {
    let dir = TempDir::new("verus-forwarding-dir-mismatch")?;
    dir.write(
            "Cargo.toml",
            "[workspace]\nmembers = [\"crates/*\"]\n[workspace.dependencies]\nsymbiote-petri = { path = \"crates/symbiote-storage\" }\n",
        )?;
    dir.write(
            "crates/symbiote-storage/Cargo.toml",
            "[package]\nname = \"symbiote-petri\"\n[package.metadata.verus]\nverify = true\n[features]\nverus = [\"verin/verus\"]\n",
        )?;

    // Workspace-inherited dependency whose directory basename differs from package name.
    dir.write(
            "crates/symbiote-atlas/Cargo.toml",
            "[package]\nname = \"symbiote-atlas\"\n[package.metadata.verus]\nverify = true\n[features]\nverus = [\"verin/verus\"]\n[dependencies]\nsymbiote-petri = { workspace = true }\n",
        )?;
    let ws_err = check_verus_feature_forwarding(&dir.path)
        .err()
        .ok_or_else(|| "expected missing forwarding failure for workspace dep".to_owned())?;
    assert!(ws_err.contains("symbiote-petri/verus"), "unexpected error: {ws_err}");

    // Direct path dependency whose directory basename differs from package name.
    dir.write(
            "crates/symbiote-atlas/Cargo.toml",
            "[package]\nname = \"symbiote-atlas\"\n[package.metadata.verus]\nverify = true\n[features]\nverus = [\"verin/verus\"]\n[dependencies]\nsymbiote-petri = { path = \"../symbiote-storage\" }\n",
        )?;
    let path_err = check_verus_feature_forwarding(&dir.path)
        .err()
        .ok_or_else(|| "expected missing forwarding failure for path dep".to_owned())?;
    assert!(path_err.contains("symbiote-petri/verus"), "unexpected error: {path_err}");

    dir.write(
            "crates/symbiote-atlas/Cargo.toml",
            "[package]\nname = \"symbiote-atlas\"\n[package.metadata.verus]\nverify = true\n[features]\nverus = [\"verin/verus\", \"symbiote-petri/verus\"]\n[dependencies]\nsymbiote-petri = { workspace = true }\n",
        )?;
    assert_eq!(check_verus_feature_forwarding(&dir.path), Ok(()));
    Ok(())
}

#[test]
fn verus_feature_forwarding_enforces_full_verin_package_family() -> Result<(), String> {
    let dir = TempDir::new("verus-forwarding-verin-family")?;
    dir.write("Cargo.toml", "[workspace]\nmembers = [\"crates/*\", \"apps/*\"]\n")?;

    for (label, dep_line, expected_feature) in [
        (
            "verin-core without .git suffix",
            "verin-core = { git = \"https://github.com/dkubb/verin\", branch = \"main\" }",
            "verin-core/verus",
        ),
        (
            "verin-macros local path",
            "verin-macros = { path = \"../verin-macros\" }",
            "verin-macros/verus",
        ),
        (
            "renamed verin-macros-impl",
            "vmi = { package = \"verin-macros-impl\", path = \"../verin-macros-impl\" }",
            "vmi/verus",
        ),
        (
            "custom alias from dkubb/verin git url without .git",
            "v_custom = { git = \"https://github.com/dkubb/verin\" }",
            "v_custom/verus",
        ),
    ] {
        dir.write(
                "crates/symbiote-petri/Cargo.toml",
                &format!(
                    "[package]\nname = \"symbiote-petri\"\n[package.metadata.verus]\nverify = true\n[features]\nverus = [\"verin/verus\"]\n[dependencies]\nverin = {{ version = \"0.0.0\" }}\n{dep_line}\n"
                ),
            )?;
        let err = check_verus_feature_forwarding(&dir.path)
            .err()
            .ok_or_else(|| format!("expected forwarding error for `{label}`"))?;
        assert!(
            err.contains(expected_feature),
            "case `{label}` expected `{expected_feature}`, got: {err}"
        );

        dir.write(
                "crates/symbiote-petri/Cargo.toml",
                &format!(
                    "[package]\nname = \"symbiote-petri\"\n[package.metadata.verus]\nverify = true\n[features]\nverus = [\"verin/verus\", \"{expected_feature}\"]\n[dependencies]\nverin = {{ version = \"0.0.0\" }}\n{dep_line}\n"
                ),
            )?;
        assert_eq!(
            check_verus_feature_forwarding(&dir.path),
            Ok(()),
            "case `{label}` should pass once `{expected_feature}` is forwarded"
        );
    }

    Ok(())
}

#[test]
fn workspace_member_discovery_covers_explicit_tools_member_and_path_deps() -> Result<(), String> {
    const REV: &str = "125026ed390ff25d6d20344377719a699ed61cb8";
    let dir = TempDir::new("workspace-member-discovery")?;
    dir.write(
            "Cargo.toml",
            &format!(
                "[workspace]\nmembers = [\"crates/*\", \"tools/example\"]\nexclude = [\"xtask\", \"tools/excluded\"]\n\n[workspace.dependencies]\nverin = {{ git = \"https://github.com/dkubb/verin.git\", rev = \"{REV}\", default-features = false }}\n"
            ),
        )?;
    dir.write(
            "xtask/Cargo.toml",
            &format!(
                "[package]\nname = \"xtask\"\n[dependencies]\nverin = {{ git = \"https://github.com/dkubb/verin.git\", rev = \"{REV}\", default-features = false }}\n"
            ),
        )?;
    dir.write(
        "docs/verification.md",
        &format!("# Verification\n\n- `https://github.com/dkubb/verin.git` rev `{REV}`\n"),
    )?;
    dir.write(
        "docs/verin-feature-requests.md",
        &format!("# Requests\n\n- `https://github.com/dkubb/verin.git` rev `{REV}`\n"),
    )?;
    dir.write("Cargo.lock", &sample_verin_lockfile(REV))?;
    dir.write("xtask/Cargo.lock", &sample_verin_lockfile(REV))?;
    dir.write(
            "crates/symbiote-petri/Cargo.toml",
            "[package]\nname = \"symbiote-petri\"\n[package.metadata.verus]\nverify = true\n[features]\nverus = [\"verin/verus\"]\n[dependencies]\nverin = { workspace = true }\n",
        )?;
    // Excluded crate with bad verin pin must be ignored because `[workspace].exclude` skips it.
    dir.write(
            "tools/excluded/Cargo.toml",
            "[package]\nname = \"excluded-tool\"\n[dependencies]\nverin = { path = \"../local-verin\" }\n",
        )?;

    // Explicit member `tools/example` missing `verin/verus` forwarding must fail forwarding check.
    dir.write(
            "tools/example/Cargo.toml",
            "[package]\nname = \"symbiote-example\"\n[package.metadata.verus]\nverify = true\n[features]\nverus = []\n[dependencies]\nverin = { workspace = true }\n",
        )?;
    let fwd_err = check_verus_feature_forwarding(&dir.path)
        .err()
        .ok_or_else(|| "expected tools/example to fail verus forwarding".to_owned())?;
    assert!(fwd_err.contains("symbiote-example"), "unexpected error: {fwd_err}");

    // Explicit member `tools/example` with inline verin pin must fail pin parity check.
    dir.write(
            "tools/example/Cargo.toml",
            &format!(
                "[package]\nname = \"symbiote-example\"\n[package.metadata.verus]\nverify = true\n[features]\nverus = [\"verin/verus\"]\n[dependencies]\nverin = {{ git = \"https://github.com/dkubb/verin.git\", rev = \"{REV}\", default-features = false }}\n"
            ),
        )?;
    assert_eq!(check_verus_feature_forwarding(&dir.path), Ok(()));
    let pin_err = super::check_verin_pin_parity(&dir.path)
        .err()
        .ok_or_else(|| "expected tools/example to fail verin pin parity".to_owned())?;
    assert!(pin_err.contains("tools/example"), "unexpected error: {pin_err}");

    // Implicit in-tree non-excluded path dependency from `tools/example` is also discovered.
    dir.write(
            "tools/example/Cargo.toml",
            "[package]\nname = \"symbiote-example\"\n[package.metadata.verus]\nverify = true\n[features]\nverus = [\"verin/verus\", \"symbiote-implicit/verus\"]\n[dependencies]\nverin = { workspace = true }\nsymbiote-implicit = { path = \"../implicit-helper\" }\n",
        )?;
    dir.write(
            "tools/implicit-helper/Cargo.toml",
            "[package]\nname = \"symbiote-implicit\"\n[package.metadata.verus]\nverify = true\n[features]\nverus = []\n[dependencies]\nverin = { path = \"../local-verin\" }\n",
        )?;
    let implicit_fwd_err = check_verus_feature_forwarding(&dir.path)
        .err()
        .ok_or_else(|| "expected implicit path dep to fail verus forwarding".to_owned())?;
    assert!(implicit_fwd_err.contains("symbiote-implicit"), "unexpected error: {implicit_fwd_err}");
    let implicit_pin_err = super::check_verin_pin_parity(&dir.path)
        .err()
        .ok_or_else(|| "expected implicit path dep to fail verin pin parity".to_owned())?;
    assert!(implicit_pin_err.contains("implicit-helper"), "unexpected error: {implicit_pin_err}");

    dir.write(
            "tools/implicit-helper/Cargo.toml",
            "[package]\nname = \"symbiote-implicit\"\n[package.metadata.verus]\nverify = true\n[features]\nverus = [\"verin/verus\"]\n[dependencies]\nverin = { workspace = true }\n",
        )?;
    assert_eq!(check_verus_feature_forwarding(&dir.path), Ok(()));
    assert_eq!(super::check_verin_pin_parity(&dir.path), Ok(()));
    Ok(())
}

#[test]
fn load_snapshot_default_detector_catches_single_and_multiline_calls() {
    assert_eq!(
        find_load_snapshot_unwrap_or_default("let s = store.load_snapshot().unwrap_or_default();"),
        Some(1)
    );
    let multiline =
        "let s = coord\n    .store()\n    .load_snapshot()\n    .unwrap_or_default();\n";
    assert_eq!(find_load_snapshot_unwrap_or_default(multiline), Some(3));

    let safe = concat!(
        "// coord.store().load_snapshot().unwrap_or_default();\n",
        "let note = \".load_snapshot().unwrap_or_default()\";\n",
        "let snap = coord.store().load_snapshot()?;\n",
    );
    assert_eq!(find_load_snapshot_unwrap_or_default(safe), None);
}

#[test]
fn load_snapshot_default_check_scans_crates_and_apps() -> Result<(), String> {
    let dir = TempDir::new("load-snapshot")?;
    dir.write("crates/demo/src/lib.rs", "fn ok(s: &S) -> Result<T, E> { s.load_snapshot() }\n")?;
    dir.write("apps/cli/src/main.rs", "fn main() {}\n")?;
    assert_eq!(check_no_load_snapshot_unwrap_or_default(&dir.path), Ok(()));

    dir.write(
        "apps/cli/src/main.rs",
        "fn bad(s: &S) { let _ = s.load_snapshot().unwrap_or_default(); }\n",
    )?;
    assert!(check_no_load_snapshot_unwrap_or_default(&dir.path).is_err());
    Ok(())
}

#[test]
fn oracle_fingerprint_sort_check_rejects_sort_inside_from_view_only() -> Result<(), String> {
    let clean = "\
impl StateFingerprint {
    pub fn from_view(view: &ExecutionView<'_>) -> Self {
        // Never call items.sort() or items.sort_unstable() here.
        let _ = \"items.sort()\";
        Self { items: view.items() }
    }
    pub fn helper(mut xs: Vec<u32>) -> Vec<u32> {
        xs.sort();
        xs
    }
}
";
    assert_eq!(check_no_oracle_fingerprint_sort_in_source(clean), Ok(()));

    for bad_call in [
        "xs.sort();",
        "xs.sort_unstable();",
        "xs.sort_by(|a, b| a.cmp(b));",
        "xs.sort_unstable_by_key(|x| *x);",
    ] {
        let bad = format!(
            "impl StateFingerprint {{\n    pub fn from_view() -> Self {{\n        {bad_call}\n        Self\n    }}\n}}\n"
        );
        assert!(
            check_no_oracle_fingerprint_sort_in_source(&bad).is_err(),
            "expected failure for `{bad_call}`"
        );
    }

    assert!(check_no_oracle_fingerprint_sort_in_source("struct Other;").is_err());

    let dir = TempDir::new("oracle-sort")?;
    dir.write("crates/symbiote-sim/src/oracle.rs", clean)?;
    assert_eq!(check_no_oracle_fingerprint_sort(&dir.path), Ok(()));

    dir.write(
        "crates/symbiote-sim/src/oracle.rs",
        "impl StateFingerprint { pub fn from_view() { xs.sort_unstable(); } }\n",
    )?;
    assert!(check_no_oracle_fingerprint_sort(&dir.path).is_err());
    Ok(())
}

#[test]
fn skills_frontmatter_and_link_extractors_handle_block_scalars_and_code_blocks()
-> Result<(), String> {
    let valid_md = "\
---
name: symbiote-demo
description: >-
  Demo skill for testing
  folded descriptions.
---

See [guide](references/guide.md#section) and [web](https://example.com).
Ignore `[fake](missing.md)`.

```markdown
[fenced](also-missing.md)
```
";
    let fm = parse_skill_frontmatter(valid_md)?;
    assert_eq!(fm.name, "symbiote-demo");
    assert_eq!(fm.description, "Demo skill for testing folded descriptions.");
    assert_eq!(
        extract_relative_markdown_links(valid_md),
        vec![(8, "references/guide.md".to_owned())]
    );

    assert!(parse_skill_frontmatter("# No frontmatter").is_err());
    assert!(parse_skill_frontmatter("---\nname: symbiote-demo\n---\n").is_err());
    assert!(parse_skill_frontmatter("---\ndescription: missing name\n---\n").is_err());
    assert!(parse_skill_frontmatter("---\nname: symbiote-demo\ndescription: ok\n").is_err());
    assert!(parse_skill_frontmatter("---\n---\n").is_err());
    assert!(parse_skill_frontmatter("---\n- not-a-mapping\n---\n").is_err());
    assert!(parse_skill_frontmatter("---\nname: [unclosed\n---\n").is_err());
    assert!(parse_skill_frontmatter("---\nname: 123\ndescription: ok\n---\n").is_err());
    assert!(parse_skill_frontmatter("---\nname: \"   \"\ndescription: ok\n---\n").is_err());

    let quoted_and_literal = "\
---
name: \"symbiote-quoted\"
description: |
  Line one
  Line two
---

See [first](a.md?raw=1 \"title\") and [second](<b.md#frag>) and [mail](mailto:a@b.c) and [file](file:///tmp/x) and [hash](#top).
Ignore unclosed `[still-code](ignored.md)
";
    let fm_quoted = parse_skill_frontmatter(quoted_and_literal)?;
    assert_eq!(fm_quoted.name, "symbiote-quoted");
    assert_eq!(fm_quoted.description, "Line one\nLine two");
    assert_eq!(
        extract_relative_markdown_links(quoted_and_literal),
        vec![(8, "a.md".to_owned()), (8, "b.md".to_owned())]
    );
    Ok(())
}

#[test]
fn skills_artifact_check_enforces_naming_frontmatter_readme_and_links() -> Result<(), String> {
    let dir = TempDir::new("skills-ok")?;
    dir.write("skills/README.md", "| `symbiote-demo` | [entry](symbiote-demo/SKILL.md) |\n")?;
    dir.write(
        "skills/symbiote-demo/SKILL.md",
        "---\nname: symbiote-demo\ndescription: Demo skill.\n---\nSee [ref](references/a.md).\n",
    )?;
    dir.write("skills/symbiote-demo/references/a.md", "# A\n")?;
    assert_eq!(check_skills_artifacts(&dir.path), Ok(()));

    // Broken relative link must fail.
    dir.write("skills/symbiote-demo/references/a.md", "Broken [missing](does-not-exist.md).\n")?;
    assert!(check_skills_artifacts(&dir.path).is_err());

    // Restore valid link, break frontmatter name parity.
    dir.write("skills/symbiote-demo/references/a.md", "# A\n")?;
    dir.write(
        "skills/symbiote-demo/SKILL.md",
        "---\nname: symbiote-other\ndescription: Demo skill.\n---\n",
    )?;
    assert!(check_skills_artifacts(&dir.path).is_err());

    // Directory without `symbiote-` prefix must fail.
    let bad_prefix = TempDir::new("skills-prefix")?;
    bad_prefix.write(
        "skills/custom-skill/SKILL.md",
        "---\nname: custom-skill\ndescription: Bad prefix.\n---\n",
    )?;
    assert!(check_skills_artifacts(&bad_prefix.path).is_err());

    // Skill omitted from `skills/README.md` must fail.
    let missing_readme_ref = TempDir::new("skills-readme")?;
    missing_readme_ref.write("skills/README.md", "# Skills\n")?;
    missing_readme_ref.write(
        "skills/symbiote-demo/SKILL.md",
        "---\nname: symbiote-demo\ndescription: Demo.\n---\n",
    )?;
    assert!(check_skills_artifacts(&missing_readme_ref.path).is_err());

    Ok(())
}

#[test]
fn verin_verus_ratchet_enforces_metadata_and_rejects_stale_allowlist() -> Result<(), String> {
    let dir = TempDir::new("verin-verus-ratchet")?;

    // Verified crate using `#[verin::domain]` passes.
    dir.write(
            "crates/symbiote-ok/Cargo.toml",
            "[package]\nname = \"symbiote-ok\"\nversion = \"0.0.0\"\n\n[package.metadata.verus]\nverify = true\n",
        )?;
    dir.write("crates/symbiote-ok/src/lib.rs", "#[verin::domain(1..=10)]\npub struct N(u8);\n")?;

    // Plain crate whose only mention is in a doc comment passes.
    dir.write(
        "crates/symbiote-plain/Cargo.toml",
        "[package]\nname = \"symbiote-plain\"\nversion = \"0.0.0\"\n",
    )?;
    dir.write(
        "crates/symbiote-plain/src/lib.rs",
        "/// Mentions #[verin::domain(1..=10)] in docs only.\npub struct Plain;\n",
    )?;
    assert_eq!(check_verin_crates_enable_verus_with_allowlist(&dir.path, &[]), Ok(()));

    // Unverified crate using `#[verin::model]` fails unless allowlisted.
    dir.write(
        "crates/symbiote-debt/Cargo.toml",
        "[package]\nname = \"symbiote-debt\"\nversion = \"0.0.0\"\n",
    )?;
    dir.write("crates/symbiote-debt/src/lib.rs", "#[verin::model]\npub struct M { x: u8 }\n")?;
    assert!(check_verin_crates_enable_verus_with_allowlist(&dir.path, &[]).is_err());
    assert_eq!(
        check_verin_crates_enable_verus_with_allowlist(&dir.path, &["crates/symbiote-debt"]),
        Ok(())
    );

    // Enabling Verus on an allowlisted crate must fail until the stale entry is removed.
    dir.write(
            "crates/symbiote-debt/Cargo.toml",
            "[package]\nname = \"symbiote-debt\"\nversion = \"0.0.0\"\n\n[package.metadata.verus]\nverify = true\n",
        )?;
    assert!(
        check_verin_crates_enable_verus_with_allowlist(&dir.path, &["crates/symbiote-debt"])
            .is_err()
    );
    assert_eq!(check_verin_crates_enable_verus_with_allowlist(&dir.path, &[]), Ok(()));

    // `xtask` defining `#[verin::...]` types must also enable Verus verification.
    dir.write("xtask/Cargo.toml", "[package]\nname = \"xtask\"\nversion = \"0.0.0\"\n")?;
    dir.write("xtask/src/main.rs", "#[verin::closed_set]\nenum Mode { A }\n")?;
    assert!(check_verin_crates_enable_verus_with_allowlist(&dir.path, &[]).is_err());
    dir.write(
        "xtask/Cargo.toml",
        "[package]\nname = \"xtask\"\nversion = \"0.0.0\"\n\n[package.metadata.verus]\nverify = true\n",
    )?;
    assert_eq!(check_verin_crates_enable_verus_with_allowlist(&dir.path, &[]), Ok(()));

    Ok(())
}

#[test]
fn verin_verus_ratchet_handles_all_seven_ast_and_import_controls() -> Result<(), String> {
    let manifest_without_verus =
        "[package]\nname = \"symbiote-audit-example\"\nversion = \"0.0.0\"\n";

    // 1-4: Real Verin declarations MUST fail when `[package.metadata.verus] verify = true` is absent.
    let detected_cases = [
        ("direct", "#[verin::domain(1..=7)]\npub struct Count(u8);\n"),
        ("qualified", "#[::verin::domain(1..=7)]\npub struct Count(u8);\n"),
        ("import", "use verin::domain;\n#[domain(1..=7)]\npub struct Count(u8);\n"),
        ("alias", "use verin::domain as bounded;\n#[bounded(1..=7)]\npub struct Count(u8);\n"),
        ("crate_alias", "use verin as v;\n#[v::domain(1..=7)]\npub struct Count(u8);\n"),
        ("grouped_import", "use ::verin::{self as v, model as m};\n#[m]\npub struct M { x: u8 }\n"),
        ("glob_import", "use verin::*;\n#[closed_set]\npub enum E { A }\n"),
        ("extern_crate_alias", "extern crate verin as v;\n#[v::closed_set]\npub enum E { A }\n"),
        ("cfg_attr", "#[cfg_attr(all(), verin::domain(1..=7))]\npub struct Count(u8);\n"),
        ("prelude_glob", "use verin::prelude::*;\n#[domain(1..=7)]\npub struct Count(u8);\n"),
        ("prelude_qualified", "#[verin::prelude::domain(1..=7)]\npub struct Count(u8);\n"),
        ("prelude_model", "use verin::prelude as vp;\n#[vp::model]\npub struct M { x: u8 }\n"),
        ("raw_ident_attr", "#[verin::r#domain(1..=7)]\npub struct Count(u8);\n"),
        (
            "nested_mod_super_use",
            "use verin::domain as bounded;\nmod inner { use super::bounded; #[bounded(1..=7)] pub struct Count(u8); }\n",
        ),
        (
            "reexported_local_alias",
            "mod exports { pub use verin::domain as bounded; }\nuse exports::bounded;\n#[bounded(1..=7)]\npub struct Count(u8);\n",
        ),
        (
            "reexported_local_qualified_attr",
            "mod exports { pub use verin::domain as bounded; }\n#[exports::bounded(1..=7)]\npub struct Count(u8);\n",
        ),
        (
            "reexported_local_glob",
            "mod exports { pub use verin::domain as bounded; }\nuse exports::*;\n#[bounded(1..=7)]\npub struct Count(u8);\n",
        ),
        (
            "reexported_nested_and_sibling",
            "mod exports { pub mod inner { pub use verin::domain as bounded; } }\nmod consumer { use super::exports::inner::bounded; #[bounded(1..=7)] pub struct Count(u8); }\n",
        ),
    ];

    for (label, src) in detected_cases {
        assert_eq!(
            super::source_uses_verin_macros(src),
            Ok(true),
            "expected `{label}` to be detected as using verin macros"
        );
        let dir = TempDir::new(&format!("verin-ctrl-{label}"))?;
        dir.write("crates/symbiote-audit-example/Cargo.toml", manifest_without_verus)?;
        dir.write("crates/symbiote-audit-example/src/lib.rs", src)?;
        assert!(
            check_verin_crates_enable_verus_with_allowlist(&dir.path, &[]).is_err(),
            "expected `{label}` without verus metadata to fail ratchet"
        );
    }

    // 5-7 (+ raw strings, line comments, unrelated imports, module-scoped aliases):
    // Inert mentions MUST pass.
    let inert_cases = [
        ("block_comment", "/* #[verin::domain(1..=7)] */\npub struct Plain;\n"),
        (
            "nested_block_comment",
            "/* outer /* #[verin::model] */ #[verin::closed_set] */\npub struct Plain;\n",
        ),
        ("string", "pub const EXAMPLE: &str = \"#[verin::domain(1..=7)]\";\npub struct Plain;\n"),
        (
            "raw_string",
            "pub const RAW: &str = r#\"#[::verin::domain(1..=7)]\"#;\npub struct Plain;\n",
        ),
        ("line_comment", "// #[verin::domain(1..=7)]\npub struct Plain;\n"),
        ("plain", "pub struct Plain;\n"),
        ("unrelated_import", "use other::verin::domain;\n#[domain(1..=7)]\npub struct Plain;\n"),
        ("unimported_bare_attr", "#[domain(1..=7)]\npub struct Plain;\n"),
        (
            "submodule_reexport_does_not_leak_to_root",
            "pub mod exports { pub use verin::domain as test; }\n#[test]\nfn plain_test() {}\n",
        ),
    ];

    for (label, src) in inert_cases {
        assert_eq!(
            super::source_uses_verin_macros(src),
            Ok(false),
            "expected `{label}` to NOT false-positive as using verin macros"
        );
        let dir = TempDir::new(&format!("verin-inert-{label}"))?;
        dir.write("crates/symbiote-audit-example/Cargo.toml", manifest_without_verus)?;
        dir.write("crates/symbiote-audit-example/src/lib.rs", src)?;
        assert_eq!(
            check_verin_crates_enable_verus_with_allowlist(&dir.path, &[]),
            Ok(()),
            "expected `{label}` without verus metadata to pass ratchet"
        );
    }

    Ok(())
}

#[test]
fn verin_verus_ratchet_walks_const_and_static_initializers() {
    for (label, src) in [
        ("const_anon_block", "const _: () = { #[verin::domain(1..=7)] pub struct Count(u8); };\n"),
        (
            "static_block",
            "static INIT: () = { use verin::model as m; #[m] pub struct M { x: u8 } };\n",
        ),
        (
            "impl_const_block",
            "struct Host;\nimpl Host { const _: () = { #[verin::closed_set] enum E { A } }; }\n",
        ),
        ("let_block_expr", "fn f() { let _ = { #[verin::domain(1..=7)] struct Local(u8); }; }\n"),
    ] {
        assert_eq!(
            super::source_uses_verin_macros(src),
            Ok(true),
            "expected `{label}` initializer to be detected"
        );
    }
    assert_eq!(
        super::source_uses_verin_macros(
            "const _: () = { const S: &str = \"#[verin::domain(1..=7)]\"; };\n"
        ),
        Ok(false)
    );
}

#[test]
fn verin_verus_ratchet_inspects_macro_rules_and_macro_invocation_bodies() {
    for (label, src) in [
        (
            "macro_rules_domain",
            "macro_rules! mk { ($n:ident) => { #[verin::domain(1..=7)] pub struct $n(u8); }; }\n",
        ),
        (
            "macro_rules_outer_alias",
            "use verin::domain as bounded;\nmacro_rules! mk { ($n:ident) => { #[bounded(1..=7)] pub struct $n(u8); }; }\n",
        ),
        (
            "macro_rules_inner_alias",
            "macro_rules! mk { ($n:ident) => { use verin::model as m; #[m] pub struct $n { x: u8 } }; }\n",
        ),
        (
            "macro_invocation_items",
            "cfg_if! { if #[cfg(all())] { #[verin::closed_set] pub enum E { A } } }\n",
        ),
        (
            "stmt_macro_invocation",
            "fn f() { define_type! { #[verin::domain(1..=7)] struct Local(u8); } }\n",
        ),
    ] {
        assert_eq!(
            super::source_uses_verin_macros(src),
            Ok(true),
            "expected `{label}` macro body to be detected"
        );
    }

    for (label, inert) in [
        ("stringify_macro", "const S: &str = stringify!(#[verin::domain(1..=7)]);\n"),
        ("println_literal", "fn f() { println!(\"#[verin::domain(1..=7)]\"); }\n"),
    ] {
        assert_eq!(
            super::source_uses_verin_macros(inert),
            Ok(false),
            "expected `{label}` to remain inert"
        );
    }
}

#[test]
fn temp_dir_preserves_preexisting_marker_on_collision_and_early_error() -> Result<(), String> {
    let sandbox = TempDir::new("collision-sandbox")?;
    let pid = std::process::id();
    let colliding = sandbox.path.join(format!("symbiote-xtask-audit-{pid}-0"));
    let marker = colliding.join("owner");
    fs::create_dir(&colliding).map_err(|err| err.to_string())?;
    fs::write(&marker, b"previous owner").map_err(|err| err.to_string())?;

    // 1. Early-error startup (exhausted retry budget): Drop is never armed.
    assert!(TempDir::create_in(&sandbox.path, "audit", &AtomicU64::new(0), 1).is_err());
    assert_eq!(fs::read_to_string(&marker).ok().as_deref(), Some("previous owner"));

    // 2. Normal completion: retries past colliding candidate, cleans only owned dir.
    let owned = TempDir::create_in(&sandbox.path, "audit", &AtomicU64::new(0), 4)?;
    let owned_path = owned.path.clone();
    assert_ne!(owned_path, colliding);
    owned.write("crates/demo/src/lib.rs", "pub fn ok() {}\n")?;
    assert_eq!(check_no_personal_paths(&owned.path), Ok(()));
    drop(owned);
    assert!(!owned_path.exists());
    assert_eq!(fs::read_to_string(&marker).ok().as_deref(), Some("previous owner"));

    // 3. Early-error exit after exclusive creation (check fails): owned dir cleaned up,
    //    colliding pre-existing marker preserved.
    let owned_err = TempDir::create_in(&sandbox.path, "audit", &AtomicU64::new(0), 4)?;
    let err_path = owned_err.path.clone();
    owned_err.write(
        "crates/demo/src/lib.rs",
        concat!("const P: &str = \"", "/", "Users", "/alice/dev\";\n"),
    )?;
    assert!(check_no_personal_paths(&owned_err.path).is_err());
    drop(owned_err);
    assert!(!err_path.exists());
    assert_eq!(fs::read_to_string(&marker).ok().as_deref(), Some("previous owner"));
    Ok(())
}

#[test]
fn generic_json_schema_id_ratchet_enforces_schema_id_on_generic_impls() -> Result<(), String> {
    let valid = r#"
            impl<A, G> schemars::JsonSchema for Pattern<A, G> {
                fn schema_name() -> Cow<'static, str> { Cow::Borrowed("Pattern") }
                fn schema_id() -> Cow<'static, str> { RawPattern::<A, G>::schema_id() }
                fn json_schema(g: &mut SchemaGenerator) -> Schema { RawPattern::<A, G>::json_schema(g) }
            }
            impl schemars::JsonSchema for NonGeneric {
                fn schema_name() -> Cow<'static, str> { Cow::Borrowed("NonGeneric") }
                fn json_schema(g: &mut SchemaGenerator) -> Schema { todo!() }
            }
            impl<'a> schemars::JsonSchema for BorrowedOnly<'a> {
                fn schema_name() -> Cow<'static, str> { Cow::Borrowed("BorrowedOnly") }
                fn json_schema(g: &mut SchemaGenerator) -> Schema { todo!() }
            }
            // impl<T> JsonSchema for CommentedOut<T> { fn schema_name() {} }
            const EXAMPLE: &str = "impl<T> JsonSchema for StringLiteral<T> {}";
        "#;
    assert_eq!(super::find_generic_json_schema_impl_missing_schema_id(valid), Ok(None));

    let missing = r#"
            impl<A, G> schemars::JsonSchema for Bad<A, G> {
                fn schema_name() -> Cow<'static, str> { Cow::Borrowed("Bad") }
                // fn schema_id() -> Cow<'static, str> { ... }
                fn json_schema(g: &mut SchemaGenerator) -> Schema { todo!() }
            }
        "#;
    assert_eq!(super::find_generic_json_schema_impl_missing_schema_id(missing), Ok(Some(2)));

    let imported = r#"
            impl<T: JsonSchema> JsonSchema for ImportedBad<T> {
                fn schema_name() -> Cow<'static, str> { Cow::Borrowed("ImportedBad") }
                fn json_schema(g: &mut SchemaGenerator) -> Schema { todo!() }
            }
        "#;
    assert_eq!(super::find_generic_json_schema_impl_missing_schema_id(imported), Ok(Some(2)));

    // Aliased `use schemars::JsonSchema as SchemaTrait`.
    let aliased_bad = r#"
            use schemars::JsonSchema as SchemaTrait;
            impl<T> SchemaTrait for AliasedBad<T> {
                fn schema_name() -> Cow<'static, str> { Cow::Borrowed("AliasedBad") }
                fn json_schema(g: &mut SchemaGenerator) -> Schema { todo!() }
            }
        "#;
    assert_eq!(super::find_generic_json_schema_impl_missing_schema_id(aliased_bad), Ok(Some(3)));
    let aliased_ok = r#"
            use schemars::JsonSchema as SchemaTrait;
            impl<T> SchemaTrait for AliasedOk<T> {
                fn schema_name() -> Cow<'static, str> { Cow::Borrowed("AliasedOk") }
                fn schema_id() -> Cow<'static, str> { Cow::Borrowed("AliasedOk") }
                fn json_schema(g: &mut SchemaGenerator) -> Schema { todo!() }
            }
        "#;
    assert_eq!(super::find_generic_json_schema_impl_missing_schema_id(aliased_ok), Ok(None));

    let dir = TempDir::new("generic-schema-id")?;
    dir.write("crates/demo/src/lib.rs", valid)?;
    assert_eq!(super::check_generic_json_schema_id(&dir.path), Ok(()));

    dir.write("crates/demo/src/lib.rs", missing)?;
    assert!(super::check_generic_json_schema_id(&dir.path).is_err());
    Ok(())
}

#[test]
fn generic_json_schema_id_ratchet_handles_syn_ast_and_cfg_edge_cases() {
    // Array types with `;` and bit-shift `<<` inside `[]`, plus const-generic braces.
    let array_shift_bad = r#"
            impl<T> schemars::JsonSchema for Wrapper<[T; 1 << 1]> {
                fn schema_name() -> Cow<'static, str> { Cow::Borrowed("Wrapper") }
                fn json_schema(g: &mut SchemaGenerator) -> Schema { todo!() }
            }
        "#;
    assert_eq!(
        super::find_generic_json_schema_impl_missing_schema_id(array_shift_bad),
        Ok(Some(2))
    );
    let array_shift_ok = r#"
            impl<T> schemars::JsonSchema for Wrapper<[T; 1 << 1]> {
                fn schema_name() -> Cow<'static, str> { Cow::Borrowed("Wrapper") }
                fn schema_id() -> Cow<'static, str> { Cow::Borrowed("Wrapper") }
                fn json_schema(g: &mut SchemaGenerator) -> Schema { todo!() }
            }
        "#;
    assert_eq!(super::find_generic_json_schema_impl_missing_schema_id(array_shift_ok), Ok(None));

    let const_brace_bad = r#"
            impl<T> schemars::JsonSchema for Wrapper<T, { 1 + 1 }> {
                fn schema_name() -> Cow<'static, str> { Cow::Borrowed("Wrapper") }
                fn json_schema(g: &mut SchemaGenerator) -> Schema { todo!() }
            }
        "#;
    assert_eq!(
        super::find_generic_json_schema_impl_missing_schema_id(const_brace_bad),
        Ok(Some(2))
    );
    let const_brace_ok = r#"
            impl<T> schemars::JsonSchema for Wrapper<T, { 1 + 1 }> {
                fn schema_name() -> Cow<'static, str> { Cow::Borrowed("Wrapper") }
                fn schema_id() -> Cow<'static, str> { Cow::Borrowed("Wrapper") }
                fn json_schema(g: &mut SchemaGenerator) -> Schema { todo!() }
            }
        "#;
    assert_eq!(super::find_generic_json_schema_impl_missing_schema_id(const_brace_ok), Ok(None));

    let reexport_bad = r#"
            impl<T> api::JsonSchema for Wrapper<T> {
                fn schema_name() -> Cow<'static, str> { Cow::Borrowed("Wrapper") }
            }
        "#;
    assert_eq!(super::find_generic_json_schema_impl_missing_schema_id(reexport_bad), Ok(Some(2)));

    let raw_ident_bad = r#"
            impl<T> schemars::r#JsonSchema for Wrapper<T> {
                fn schema_name() -> Cow<'static, str> { Cow::Borrowed("Wrapper") }
            }
        "#;
    assert_eq!(super::find_generic_json_schema_impl_missing_schema_id(raw_ident_bad), Ok(Some(2)));

    let cfg_gated_schema_id = r#"
            impl<T> schemars::JsonSchema for Wrapper<T> {
                fn schema_name() -> Cow<'static, str> { Cow::Borrowed("Wrapper") }
                #[cfg(feature = "serde")]
                fn schema_id() -> Cow<'static, str> { Cow::Borrowed("Wrapper") }
            }
        "#;
    assert_eq!(
        super::find_generic_json_schema_impl_missing_schema_id(cfg_gated_schema_id),
        Ok(Some(2))
    );

    let cfg_any_schema_id = r#"
            impl<T> schemars::JsonSchema for Wrapper<T> {
                #[core::cfg(any())]
                fn schema_id() -> Cow<'static, str> { Cow::Borrowed("Wrapper") }
            }
        "#;
    assert_eq!(
        super::find_generic_json_schema_impl_missing_schema_id(cfg_any_schema_id),
        Ok(Some(2))
    );

    let scoped_alias_non_leak = "
            pub mod sub {
                pub use schemars::JsonSchema as LocalTrait;
            }
            impl<T> LocalTrait for Unrelated<T> {}
        ";
    assert_eq!(
        super::find_generic_json_schema_impl_missing_schema_id(scoped_alias_non_leak),
        Ok(None)
    );
}

#[test]
fn generic_json_schema_id_ratchet_enforces_const_generic_impls() {
    let const_generic_bad = "
            impl<const N: usize> schemars::JsonSchema for Buffer<N> {
                fn schema_name() -> Cow<'static, str> { Cow::Borrowed(\"Buffer\") }
            }
        ";
    assert_eq!(
        super::find_generic_json_schema_impl_missing_schema_id(const_generic_bad),
        Ok(Some(2))
    );
    let const_generic_ok = "
            impl<const N: usize> schemars::JsonSchema for Buffer<N> {
                fn schema_name() -> Cow<'static, str> { Cow::Borrowed(\"Buffer\") }
                fn schema_id() -> Cow<'static, str> { Cow::Owned(format!(\"Buffer<{N}>\")) }
            }
        ";
    assert_eq!(super::find_generic_json_schema_impl_missing_schema_id(const_generic_ok), Ok(None));
}

#[test]
fn generic_json_schema_id_ratchet_rejects_cfg_attr_gated_schema_id() {
    let cfg_attr_bad = "
            impl<T> schemars::JsonSchema for Wrapper<T> {
                #[cfg_attr(all(), cfg(any()))]
                fn schema_id() -> Cow<'static, str> { Cow::Borrowed(\"Wrapper\") }
            }
        ";
    assert_eq!(super::find_generic_json_schema_impl_missing_schema_id(cfg_attr_bad), Ok(Some(2)));

    let nested_cfg_attr_bad = "
            impl<T> schemars::JsonSchema for Wrapper<T> {
                #[core::cfg_attr(all(), std::cfg_attr(all(), core::cfg(feature = \"x\")))]
                fn schema_id() -> Cow<'static, str> { Cow::Borrowed(\"Wrapper\") }
            }
        ";
    assert_eq!(
        super::find_generic_json_schema_impl_missing_schema_id(nested_cfg_attr_bad),
        Ok(Some(2))
    );

    let harmless_cfg_attr_ok = "
            impl<T> schemars::JsonSchema for Wrapper<T> {
                #[cfg_attr(test, allow(dead_code))]
                fn schema_id() -> Cow<'static, str> { Cow::Borrowed(\"Wrapper\") }
            }
        ";
    assert_eq!(
        super::find_generic_json_schema_impl_missing_schema_id(harmless_cfg_attr_ok),
        Ok(None)
    );
}

#[test]
fn generic_json_schema_id_ratchet_resolves_local_submodule_reexports() {
    let imported_reexport = "
            mod exports { pub use schemars::JsonSchema as LocalTrait; }
            use exports::LocalTrait;
            impl<T> LocalTrait for Bad<T> {}
        ";
    assert_eq!(
        super::find_generic_json_schema_impl_missing_schema_id(imported_reexport),
        Ok(Some(4))
    );

    let qualified_reexport = "
            mod exports { pub use schemars::JsonSchema as LocalTrait; }
            impl<T> exports::LocalTrait for Bad<T> {}
        ";
    assert_eq!(
        super::find_generic_json_schema_impl_missing_schema_id(qualified_reexport),
        Ok(Some(3))
    );

    let glob_reexport = "
            mod exports { pub use schemars::JsonSchema as LocalTrait; }
            use exports::*;
            impl<T> LocalTrait for Bad<T> {}
        ";
    assert_eq!(super::find_generic_json_schema_impl_missing_schema_id(glob_reexport), Ok(Some(4)));

    let reverse_order_reexport = "
            mod exports { pub use super::defs::JS; }
            mod defs { pub use schemars::JsonSchema as JS; }
            use exports::JS;
            impl<T> JS for Bad<T> {}
        ";
    assert_eq!(
        super::find_generic_json_schema_impl_missing_schema_id(reverse_order_reexport),
        Ok(Some(5))
    );

    let multi_hop_reverse_reexport = "
            mod a { pub use super::b::JS; }
            mod b { pub use super::c::JS; }
            mod c { pub use schemars::JsonSchema as JS; }
            impl<T> a::JS for Bad<T> {}
        ";
    assert_eq!(
        super::find_generic_json_schema_impl_missing_schema_id(multi_hop_reverse_reexport),
        Ok(Some(5))
    );

    let reverse_order_verin = "
            mod exports { pub use super::defs::bounded; }
            mod defs { pub use verin::domain as bounded; }
            use exports::bounded;
            #[bounded(1..=7)]
            pub struct Count(u8);
        ";
    assert_eq!(super::source_uses_verin_macros(reverse_order_verin), Ok(true));

    // Cyclic module re-exports terminate cleanly within the bounded fixpoint.
    let cyclic = "
            mod a { pub use super::b as b_alias; }
            mod b { pub use super::a as a_alias; }
            pub struct Plain;
        ";
    assert_eq!(super::source_uses_verin_macros(cyclic), Ok(false));
    assert_eq!(super::find_generic_json_schema_impl_missing_schema_id(cyclic), Ok(None));
}

#[test]
fn scope_resolution_supports_crate_paths_and_module_aliases() {
    let crate_path_grouped = "
            mod exports {
                pub use verin::domain as bounded;
                pub use schemars::JsonSchema as JS;
            }
            mod consumer {
                use crate::exports::{bounded, JS};
                #[bounded(1..=7)]
                pub struct Count(u8);
                impl<T> JS for Bad<T> {}
            }
        ";
    assert_eq!(super::source_uses_verin_macros(crate_path_grouped), Ok(true));
    assert_eq!(
        super::find_generic_json_schema_impl_missing_schema_id(crate_path_grouped),
        Ok(Some(10))
    );

    let crate_path_direct = "
            mod exports {
                pub use verin::domain as bounded;
                pub use schemars::JsonSchema as JS;
            }
            mod consumer {
                #[crate::exports::bounded(1..=7)]
                pub struct Count(u8);
                impl<T> crate::exports::JS for Bad<T> {}
            }
        ";
    assert_eq!(super::source_uses_verin_macros(crate_path_direct), Ok(true));
    assert_eq!(
        super::find_generic_json_schema_impl_missing_schema_id(crate_path_direct),
        Ok(Some(9))
    );

    let module_alias_qualified = "
            mod exports {
                pub use verin::domain as bounded;
                pub use schemars::JsonSchema as JS;
            }
            use exports as e;
            #[e::bounded(1..=7)]
            pub struct Count(u8);
            impl<T> e::JS for Bad<T> {}
        ";
    assert_eq!(super::source_uses_verin_macros(module_alias_qualified), Ok(true));
    assert_eq!(
        super::find_generic_json_schema_impl_missing_schema_id(module_alias_qualified),
        Ok(Some(9))
    );

    let module_alias_reimport = "
            mod exports {
                pub use verin::domain as bounded;
                pub use schemars::JsonSchema as JS;
            }
            use exports as e;
            use e::{bounded, JS};
            #[bounded(1..=7)]
            pub struct Count(u8);
            impl<T> JS for Bad<T> {}
        ";
    assert_eq!(super::source_uses_verin_macros(module_alias_reimport), Ok(true));
    assert_eq!(
        super::find_generic_json_schema_impl_missing_schema_id(module_alias_reimport),
        Ok(Some(10))
    );
}

#[test]
fn generic_json_schema_id_ratchet_walks_const_and_static_initializers() {
    let const_anon_bad = "
            const _: () = {
                impl<T> schemars::JsonSchema for Hidden<T> {
                    fn schema_name() -> Cow<'static, str> { Cow::Borrowed(\"Hidden\") }
                }
            };
        ";
    assert_eq!(super::find_generic_json_schema_impl_missing_schema_id(const_anon_bad), Ok(Some(3)));

    let static_bad = "
            static INIT: () = {
                use schemars::JsonSchema as JS;
                impl<const N: usize> JS for StaticBuf<N> {}
            };
        ";
    assert_eq!(super::find_generic_json_schema_impl_missing_schema_id(static_bad), Ok(Some(4)));

    let impl_const_bad = "
            struct Host;
            impl Host {
                const _: () = {
                    impl<T> schemars::JsonSchema for Nested<T> {}
                };
            }
        ";
    assert_eq!(super::find_generic_json_schema_impl_missing_schema_id(impl_const_bad), Ok(Some(5)));

    let const_anon_ok = "
            const _: () = {
                impl<T> schemars::JsonSchema for Hidden<T> {
                    fn schema_id() -> Cow<'static, str> { Cow::Borrowed(\"Hidden\") }
                }
            };
        ";
    assert_eq!(super::find_generic_json_schema_impl_missing_schema_id(const_anon_ok), Ok(None));
}

#[test]
fn generic_json_schema_id_ratchet_inspects_macro_rules_and_macro_bodies() {
    let macro_rules_bad = "
            macro_rules! impl_schema {
                ($ty:ident) => {
                    impl<T> schemars::JsonSchema for $ty<T> {
                        fn schema_name() -> Cow<'static, str> { Cow::Borrowed(\"X\") }
                    }
                };
            }
        ";
    assert_eq!(
        super::find_generic_json_schema_impl_missing_schema_id(macro_rules_bad),
        Ok(Some(4))
    );

    let macro_rules_const_bad = "
            macro_rules! impl_buf_schema {
                ($ty:ident) => {
                    impl<const N: usize> schemars::JsonSchema for $ty<N> {
                        #[cfg_attr(all(), cfg(any()))]
                        fn schema_id() -> Cow<'static, str> { Cow::Borrowed(\"X\") }
                    }
                };
            }
        ";
    assert_eq!(
        super::find_generic_json_schema_impl_missing_schema_id(macro_rules_const_bad),
        Ok(Some(4))
    );

    let cfg_if_bad = "
            cfg_if! {
                if #[cfg(feature = \"schemars\")] {
                    impl<T> schemars::JsonSchema for Gated<T> {}
                }
            }
        ";
    assert_eq!(super::find_generic_json_schema_impl_missing_schema_id(cfg_if_bad), Ok(Some(4)));

    let macro_rules_ok = "
            macro_rules! impl_schema {
                ($ty:ident) => {
                    impl<T> schemars::JsonSchema for $ty<T> {
                        fn schema_id() -> Cow<'static, str> { Cow::Borrowed(\"X\") }
                    }
                    impl<'a> schemars::JsonSchema for $ty<'a> {}
                };
            }
            const INERT: &str = stringify!(impl<T> schemars::JsonSchema for Ignored<T> {});
        ";
    assert_eq!(super::find_generic_json_schema_impl_missing_schema_id(macro_rules_ok), Ok(None));

    let dollar_crate_schema_bad = "
            macro_rules! impl_schema {
                ($ty:ident) => {
                    impl<T> $crate::schemars::JsonSchema for $ty<T> {
                        fn schema_name() -> Cow<'static, str> { Cow::Borrowed(\"X\") }
                    }
                };
            }
        ";
    assert_eq!(
        super::find_generic_json_schema_impl_missing_schema_id(dollar_crate_schema_bad),
        Ok(Some(4))
    );

    let dollar_crate_alias_bad = "
            pub mod exports { pub use schemars::JsonSchema as JS; }
            macro_rules! impl_schema {
                ($ty:ident) => {
                    impl<T> $crate::exports::JS for $ty<T> {}
                };
            }
        ";
    assert_eq!(
        super::find_generic_json_schema_impl_missing_schema_id(dollar_crate_alias_bad),
        Ok(Some(5))
    );

    let dollar_crate_verin = "
            macro_rules! mk {
                ($n:ident) => {
                    #[$crate::verin::domain(1..=7)]
                    pub struct $n(u8);
                };
            }
        ";
    assert_eq!(super::source_uses_verin_macros(dollar_crate_verin), Ok(true));

    let dollar_crate_verin_alias = "
            pub mod exports { pub use verin::domain as bounded; }
            macro_rules! mk {
                ($n:ident) => {
                    #[cfg_attr(all(), $crate::exports::bounded(1..=7))]
                    pub struct $n(u8);
                };
            }
        ";
    assert_eq!(super::source_uses_verin_macros(dollar_crate_verin_alias), Ok(true));
}

#[test]
fn macro_transcriber_use_statements_normalize_dollar_crate() {
    let dollar_crate_use_schema = "
            pub mod defs { pub use schemars::JsonSchema as JS; }
            macro_rules! impl_schema {
                ($ty:ident) => {
                    use $crate::defs as d;
                    impl<T> d::JS for $ty<T> {}
                };
            }
        ";
    assert_eq!(
        super::find_generic_json_schema_impl_missing_schema_id(dollar_crate_use_schema),
        Ok(Some(6))
    );

    let dollar_crate_use_verin = "
            pub mod defs { pub use verin::domain as bounded; }
            macro_rules! mk {
                ($n:ident) => {
                    use $crate::defs as d;
                    #[d::bounded(1..=7)]
                    pub struct $n(u8);
                };
            }
        ";
    assert_eq!(super::source_uses_verin_macros(dollar_crate_use_verin), Ok(true));
}

#[test]
fn verin_scope_graph_handles_cyclic_module_aliases_and_deep_reverse_chains() {
    let cyclic_fanout = "
            pub mod a {
                pub use crate::a as x;
                pub use crate::a as y;
                pub use crate::a as z;
                pub use verin::domain as bounded;
            }
            #[a::x::y::z::bounded(1..=7)]
            pub struct Count(u8);
        ";
    assert_eq!(super::source_uses_verin_macros(cyclic_fanout), Ok(true));

    let cyclic_clean = "
            pub mod a {
                pub use crate::a as x;
                pub use crate::a as y;
                pub use crate::a as z;
            }
            pub struct Plain;
        ";
    assert_eq!(super::source_uses_verin_macros(cyclic_clean), Ok(false));

    let mut deep_chain = String::new();
    for idx in 0..40 {
        let next = idx + 1;
        let _ = std::fmt::Write::write_fmt(
            &mut deep_chain,
            format_args!("mod m{idx} {{ pub use super::m{next}::bounded; }}\n"),
        );
    }
    deep_chain.push_str("mod m40 { pub use verin::domain as bounded; }\n");
    deep_chain.push_str("#[m0::bounded(1..=7)]\npub struct DeepCount(u8);\n");
    assert_eq!(super::source_uses_verin_macros(&deep_chain), Ok(true));
}

#[test]
fn json_schema_scope_graph_handles_cyclic_module_aliases_and_deep_reverse_chains() {
    let cyclic_fanout = "
            pub mod a {
                pub use crate::a as x;
                pub use crate::a as y;
                pub use crate::a as z;
                pub use schemars::JsonSchema as JS;
            }
            impl<T> a::x::y::z::JS for Wrap<T> {}
        ";
    assert_eq!(super::find_generic_json_schema_impl_missing_schema_id(cyclic_fanout), Ok(Some(8)));

    let cyclic_clean = "
            pub mod a {
                pub use crate::a as x;
                pub use crate::a as y;
                pub use crate::a as z;
            }
            pub struct Plain;
        ";
    assert_eq!(super::find_generic_json_schema_impl_missing_schema_id(cyclic_clean), Ok(None));

    let mut deep_chain = String::new();
    for idx in 0..40 {
        let next = idx + 1;
        let _ = std::fmt::Write::write_fmt(
            &mut deep_chain,
            format_args!("mod m{idx} {{ pub use super::m{next}::JS; }}\n"),
        );
    }
    deep_chain.push_str("mod m40 { pub use schemars::JsonSchema as JS; }\n");
    deep_chain.push_str("impl<T> m0::JS for Wrap<T> {}\n");
    assert_eq!(super::find_generic_json_schema_impl_missing_schema_id(&deep_chain), Ok(Some(42)));
}

#[test]
fn json_schema_scope_resolves_out_of_line_crate_path_aliases() -> Result<(), String> {
    let single_file = "
            mod defs;
            use crate::defs::JsonSchema as JS;
            impl<T> JS for Wrap<T> {}
        ";
    assert_eq!(super::find_generic_json_schema_impl_missing_schema_id(single_file), Ok(Some(4)));

    let dir = TempDir::new("json-schema-out-of-line-mod")?;
    dir.write("crates/demo/src/defs.rs", "pub use schemars::JsonSchema as JS;\n")?;
    dir.write("crates/demo/src/consumer.rs", "use crate::defs::JS;\nimpl<T> JS for Wrap<T> {}\n")?;
    dir.write("crates/demo/src/lib.rs", "mod defs;\nmod consumer;\n")?;
    let err = super::check_generic_json_schema_id(&dir.path);
    assert!(
        err.as_ref().is_err_and(|msg| msg.contains("consumer.rs:2")),
        "expected out-of-line crate::defs::JS missing schema_id in consumer.rs:2, got: {err:?}"
    );
    Ok(())
}

#[test]
fn verin_scope_resolves_out_of_line_crate_path_aliases() -> Result<(), String> {
    let single_file = "
            mod defs;
            use crate::defs::verin::domain as bounded;
            #[bounded(1..=7)]
            pub struct Count(u8);
        ";
    assert_eq!(super::source_uses_verin_macros(single_file), Ok(true));

    let single_file_non_verin = "
            mod domain;
            use crate::domain::Count;
            #[derive(Debug)]
            pub struct Plain(Count);
        ";
    assert_eq!(super::source_uses_verin_macros(single_file_non_verin), Ok(false));

    let dir = TempDir::new("verin-out-of-line-mod")?;
    dir.write(
        "crates/symbiote-out/Cargo.toml",
        "[package]\nname = \"symbiote-out\"\nversion = \"0.0.0\"\n",
    )?;
    dir.write("crates/symbiote-out/src/defs.rs", "pub use verin::domain as bounded;\n")?;
    dir.write(
        "crates/symbiote-out/src/consumer.rs",
        "use crate::defs::bounded;\n#[bounded(1..=7)]\npub struct Count(u8);\n",
    )?;
    dir.write("crates/symbiote-out/src/lib.rs", "mod defs;\nmod consumer;\n")?;
    let err = check_verin_crates_enable_verus_with_allowlist(&dir.path, &[]);
    assert!(
        err.as_ref().is_err_and(|msg| msg.contains("crates/symbiote-out")),
        "expected out-of-line crate::defs::bounded to require verus metadata, got: {err:?}"
    );
    Ok(())
}

#[test]
fn macro_rules_scanners_ignore_matchers_and_inspect_expansion_bodies_only() {
    let matcher_only_verin = "
            macro_rules! strip_verin {
                (#[verin::domain(1..=7)] $name:ident) => {
                    pub struct $name(u8);
                };
            }
            strip_verin!(#[verin::domain(1..=7)] Count);
            cfg_if! {
                if #[cfg(all())] {
                    macro_rules! nested_strip {
                        [#[verin::model] $name:ident] => (pub struct $name;);
                    }
                    nested_strip!(#[verin::model] Nested);
                }
            }
        ";
    assert_eq!(super::source_uses_verin_macros(matcher_only_verin), Ok(false));

    let forwarding_verin = "
            macro_rules! passthrough {
                ($($tt:tt)*) => { $($tt)* };
            }
            passthrough!(#[verin::domain(1..=7)] pub struct Count(u8););
        ";
    assert_eq!(super::source_uses_verin_macros(forwarding_verin), Ok(true));

    let matcher_only_schema = "
            macro_rules! describe_impl {
                (impl<T> schemars::JsonSchema for $ty:ident<T> {}) => {
                    \"matched\"
                };
            }
            describe_impl!(impl<T> schemars::JsonSchema for Wrap<T> {});
            cfg_if! {
                if #[cfg(all())] {
                    macro_rules! nested_describe {
                        (impl<T> schemars::JsonSchema for $ty:ident<T> {}) => { \"ok\" };
                    }
                    nested_describe!(impl<T> schemars::JsonSchema for Wrap<T> {});
                }
            }
        ";
    assert_eq!(
        super::find_generic_json_schema_impl_missing_schema_id(matcher_only_schema),
        Ok(None)
    );

    let forwarding_schema = "
            macro_rules! passthrough {
                ($($tt:tt)*) => { $($tt)* };
            }
            passthrough!(impl<T> schemars::JsonSchema for Wrap<T> {});
        ";
    assert_eq!(
        super::find_generic_json_schema_impl_missing_schema_id(forwarding_schema),
        Ok(Some(5))
    );

    let second_arm_body_still_caught = "
            macro_rules! multi_arm {
                (#[verin::domain(1..=7)] $name:ident) => { pub struct $name(u8); };
                ($name:ident) => { #[verin::domain(1..=7)] pub struct $name(u8); };
            }
        ";
    assert_eq!(super::source_uses_verin_macros(second_arm_body_still_caught), Ok(true));
}

#[test]
fn workflow_pinning_ratchet_enforces_explicit_uses_refs() {
    let valid = "\
name: CI
jobs:
  ci:
    # comment mentioning ubuntu-latest is ignored
    runs-on: ubuntu-24.04
    steps:
      - uses: actions/checkout@v7.0.1
      - uses: dtolnay/rust-toolchain@v1
      - uses: Swatinem/rust-cache@v2.9.3
      - uses: actions/cache/save@v6.1.0-rc.1+build.4
      - uses: github/gh-actions-lock@verify/v0.5.1
      - { name: Flow pin, uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1 }
      - uses: ./.github/actions/local-helper
      - uses: $/.github/actions/migrated-local
      - uses: docker://alpine:3.18
      - name: Script block
        run: |
          echo \"uses: actions/checkout@main\"
          echo \"ubuntu-latest\"
";
    assert_eq!(super::find_workflow_pinning_violation(valid), None);

    for (label, bad_yaml, expected) in [
        (
            "floating main branch",
            "jobs:\n  ci:\n    runs-on: ubuntu-24.04\n    steps:\n      - uses: actions/checkout@main\n",
            "floating ref",
        ),
        (
            "floating master branch",
            "jobs:\n  ci:\n    runs-on: ubuntu-24.04\n    steps:\n      - uses: actions/checkout@master\n",
            "floating ref",
        ),
        (
            "floating latest tag",
            "jobs:\n  ci:\n    runs-on: ubuntu-24.04\n    steps:\n      - uses: actions/checkout@latest\n",
            "floating ref",
        ),
        (
            "floating HEAD ref",
            "jobs:\n  ci:\n    runs-on: ubuntu-24.04\n    steps:\n      - uses: actions/checkout@HEAD\n",
            "floating ref",
        ),
        (
            "short sha",
            "jobs:\n  ci:\n    runs-on: ubuntu-24.04\n    steps:\n      - uses: actions/checkout@3d3c42e5\n",
            "explicit version tag",
        ),
        (
            "missing ref",
            "jobs:\n  ci:\n    runs-on: ubuntu-24.04\n    steps:\n      - uses: actions/checkout\n",
            "missing `@<version-or-sha>`",
        ),
        (
            "dynamic expression uses",
            "jobs:\n  ci:\n    runs-on: ubuntu-24.04\n    steps:\n      - uses: ${{ matrix.action }}\n",
            "dynamic expression",
        ),
        (
            "multi-space dash uses",
            "jobs:\n  ci:\n    runs-on: ubuntu-24.04\n    steps:\n      -   uses: actions/checkout@main\n",
            "floating ref",
        ),
        (
            "inline flow mapping uses",
            "jobs:\n  ci:\n    runs-on: ubuntu-24.04\n    steps:\n      - { uses: actions/checkout@main }\n",
            "floating ref",
        ),
        (
            "folded scalar uses",
            "jobs:\n  ci:\n    runs-on: ubuntu-24.04\n    steps:\n      - uses: >-\n          actions/checkout@main\n",
            "floating ref",
        ),
    ] {
        let violation = super::find_workflow_pinning_violation(bad_yaml);
        assert!(
            violation.as_ref().is_some_and(|msg| msg.contains(expected)),
            "case `{label}` expected violation containing `{expected}`, got: {violation:?}"
        );
    }
}

#[test]
fn workflow_pinning_ratchet_enforces_zero_latest_runners_and_images() {
    for (label, bad_yaml) in [
        (
            "docker latest image in uses",
            "jobs:\n  ci:\n    runs-on: ubuntu-24.04\n    steps:\n      - uses: docker://alpine:latest\n",
        ),
        ("ubuntu-latest runner", "jobs:\n  ci:\n    runs-on: ubuntu-latest\n"),
        (
            "matrix macos-latest runner",
            "jobs:\n  ci:\n    strategy:\n      matrix:\n        os: [ubuntu-24.04, macos-latest]\n    runs-on: ${{ matrix.os }}\n",
        ),
        ("folded runs-on ubuntu-latest", "jobs:\n  ci:\n    runs-on: >-\n      ubuntu-latest\n"),
        (
            "container rust:latest",
            "jobs:\n  ci:\n    runs-on: ubuntu-24.04\n    container: rust:latest\n",
        ),
        (
            "container image latest",
            "jobs:\n  ci:\n    runs-on: ubuntu-24.04\n    container:\n      image: ghcr.io/org/tool:latest\n",
        ),
        (
            "flow container image latest",
            "jobs:\n  ci:\n    runs-on: ubuntu-24.04\n    container: { image: rust:latest }\n",
        ),
    ] {
        let violation = super::find_workflow_pinning_violation(bad_yaml);
        assert!(
            violation.as_ref().is_some_and(|msg| msg.contains("latest")),
            "case `{label}` expected violation containing `latest`, got: {violation:?}"
        );
    }
}

#[test]
fn workflow_pinning_ratchet_accepts_locked_workflows_and_transitive_deps() -> Result<(), String> {
    let valid_wf = "\
name: CI
jobs:
  ci:
    runs-on: ubuntu-24.04
    steps:
      - uses: actions/checkout@v7.0.1
      - uses: dtolnay/rust-toolchain@v1
      - uses: Swatinem/rust-cache@v2.9.3
      - uses: actions/cache/save@v6.1.0-rc.1+build.4
      - uses: github/gh-actions-lock@verify/v0.5.1
      - { name: Flow pin, uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1 }
      - uses: ./.github/actions/local-helper
      - uses: $/.github/actions/migrated-local
      - uses: docker://alpine:3.18
";
    let valid_lockfile = "\
version: 'v0.0.3'
workflows:
    '.github/workflows/ci.yml':
        - 'actions/cache@v6.1.0-rc.1+build.4'
        - 'actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1'
        - 'actions/checkout@v7.0.1'
        - 'dtolnay/rust-toolchain@v1'
        - 'github/gh-actions-lock@verify/v0.5.1'
        - 'swatinem/rust-cache@v2.9.3'
dependencies:
    'actions/cache@v6.1.0-rc.1+build.4':
        ref: 'v6.1.0-rc.1+build.4'
        commit: 'sha1-55cc8345863c7cc4c66a329aec7e433d2d1c52a9'
        owner_id: 44036562
        repo_id: 215566462
    'actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1':
        ref: '3d3c42e5aac5ba805825da76410c181273ba90b1'
        commit: 'sha1-3d3c42e5aac5ba805825da76410c181273ba90b1'
        owner_id: 44036562
        repo_id: 197814629
    'actions/checkout@v7.0.1':
        ref: 'v7.0.1'
        commit: 'sha1-3d3c42e5aac5ba805825da76410c181273ba90b1'
        owner_id: 44036562
        repo_id: 197814629
    'dtolnay/rust-toolchain@v1':
        ref: 'v1'
        commit: 'sha1-d915a31d3cb64096b97269d1c7dd6373c82e7d31'
        owner_id: 1940490
        repo_id: 260749683
    'github/gh-actions-lock@verify/v0.5.1':
        ref: 'verify/v0.5.1'
        commit: 'sha1-5fa07d19c267d19e29f4341f10fdf7f516375038'
        owner_id: 9919
        repo_id: 1217640442
    'swatinem/rust-cache@v2.9.3':
        ref: 'v2.9.3'
        commit: 'sha1-d1527c8f67ef9af357290475d4af4b0fab8f12e0'
        owner_id: 580492
        repo_id: 298565987
        uses:
            - 'actions/helper@v1.0.0'
    'actions/helper@v1.0.0':
        ref: 'v1.0.0'
        commit: 'sha1-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa'
        owner_id: 44036562
        repo_id: 123456
";

    let dir = TempDir::new("workflow-pinning")?;
    assert!(super::check_github_workflows_pinned(&dir.path).is_err());

    dir.write(".github/workflows/ci.yml", valid_wf)?;
    let missing_lock = super::check_github_workflows_pinned(&dir.path);
    assert!(
        missing_lock.as_ref().is_err_and(|m| m.contains("missing GitHub Actions lockfile")),
        "expected missing lockfile error, got: {missing_lock:?}"
    );

    dir.write(".github/workflows/actions.lock", valid_lockfile)?;
    assert_eq!(super::check_github_workflows_pinned(&dir.path), Ok(()));

    dir.write(
        ".github/workflows/local-only.yaml",
        "jobs:\n  lint:\n    runs-on: ubuntu-24.04\n    steps:\n      - run: echo ok\n",
    )?;
    assert_eq!(super::check_github_workflows_pinned(&dir.path), Ok(()));

    dir.write(".github/workflows/local-only.yaml", "jobs:\n  ci:\n    runs-on: windows-latest\n")?;
    let latest_err = super::check_github_workflows_pinned(&dir.path);
    assert!(
        latest_err.as_ref().is_err_and(|m| m.contains("latest")),
        "expected latest runner error, got: {latest_err:?}"
    );
    Ok(())
}

const SAMPLE_WORKFLOW_YAML: &str = "\
jobs:
  ci:
    runs-on: ubuntu-24.04
    steps:
      - uses: actions/checkout@v7.0.1
";

const SAMPLE_ACTIONS_LOCK: &str = "\
version: 'v0.0.3'
workflows:
    '.github/workflows/ci.yml':
        - 'actions/checkout@v7.0.1'
dependencies:
    'actions/checkout@v7.0.1':
        ref: 'v7.0.1'
        commit: 'sha1-3d3c42e5aac5ba805825da76410c181273ba90b1'
        owner_id: 44036562
        repo_id: 197814629
";

#[test]
fn workflow_pinning_ratchet_rejects_malformed_actions_lockfile_schema() -> Result<(), String> {
    let cases = [
        ("malformed lockfile YAML", "version: [unclosed\n".to_owned(), "invalid actions lockfile YAML"),
        (
            "missing version field",
            "workflows:\n  '.github/workflows/ci.yml': ['actions/checkout@v7.0.1']\ndependencies: {}\n"
                .to_owned(),
            "missing required `version`",
        ),
        (
            "non-40-hex short SHA in lockfile",
            SAMPLE_ACTIONS_LOCK
                .replace("sha1-3d3c42e5aac5ba805825da76410c181273ba90b1", "sha1-3d3c42e5"),
            "sha1-<40-char-lowercase-hex>",
        ),
        (
            "bare SHA missing sha1- prefix in lockfile",
            SAMPLE_ACTIONS_LOCK.replace(
                "sha1-3d3c42e5aac5ba805825da76410c181273ba90b1",
                "3d3c42e5aac5ba805825da76410c181273ba90b1",
            ),
            "sha1-<40-char-lowercase-hex>",
        ),
        (
            "uppercase SHA in lockfile",
            SAMPLE_ACTIONS_LOCK.replace(
                "sha1-3d3c42e5aac5ba805825da76410c181273ba90b1",
                "sha1-3D3C42E5AAC5BA805825DA76410C181273BA90B1",
            ),
            "sha1-<40-char-lowercase-hex>",
        ),
        (
            "missing positive owner_id",
            SAMPLE_ACTIONS_LOCK.replace("owner_id: 44036562", "owner_id: 0"),
            "positive integer `owner_id`",
        ),
        (
            "missing positive repo_id",
            SAMPLE_ACTIONS_LOCK.replace("repo_id: 197814629", "repo_id: -1"),
            "positive integer `repo_id`",
        ),
        (
            "mismatched ref vs dependency key",
            SAMPLE_ACTIONS_LOCK.replace("ref: 'v7.0.1'", "ref: 'v7.0.0'"),
            "does not match key ref",
        ),
    ];
    for (label, lock_yaml, expected) in cases {
        let dir = TempDir::new("workflow-lock-schema")?;
        dir.write(".github/workflows/ci.yml", SAMPLE_WORKFLOW_YAML)?;
        dir.write(".github/workflows/actions.lock", &lock_yaml)?;
        let res = super::check_github_workflows_pinned(&dir.path);
        assert!(
            res.as_ref().is_err_and(|msg| msg.contains(expected)),
            "case `{label}` expected error containing `{expected}`, got: {res:?}"
        );
    }
    Ok(())
}

#[test]
fn workflow_pinning_ratchet_rejects_drifted_stale_and_orphaned_lockfiles() -> Result<(), String> {
    let cases = [
        (
            "unlocked uses ref in workflow",
            "jobs:\n  ci:\n    runs-on: ubuntu-24.04\n    steps:\n      - uses: actions/checkout@v7.0.1\n      - uses: actions/cache@v6.1.0\n",
            SAMPLE_ACTIONS_LOCK,
            "unlocked action `actions/cache@v6.1.0`",
        ),
        (
            "stale action entry in workflows map",
            SAMPLE_WORKFLOW_YAML,
            "version: 'v0.0.3'\nworkflows:\n  '.github/workflows/ci.yml':\n    - 'actions/checkout@v7.0.1'\n    - 'actions/cache@v6.1.0'\ndependencies:\n  'actions/checkout@v7.0.1':\n    ref: 'v7.0.1'\n    commit: 'sha1-3d3c42e5aac5ba805825da76410c181273ba90b1'\n    owner_id: 44036562\n    repo_id: 197814629\n  'actions/cache@v6.1.0':\n    ref: 'v6.1.0'\n    commit: 'sha1-55cc8345863c7cc4c66a329aec7e433d2d1c52a9'\n    owner_id: 44036562\n    repo_id: 215566462\n",
            "stale action entry `actions/cache@v6.1.0`",
        ),
        (
            "stale deleted workflow in lockfile",
            SAMPLE_WORKFLOW_YAML,
            "version: 'v0.0.3'\nworkflows:\n  '.github/workflows/ci.yml':\n    - 'actions/checkout@v7.0.1'\n  '.github/workflows/deleted.yml':\n    - 'actions/checkout@v7.0.1'\ndependencies:\n  'actions/checkout@v7.0.1':\n    ref: 'v7.0.1'\n    commit: 'sha1-3d3c42e5aac5ba805825da76410c181273ba90b1'\n    owner_id: 44036562\n    repo_id: 197814629\n",
            "stale workflow `.github/workflows/deleted.yml`",
        ),
        (
            "orphaned dependency in lockfile",
            SAMPLE_WORKFLOW_YAML,
            "version: 'v0.0.3'\nworkflows:\n  '.github/workflows/ci.yml':\n    - 'actions/checkout@v7.0.1'\ndependencies:\n  'actions/checkout@v7.0.1':\n    ref: 'v7.0.1'\n    commit: 'sha1-3d3c42e5aac5ba805825da76410c181273ba90b1'\n    owner_id: 44036562\n    repo_id: 197814629\n  'actions/cache@v6.1.0':\n    ref: 'v6.1.0'\n    commit: 'sha1-55cc8345863c7cc4c66a329aec7e433d2d1c52a9'\n    owner_id: 44036562\n    repo_id: 215566462\n",
            "orphaned dependency `actions/cache@v6.1.0`",
        ),
        (
            "dangling transitive uses dependency",
            SAMPLE_WORKFLOW_YAML,
            "version: 'v0.0.3'\nworkflows:\n  '.github/workflows/ci.yml':\n    - 'actions/checkout@v7.0.1'\ndependencies:\n  'actions/checkout@v7.0.1':\n    ref: 'v7.0.1'\n    commit: 'sha1-3d3c42e5aac5ba805825da76410c181273ba90b1'\n    owner_id: 44036562\n    repo_id: 197814629\n    uses:\n      - 'actions/missing@v1.0.0'\n",
            "transitive dependency `actions/missing@v1.0.0`",
        ),
    ];
    for (label, wf_yaml, lock_yaml, expected) in cases {
        let dir = TempDir::new("workflow-lock-drift")?;
        dir.write(".github/workflows/ci.yml", wf_yaml)?;
        dir.write(".github/workflows/actions.lock", lock_yaml)?;
        let res = super::check_github_workflows_pinned(&dir.path);
        assert!(
            res.as_ref().is_err_and(|msg| msg.contains(expected)),
            "case `{label}` expected error containing `{expected}`, got: {res:?}"
        );
    }
    Ok(())
}

#[test]
fn workflow_pinning_ratchet_tightens_version_tag_validation() {
    for ok_tag in ["v0.1.0", "v1", "v1.2", "v1.2.3-0a", "v1.2.3-rc.0+001", "verify/v0.5.1"] {
        let yaml = format!(
            "jobs:\n  ci:\n    runs-on: ubuntu-24.04\n    steps:\n      - uses: actions/checkout@{ok_tag}\n"
        );
        assert_eq!(
            super::find_workflow_pinning_violation(&yaml),
            None,
            "expected valid version tag `{ok_tag}` to pass"
        );
    }

    for bad_tag in [
        "v1.2.3.4",
        "v1.2.3-..",
        "v1.2.3-rc.",
        "v1.2.3+a+b",
        "v1.2.3---",
        "v1.2.3-",
        "v01.2.3",
        "v1.02.3",
        "v1.2.03",
        "v00",
        "v1.2.3-rc.01",
        "v1.2.3-01",
        "v1-rc.1",
        "verify/main",
        "feature/foo",
    ] {
        let yaml = format!(
            "jobs:\n  ci:\n    runs-on: ubuntu-24.04\n    steps:\n      - uses: actions/checkout@{bad_tag}\n"
        );
        let violation = super::find_workflow_pinning_violation(&yaml);
        assert!(
            violation.as_ref().is_some_and(|msg| msg.contains("explicit version tag")),
            "expected version tag rejection for `{bad_tag}`, got: {violation:?}"
        );
    }
}

#[test]
fn workflow_pinning_ratchet_inspects_yaml_flow_sequences() {
    let valid_flow_seq = "\
jobs:
  ci:
    runs-on: ubuntu-24.04
    steps: [{ name: Checkout, uses: actions/checkout@v7.0.1 }]
";
    assert_eq!(super::find_workflow_pinning_violation(valid_flow_seq), None);

    for (label, bad_yaml) in [
        (
            "single-line flow sequence",
            "jobs:\n  ci:\n    runs-on: ubuntu-24.04\n    steps: [{ uses: actions/checkout@main }]\n",
        ),
        (
            "multi-item flow sequence",
            "jobs:\n  ci:\n    runs-on: ubuntu-24.04\n    steps: [{ uses: ./.github/actions/local }, { uses: actions/checkout@main }]\n",
        ),
        (
            "multi-line flow sequence with trailing comma",
            "jobs:\n  ci:\n    runs-on: ubuntu-24.04\n    steps: [\n      { uses: actions/checkout@main },\n    ]\n",
        ),
    ] {
        let violation = super::find_workflow_pinning_violation(bad_yaml);
        assert!(
            violation.as_ref().is_some_and(|msg| msg.contains("floating ref")),
            "case `{label}` expected floating ref failure, got: {violation:?}"
        );
    }
}

#[test]
fn workflow_pinning_ratchet_exits_folded_scalar_before_sibling_uses() {
    let folded_name_before_bad_uses = "\
jobs:
  ci:
    runs-on: ubuntu-24.04
    steps:
      - name: >-
          Checkout workspace
        uses: actions/checkout@main
";
    let violation = super::find_workflow_pinning_violation(folded_name_before_bad_uses);
    assert!(
        violation.as_ref().is_some_and(|msg| msg.contains("floating ref")),
        "expected sibling uses after `- name: >-` to be checked, got: {violation:?}"
    );

    let multi_space_dash_folded = "\
jobs:
  ci:
    runs-on: ubuntu-24.04
    steps:
      -   name: >-
            Checkout workspace
          uses: actions/checkout@main
";
    let violation = super::find_workflow_pinning_violation(multi_space_dash_folded);
    assert!(
        violation.as_ref().is_some_and(|msg| msg.contains("floating ref")),
        "expected sibling uses after `-   name: >-` to be checked, got: {violation:?}"
    );

    let folded_name_before_valid_uses = "\
jobs:
  ci:
    runs-on: ubuntu-24.04
    steps:
      - name: >-
          Checkout workspace
        uses: actions/checkout@v7.0.1
";
    assert_eq!(super::find_workflow_pinning_violation(folded_name_before_valid_uses), None);
}

#[test]
fn workflow_pinning_ratchet_decodes_yaml_escapes_and_allows_latest_in_name_fields() {
    let allowed_name_mentions = "\
name: Guard against rust:latest and ubuntu-latest
jobs:
  ci:
    name: Reject rust:latest images
    runs-on: ubuntu-24.04
    steps:
      - name: Verify rust:latest is rejected
        uses: actions/checkout@v7.0.1
      - name: >-
          Check rust:latest and ubuntu-latest rejection
        run: echo \"rust:latest\"
      - { name: \"Flow name mentioning rust:latest\", uses: actions/checkout@v7.0.1 }
";
    assert_eq!(super::find_workflow_pinning_violation(allowed_name_mentions), None);

    for (label, bad_yaml, expected) in [
        (
            "hex-escaped container latest",
            "jobs:\n  ci:\n    runs-on: ubuntu-24.04\n    container: \"rust:\\x6catest\"\n",
            "latest",
        ),
        (
            "unicode-escaped runs-on latest",
            "jobs:\n  ci:\n    runs-on: \"ubuntu-\\u006catest\"\n",
            "latest",
        ),
        (
            "hex-escaped flow container image",
            "jobs:\n  ci:\n    runs-on: ubuntu-24.04\n    container: { image: \"rust:\\x6catest\" }\n",
            "latest",
        ),
        (
            "hex-escaped matrix runner list",
            "jobs:\n  ci:\n    strategy:\n      matrix:\n        os: [ubuntu-24.04, \"macos-\\x6catest\"]\n    runs-on: ${{ matrix.os }}\n",
            "latest",
        ),
        (
            "hex-escaped uses key and value",
            "jobs:\n  ci:\n    runs-on: ubuntu-24.04\n    steps:\n      - \"\\x75ses\": \"actions/checkout\\x40main\"\n",
            "floating ref",
        ),
    ] {
        let violation = super::find_workflow_pinning_violation(bad_yaml);
        assert!(
            violation.as_ref().is_some_and(|msg| msg.contains(expected)),
            "case `{label}` expected violation containing `{expected}`, got: {violation:?}"
        );
    }
}

#[test]
fn extract_scenario_tags_matches_valid_bounded_tags_only() {
    assert_eq!(
        extract_scenario_tags("  @PETRI-01 @CTX-002 // `@APP-08`"),
        vec!["@PETRI-01", "@CTX-002", "@APP-08"]
    );
    assert_eq!(
        extract_scenario_tags("email user@EXAMPLE-01 or @lower-01 or @BAD-"),
        Vec::<String>::new()
    );
    assert_eq!(extract_scenario_tags("@PETRI-01-EXTRA or @PETRI-01A"), Vec::<String>::new());
}

#[test]
fn gherkin_scenario_tag_parity_enforces_strict_bidirectional_binding() -> Result<(), String> {
    let dir = TempDir::new("gherkin-tag-parity")?;
    dir.write(
        "spec/features/demo.feature",
        "Feature: Demo\n  @DEMO-01\n  Scenario: First\n    Given @DEMO-01 context\n",
    )?;
    dir.write(
        "crates/symbiote-demo/tests/demo_scenarios.rs",
        "/// Scenario `@DEMO-01`.\n#[test]\nfn demo_01() {}\n",
    )?;
    assert_eq!(check_gherkin_scenario_tag_parity(&dir.path), Ok(()));

    // Unbound declared tag fails strictly with no allowlist escape hatch.
    dir.write(
        "spec/features/demo.feature",
        "Feature: Demo\n  @DEMO-01\n  Scenario: First\n  @DEMO-02\n  Scenario: Second\n",
    )?;
    assert!(check_gherkin_scenario_tag_parity(&dir.path).is_err());

    // Binding the tag in tests restores strict parity.
    dir.write(
        "crates/symbiote-demo/tests/demo_scenarios.rs",
        "/// Scenarios `@DEMO-01` and `@DEMO-02`.\n#[test]\nfn demo() {}\n",
    )?;
    assert_eq!(check_gherkin_scenario_tag_parity(&dir.path), Ok(()));

    // Orphaned test tag missing from `spec/features/` must fail.
    dir.write(
        "crates/symbiote-demo/tests/demo_scenarios.rs",
        "/// Scenarios `@DEMO-01`, `@DEMO-02`, and `@DEMO-99`.\n",
    )?;
    assert!(check_gherkin_scenario_tag_parity(&dir.path).is_err());

    // Duplicate tag declaration across feature files must fail.
    dir.write(
        "crates/symbiote-demo/tests/demo_scenarios.rs",
        "/// Scenarios `@DEMO-01` and `@DEMO-02`.\n#[test]\nfn demo() {}\n",
    )?;
    dir.write("spec/features/dup.feature", "Feature: Dup\n  @DEMO-01\n  Scenario: Copy\n")?;
    assert!(check_gherkin_scenario_tag_parity(&dir.path).is_err());

    Ok(())
}

#[test]
fn gherkin_scenario_tag_parity_requires_executable_test_binding() -> Result<(), String> {
    let dir = TempDir::new("gherkin-exec-binding")?;
    dir.write(
        "spec/features/demo.feature",
        "Feature: Demo\n  @DEMO-01\n  Scenario: Executable binding required\n",
    )?;

    // Negative fixtures: comments or non-test helpers must NOT satisfy binding.
    for (label, source) in [
        (
            "file-header inner doc comment right above test",
            "//! Covers `@DEMO-01`.\n#[test]\nfn demo_01() {}\n",
        ),
        (
            "blank-line-separated comment above test",
            "// Covers `@DEMO-01`.\n\n#[test]\nfn demo_01() {}\n",
        ),
        (
            "doc comment on non-test helper function",
            "/// Bound to `@DEMO-01`.\nfn helper() {}\n#[test]\nfn demo_01() { helper(); }\n",
        ),
        ("empty proptest macro without test fn", "proptest! {\n    // `@DEMO-01`\n}\n"),
    ] {
        dir.write("crates/symbiote-demo/tests/demo_scenarios.rs", source)?;
        let err = check_gherkin_scenario_tag_parity(&dir.path);
        assert!(
            err.as_ref().is_err_and(|m| m.contains("outside executable")),
            "expected non-executable binding rejection for {label}, got: {err:?}"
        );
    }

    // Positive fixtures: doc/line comment directly on #[test], inside #[test] body,
    // and on/inside executable proptest! invocations all satisfy binding.
    for (label, source) in [
        (
            "doc comment directly above #[test]",
            "/// Bound to `@DEMO-01`.\n#[test]\nfn demo_01() {}\n",
        ),
        (
            "line comment directly above #[test]",
            "// Bound to `@DEMO-01`.\n#[test]\nfn demo_01() {}\n",
        ),
        (
            "tag inside #[test] body",
            "#[test]\nfn demo_01() {\n    // Verifies `@DEMO-01`.\n    assert!(true);\n}\n",
        ),
        (
            "tag above executable proptest! block",
            "/// Bound to `@DEMO-01`.\nproptest! {\n    #[test]\n    fn prop_demo_01(x in 0u8..10) { assert!(x < 10); }\n}\n",
        ),
        (
            "tag inside executable proptest! block",
            "proptest! {\n    /// Bound to `@DEMO-01`.\n    #[test]\n    fn prop_demo_01(x in 0u8..10) { assert!(x < 10); }\n}\n",
        ),
    ] {
        dir.write("crates/symbiote-demo/tests/demo_scenarios.rs", source)?;
        assert_eq!(
            check_gherkin_scenario_tag_parity(&dir.path),
            Ok(()),
            "expected executable binding to pass for {label}"
        );
    }

    Ok(())
}

#[test]
fn workflow_pinning_ratchet_handles_structural_yaml_and_scopes_name_exemption() {
    let valid_composite = "\
name: Guard against ubuntu-latest
runs:
  using: composite
  steps:
    - name: Verify ubuntu-latest is blocked
      run: echo rust:latest
    - uses: >-
        actions/checkout@v7.0.1
";
    assert_eq!(super::find_workflow_pinning_violation(valid_composite), None);

    for (label, bad_yaml, expected) in [
        (
            "flow-sequence single-entry mapping uses",
            "jobs:\n  ci:\n    runs-on: ubuntu-24.04\n    steps: [uses: actions/checkout@main]\n",
            "floating ref",
        ),
        (
            "multiline flow sequence sharing opening bracket line",
            "jobs:\n  ci:\n    runs-on: ubuntu-24.04\n    steps: [{ uses: actions/checkout@main },\n    ]\n",
            "floating ref",
        ),
        (
            "multiline flow-sequence single-entry mapping",
            "jobs:\n  ci:\n    runs-on: ubuntu-24.04\n    steps: [uses: actions/checkout@main,\n      { uses: ./.github/actions/local }]\n",
            "floating ref",
        ),
        (
            "double-quoted line continuation container latest",
            "jobs:\n  ci:\n    runs-on: ubuntu-24.04\n    container: \"rust:la\\\n      test\"\n",
            "latest",
        ),
        (
            "double-quoted line continuation uses",
            "jobs:\n  ci:\n    runs-on: ubuntu-24.04\n    steps:\n      - uses: \"actions/checkout@\\\n          main\"\n",
            "floating ref",
        ),
        (
            "strategy matrix name list with ubuntu-latest",
            "jobs:\n  ci:\n    strategy:\n      matrix:\n        name: [ubuntu-latest]\n    runs-on: ${{ matrix.name }}\n",
            "latest",
        ),
        (
            "strategy matrix include name with ubuntu-latest",
            "jobs:\n  ci:\n    strategy:\n      matrix:\n        include:\n          - name: ubuntu-latest\n    runs-on: ${{ matrix.name }}\n",
            "latest",
        ),
        (
            "env name field with rust:latest",
            "jobs:\n  ci:\n    runs-on: ubuntu-24.04\n    env:\n      name: rust:latest\n",
            "latest",
        ),
        (
            "top-level name sequence with ubuntu-latest",
            "name: [ubuntu-latest]\njobs:\n  ci:\n    runs-on: ubuntu-24.04\n",
            "latest",
        ),
        (
            "yaml alias from exempt display name to runs-on",
            "jobs:\n  ci:\n    name: &runner ubuntu-latest\n    runs-on: *runner\n",
            "latest",
        ),
        (
            "yaml alias from exempt display name to uses",
            "jobs:\n  ci:\n    name: &act actions/checkout@main\n    runs-on: ubuntu-24.04\n    steps:\n      - uses: *act\n",
            "floating ref",
        ),
        (
            "yaml alias for uses key",
            "jobs:\n  ci:\n    name: &k uses\n    runs-on: ubuntu-24.04\n    steps:\n      - *k : actions/checkout@main\n",
            "floating ref",
        ),
        ("malformed yaml fails closed", "jobs: [unclosed\n", "invalid workflow YAML"),
    ] {
        let violation = super::find_workflow_pinning_violation(bad_yaml);
        assert!(
            violation.as_ref().is_some_and(|msg| msg.contains(expected)),
            "case `{label}` expected violation containing `{expected}`, got: {violation:?}"
        );
    }
}

fn sample_verin_lockfile(rev: &str) -> String {
    let src = format!("git+https://github.com/dkubb/verin.git?rev={rev}#{rev}");
    format!(
        "version = 4\n\n[[package]]\nname = \"verin\"\nversion = \"0.0.0\"\nsource = \"{src}\"\n\n[[package]]\nname = \"verin-core\"\nversion = \"0.0.0\"\nsource = \"{src}\"\n\n[[package]]\nname = \"verin-macros\"\nversion = \"0.0.0\"\nsource = \"{src}\"\n\n[[package]]\nname = \"verin-macros-impl\"\nversion = \"0.0.0\"\nsource = \"{src}\"\n"
    )
}

#[test]
fn verin_pin_parity_enforces_root_xtask_members_and_docs() -> Result<(), String> {
    const REV: &str = "125026ed390ff25d6d20344377719a699ed61cb8";
    const OTHER_REV: &str = "125026ed390ff25d6d20344377719a699ed61cb9";
    let root_ok = format!(
        "[workspace]\nmembers = [\"crates/*\", \"apps/*\"]\nexclude = [\"xtask\", \".tools\"]\n\n[workspace.dependencies]\nverin = {{ git = \"https://github.com/dkubb/verin.git\", rev = \"{REV}\", default-features = false }}\n"
    );
    let xtask_ok = format!(
        "[package]\nname = \"xtask\"\n[dependencies]\nverin = {{ git = \"https://github.com/dkubb/verin.git\", rev = \"{REV}\", default-features = false }}\n"
    );
    let crate_ok = "[package]\nname = \"symbiote-petri\"\n[dependencies]\nverin = { workspace = true, features = [\"serde\"] }\n";
    let docs_ok = format!("# Verification\n\n- `https://github.com/dkubb/verin.git` rev `{REV}`\n");

    let dir = TempDir::new("verin-pin-parity")?;
    dir.write("Cargo.toml", &root_ok)?;
    dir.write("xtask/Cargo.toml", &xtask_ok)?;
    dir.write("crates/symbiote-petri/Cargo.toml", crate_ok)?;
    dir.write(
        "apps/symbiote/Cargo.toml",
        "[package]\nname = \"symbiote\"\n[dependencies]\nverin = { workspace = true }\n",
    )?;
    dir.write("docs/verification.md", &docs_ok)?;
    dir.write("docs/verin-feature-requests.md", &docs_ok)?;
    dir.write("Cargo.lock", &sample_verin_lockfile(REV))?;
    dir.write("xtask/Cargo.lock", &sample_verin_lockfile(REV))?;
    assert_eq!(super::check_verin_pin_parity(&dir.path), Ok(()));

    // 7-char short SHA prefix alone in docs/verification.md must NOT pass.
    dir.write(
        "docs/verification.md",
        "# Verification\n\n- `https://github.com/dkubb/verin.git` rev `125026e`\n",
    )?;
    let short_doc_err = super::check_verin_pin_parity(&dir.path)
        .err()
        .ok_or_else(|| "expected short SHA in docs/verification.md to fail".to_owned())?;
    assert!(
        short_doc_err.contains("exact pinned `verin` rev"),
        "unexpected error: {short_doc_err}"
    );

    // 40-char SHA sharing the 7-char prefix but differing at the end must NOT pass.
    dir.write(
        "docs/verification.md",
        &format!("# Verification\n\n- `https://github.com/dkubb/verin.git` rev `{OTHER_REV}`\n"),
    )?;
    assert!(super::check_verin_pin_parity(&dir.path).is_err());

    // Legacy `.tools/verin-pin` in docs must fail even if URL and rev are present.
    dir.write(
        "docs/verification.md",
        &format!(
            "# Verification\n\n- `.tools/verin-pin` `https://github.com/dkubb/verin.git` `{REV}`\n"
        ),
    )?;
    assert!(super::check_verin_pin_parity(&dir.path).is_err());
    dir.write("docs/verification.md", &docs_ok)?;

    // Mismatched xtask rev or extra Verin family dependency in xtask must fail.
    for (bad_xtask, expected_err) in [
        (
            format!(
                "[package]\nname = \"xtask\"\n[dependencies]\nverin = {{ git = \"https://github.com/dkubb/verin.git\", rev = \"{OTHER_REV}\", default-features = false }}\n"
            ),
            "pins `verin` rev",
        ),
        (
            format!(
                "[package]\nname = \"xtask\"\n[dependencies]\nverin = {{ git = \"https://github.com/dkubb/verin.git\", rev = \"{REV}\", default-features = false }}\nverin-core = {{ git = \"https://github.com/dkubb/verin\", branch = \"main\" }}\n"
            ),
            "duplicate `verin` dependency `verin-core`",
        ),
    ] {
        dir.write("xtask/Cargo.toml", &bad_xtask)?;
        let err = super::check_verin_pin_parity(&dir.path)
            .err()
            .ok_or_else(|| format!("expected failure for xtask manifest:\n{bad_xtask}"))?;
        assert!(
            err.contains(expected_err),
            "expected error containing `{expected_err}`, got: {err}"
        );
    }
    dir.write("xtask/Cargo.toml", &xtask_ok)?;

    // Duplicate inline pin or renamed package in a workspace crate must fail.
    for bad_member in [
            format!(
                "[package]\nname = \"symbiote-petri\"\n[dependencies]\nverin = {{ git = \"https://github.com/dkubb/verin.git\", rev = \"{REV}\", default-features = false }}\n"
            ),
            "[package]\nname = \"symbiote-petri\"\n[dependencies]\nverin = { path = \"../../../symbiote-2026-dec/.tools/verin-pin\", default-features = false }\n".to_owned(),
            "[package]\nname = \"symbiote-petri\"\n[dependencies]\nv = { package = \"verin\", workspace = true }\n".to_owned(),
            "[package]\nname = \"symbiote-petri\"\n[dependencies]\nverin = { workspace = true, default-features = true }\n".to_owned(),
            "[package]\nname = \"symbiote-petri\"\n[dependencies]\nverin = { workspace = true }\nverin-core = { git = \"https://github.com/dkubb/verin\", branch = \"main\" }\n".to_owned(),
            "[package]\nname = \"symbiote-petri\"\n[dependencies]\nverin = { workspace = true }\nverin-core = { path = \"../local-verin-core\" }\n".to_owned(),
            "[package]\nname = \"symbiote-petri\"\n[dependencies]\nverin = { workspace = true }\nvm = { package = \"verin-macros\", path = \"../local-verin-macros\" }\n".to_owned(),
            "[package]\nname = \"symbiote-petri\"\n[dependencies]\nverin = { workspace = true }\nvmi = { package = \"verin-macros-impl\", git = \"https://github.com/dkubb/verin\" }\n".to_owned(),
        ] {
            dir.write("crates/symbiote-petri/Cargo.toml", &bad_member)?;
            assert!(
                super::check_verin_pin_parity(&dir.path).is_err(),
                "expected failure for member manifest:\n{bad_member}"
            );
        }
    dir.write("crates/symbiote-petri/Cargo.toml", crate_ok)?;

    // Legacy marker in root Cargo.toml or branch/default-features violations must fail
    // with their specific diagnostic rather than an incidental mismatch.
    for (bad_root, expected_err) in [
        (
            format!(
                "[workspace]\nmembers = [\"crates/*\", \"apps/*\"]\nexclude = [\"xtask\", \".tools/verin-pin\"]\n[workspace.dependencies]\nverin = {{ git = \"https://github.com/dkubb/verin.git\", rev = \"{REV}\", default-features = false }}\n"
            ),
            "forbidden legacy path marker",
        ),
        (
            format!(
                "[workspace]\nmembers = [\"crates/*\", \"apps/*\"]\n[workspace.dependencies]\nverin = {{ git = \"https://github.com/dkubb/verin.git\", rev = \"{REV}\", branch = \"main\", default-features = false }}\n"
            ),
            "must not set `branch`",
        ),
        (
            format!(
                "[workspace]\nmembers = [\"crates/*\", \"apps/*\"]\n[workspace.dependencies]\nverin = {{ git = \"https://github.com/dkubb/verin.git\", rev = \"{REV}\" }}\n"
            ),
            "default-features = false",
        ),
        (
            format!(
                "[workspace]\nmembers = [\"crates/*\", \"apps/*\"]\n[workspace.dependencies]\nverin = {{ git = \"https://github.com/dkubb/verin.git\", rev = \"{REV}\", default-features = false }}\nverin-core = {{ git = \"https://github.com/dkubb/verin\", branch = \"main\" }}\n"
            ),
            "duplicate `verin` workspace dependency `verin-core`",
        ),
    ] {
        dir.write("Cargo.toml", &bad_root)?;
        let err = super::check_verin_pin_parity(&dir.path)
            .err()
            .ok_or_else(|| format!("expected failure for root manifest:\n{bad_root}"))?;
        assert!(
            err.contains(expected_err),
            "expected error containing `{expected_err}` for root manifest:\n{bad_root}\ngot: {err}"
        );
    }

    // Short SHA must fail specifically on 40-char SHA validation even when root,
    // xtask, and docs all agree on the same short SHA.
    dir.write(
            "Cargo.toml",
            "[workspace]\nmembers = [\"crates/*\", \"apps/*\"]\n[workspace.dependencies]\nverin = { git = \"https://github.com/dkubb/verin.git\", rev = \"125026e\", default-features = false }\n",
        )?;
    dir.write(
            "xtask/Cargo.toml",
            "[package]\nname = \"xtask\"\n[dependencies]\nverin = { git = \"https://github.com/dkubb/verin.git\", rev = \"125026e\", default-features = false }\n",
        )?;
    dir.write(
        "docs/verification.md",
        "# Verification\n\n- `https://github.com/dkubb/verin.git` rev `125026e`\n",
    )?;
    dir.write(
        "docs/verin-feature-requests.md",
        "# Requests\n\n- `https://github.com/dkubb/verin.git` rev `125026e`\n",
    )?;
    dir.write("Cargo.lock", &sample_verin_lockfile("125026e"))?;
    dir.write("xtask/Cargo.lock", &sample_verin_lockfile("125026e"))?;
    let short_err = super::check_verin_pin_parity(&dir.path)
        .err()
        .ok_or_else(|| "expected short SHA to fail 40-char validation".to_owned())?;
    assert!(
        short_err.contains("must be a 40-char lowercase git SHA"),
        "expected 40-char SHA validation error, got: {short_err}"
    );

    Ok(())
}

#[test]
fn verin_pin_parity_rejects_cargo_patch_and_replace_overrides() -> Result<(), String> {
    const REV: &str = "125026ed390ff25d6d20344377719a699ed61cb8";
    let root_ok = format!(
        "[workspace]\nmembers = [\"crates/*\"]\nexclude = [\"xtask\"]\n\n[workspace.dependencies]\nverin = {{ git = \"https://github.com/dkubb/verin.git\", rev = \"{REV}\", default-features = false }}\n"
    );
    let xtask_ok = format!(
        "[package]\nname = \"xtask\"\n[dependencies]\nverin = {{ git = \"https://github.com/dkubb/verin.git\", rev = \"{REV}\", default-features = false }}\n"
    );

    let dir = TempDir::new("verin-pin-patch-overrides")?;
    dir.write("Cargo.toml", &root_ok)?;
    dir.write("xtask/Cargo.toml", &xtask_ok)?;
    dir.write(
        "crates/symbiote-petri/Cargo.toml",
        "[package]\nname = \"symbiote-petri\"\n[dependencies]\nverin = { workspace = true }\n",
    )?;
    dir.write(
        "docs/verification.md",
        &format!("# Verification\n\n- `https://github.com/dkubb/verin.git` rev `{REV}`\n"),
    )?;
    dir.write(
        "docs/verin-feature-requests.md",
        &format!("# Requests\n\n- `https://github.com/dkubb/verin.git` rev `{REV}`\n"),
    )?;
    dir.write("Cargo.lock", &sample_verin_lockfile(REV))?;
    dir.write("xtask/Cargo.lock", &sample_verin_lockfile(REV))?;
    assert_eq!(super::check_verin_pin_parity(&dir.path), Ok(()));

    // Unrelated `[patch.crates-io]` override must still be allowed.
    dir.write(
        "Cargo.toml",
        &format!("{root_ok}\n[patch.crates-io]\nserde = {{ path = \"../local-serde\" }}\n"),
    )?;
    assert_eq!(super::check_verin_pin_parity(&dir.path), Ok(()));

    for (label, patch_block, expected_err) in [
        (
            "root patch on canonical verin git url",
            "[patch.\"https://github.com/dkubb/verin.git\"]\nverin = { path = \"../vs-next\" }\n",
            "forbids `[patch.",
        ),
        (
            "root patch on verin git url without .git",
            "[patch.\"https://github.com/dkubb/verin\"]\nverin-core = { path = \"../vs-next/crates/verin-core\" }\n",
            "forbids `[patch.",
        ),
        (
            "root patch.crates-io targeting verin-core",
            "[patch.crates-io]\nverin-core = { path = \"../vs-next/crates/verin-core\" }\n",
            "forbids `[patch.",
        ),
        (
            "root patch.crates-io renamed verin-macros",
            "[patch.crates-io]\nvm = { package = \"verin-macros\", path = \"../local\" }\n",
            "forbids `[patch.",
        ),
        (
            "root patch.crates-io redirecting to dkubb/verin branch",
            "[patch.crates-io]\nfoo = { git = \"https://github.com/dkubb/verin\", branch = \"main\" }\n",
            "forbids `[patch.",
        ),
        (
            "root legacy replace targeting verin",
            "[replace]\n\"verin:0.0.0\" = { path = \"../vs-next\" }\n",
            "forbids `[replace]`",
        ),
    ] {
        dir.write("Cargo.toml", &format!("{root_ok}\n{patch_block}"))?;
        let err = super::check_verin_pin_parity(&dir.path)
            .err()
            .ok_or_else(|| format!("expected override failure for `{label}`"))?;
        assert!(err.contains(expected_err), "case `{label}` expected `{expected_err}`, got: {err}");
    }
    dir.write("Cargo.toml", &root_ok)?;

    // xtask `[patch]` targeting Verin must also fail.
    dir.write(
            "xtask/Cargo.toml",
            &format!(
                "{xtask_ok}\n[patch.\"https://github.com/dkubb/verin.git\"]\nverin = {{ path = \"../vs-next\" }}\n"
            ),
        )?;
    let xtask_err = super::check_verin_pin_parity(&dir.path)
        .err()
        .ok_or_else(|| "expected xtask patch override to fail".to_owned())?;
    assert!(xtask_err.contains("forbids `[patch."), "unexpected error: {xtask_err}");
    Ok(())
}

#[test]
fn verin_pin_parity_verifies_root_and_xtask_lockfiles() -> Result<(), String> {
    const REV: &str = "125026ed390ff25d6d20344377719a699ed61cb8";
    const OTHER_REV: &str = "125026ed390ff25d6d20344377719a699ed61cb9";
    let root_ok = format!(
        "[workspace]\nmembers = [\"crates/*\"]\nexclude = [\"xtask\"]\n\n[workspace.dependencies]\nverin = {{ git = \"https://github.com/dkubb/verin.git\", rev = \"{REV}\", default-features = false }}\n"
    );
    let xtask_ok = format!(
        "[package]\nname = \"xtask\"\n[dependencies]\nverin = {{ git = \"https://github.com/dkubb/verin.git\", rev = \"{REV}\", default-features = false }}\n"
    );
    let lock_ok = sample_verin_lockfile(REV);

    let dir = TempDir::new("verin-pin-lockfiles")?;
    dir.write("Cargo.toml", &root_ok)?;
    dir.write("xtask/Cargo.toml", &xtask_ok)?;
    dir.write(
        "crates/symbiote-petri/Cargo.toml",
        "[package]\nname = \"symbiote-petri\"\n[dependencies]\nverin = { workspace = true }\n",
    )?;
    dir.write(
        "docs/verification.md",
        &format!("# Verification\n\n- `https://github.com/dkubb/verin.git` rev `{REV}`\n"),
    )?;
    dir.write(
        "docs/verin-feature-requests.md",
        &format!("# Requests\n\n- `https://github.com/dkubb/verin.git` rev `{REV}`\n"),
    )?;
    dir.write("Cargo.lock", &lock_ok)?;
    dir.write("xtask/Cargo.lock", &lock_ok)?;
    assert_eq!(super::check_verin_pin_parity(&dir.path), Ok(()));

    for lock_rel in ["Cargo.lock", "xtask/Cargo.lock"] {
        for (label, bad_lock, expected_err) in [
            (
                "local path without source",
                "version = 4\n\n[[package]]\nname = \"verin\"\nversion = \"0.0.0\"\n".to_owned(),
                "local path / missing source",
            ),
            ("drifted rev", sample_verin_lockfile(OTHER_REV), "instead of"),
            (
                "branch source instead of rev",
                format!(
                    "version = 4\n\n[[package]]\nname = \"verin\"\nversion = \"0.0.0\"\nsource = \"git+https://github.com/dkubb/verin.git?branch=main#{REV}\"\n"
                ),
                "instead of",
            ),
            (
                "url missing .git suffix",
                format!(
                    "version = 4\n\n[[package]]\nname = \"verin\"\nversion = \"0.0.0\"\nsource = \"git+https://github.com/dkubb/verin?rev={REV}#{REV}\"\n"
                ),
                "instead of",
            ),
            (
                "extra verin-core from local path",
                format!("{lock_ok}\n[[package]]\nname = \"verin-core\"\nversion = \"0.0.1\"\n"),
                "resolves `verin-core`",
            ),
            (
                "missing verin entry",
                "version = 4\n\n[[package]]\nname = \"serde\"\nversion = \"1.0.0\"\n".to_owned(),
                "does not contain a resolved `verin` package entry",
            ),
        ] {
            dir.write(lock_rel, &bad_lock)?;
            let err = super::check_verin_pin_parity(&dir.path)
                .err()
                .ok_or_else(|| format!("expected `{lock_rel}` failure for `{label}`"))?;
            assert!(
                err.contains(expected_err),
                "`{lock_rel}` case `{label}` expected `{expected_err}`, got: {err}"
            );
        }
        dir.write(lock_rel, &lock_ok)?;
    }

    // Missing lockfile itself must fail closed.
    fs::remove_file(dir.path.join("xtask/Cargo.lock"))
        .map_err(|err| format!("failed to remove xtask/Cargo.lock: {err}"))?;
    let missing_err = super::check_verin_pin_parity(&dir.path)
        .err()
        .ok_or_else(|| "expected missing xtask/Cargo.lock to fail".to_owned())?;
    assert!(missing_err.contains("xtask/Cargo.lock"), "unexpected error: {missing_err}");
    Ok(())
}

#[test]
fn verin_pin_parity_validates_both_docs_independently() -> Result<(), String> {
    const REV: &str = "125026ed390ff25d6d20344377719a699ed61cb8";
    const OTHER_REV: &str = "125026ed390ff25d6d20344377719a699ed61cb9";
    let root_ok = format!(
        "[workspace]\nmembers = [\"crates/*\"]\nexclude = [\"xtask\"]\n\n[workspace.dependencies]\nverin = {{ git = \"https://github.com/dkubb/verin.git\", rev = \"{REV}\", default-features = false }}\n"
    );
    let xtask_ok = format!(
        "[package]\nname = \"xtask\"\n[dependencies]\nverin = {{ git = \"https://github.com/dkubb/verin.git\", rev = \"{REV}\", default-features = false }}\n"
    );
    let doc_ok = format!("# Pin\n\n- `https://github.com/dkubb/verin.git` rev `{REV}`\n");

    let dir = TempDir::new("verin-pin-docs-independent")?;
    dir.write("Cargo.toml", &root_ok)?;
    dir.write("xtask/Cargo.toml", &xtask_ok)?;
    dir.write(
        "crates/symbiote-petri/Cargo.toml",
        "[package]\nname = \"symbiote-petri\"\n[dependencies]\nverin = { workspace = true }\n",
    )?;
    dir.write("Cargo.lock", &sample_verin_lockfile(REV))?;
    dir.write("xtask/Cargo.lock", &sample_verin_lockfile(REV))?;
    dir.write("docs/verification.md", &doc_ok)?;
    dir.write("docs/verin-feature-requests.md", &doc_ok)?;
    assert_eq!(super::check_verin_pin_parity(&dir.path), Ok(()));

    for doc_rel in ["docs/verification.md", "docs/verin-feature-requests.md"] {
        for (label, bad_doc, expected_err) in [
            (
                "stale 40-char rev",
                format!("# Pin\n\n- `https://github.com/dkubb/verin.git` rev `{OTHER_REV}`\n"),
                "exact pinned `verin` rev",
            ),
            (
                "missing rev",
                "# Pin\n\n- `https://github.com/dkubb/verin.git`\n".to_owned(),
                "exact pinned `verin` rev",
            ),
            (
                "missing git url",
                format!("# Pin\n\n- rev `{REV}`\n"),
                "must reference `https://github.com/dkubb/verin.git`",
            ),
            (
                "legacy .tools/verin-pin marker",
                format!(
                    "# Pin\n\n- `.tools/verin-pin` `https://github.com/dkubb/verin.git` `{REV}`\n"
                ),
                "legacy `.tools/verin-pin`",
            ),
        ] {
            dir.write(doc_rel, &bad_doc)?;
            let err = super::check_verin_pin_parity(&dir.path)
                .err()
                .ok_or_else(|| format!("expected `{doc_rel}` failure for `{label}`"))?;
            assert!(
                err.contains(doc_rel) && err.contains(expected_err),
                "`{doc_rel}` case `{label}` expected `{doc_rel}` and `{expected_err}`, got: {err}"
            );
        }

        fs::remove_file(dir.path.join(doc_rel))
            .map_err(|err| format!("failed to remove `{doc_rel}`: {err}"))?;
        let missing_err = super::check_verin_pin_parity(&dir.path)
            .err()
            .ok_or_else(|| format!("expected missing `{doc_rel}` to fail"))?;
        assert!(
            missing_err.contains(doc_rel),
            "missing `{doc_rel}` error should name file, got: {missing_err}"
        );

        dir.write(doc_rel, &doc_ok)?;
        assert_eq!(super::check_verin_pin_parity(&dir.path), Ok(()));
    }

    Ok(())
}

#[test]
fn public_trait_manifest_is_sorted_and_unique() {
    for pair in super::PUBLIC_TRAIT_MANIFEST.windows(2) {
        let a = (pair[0].crate_name, pair[0].trait_name);
        let b = (pair[1].crate_name, pair[1].trait_name);
        assert!(a < b, "PUBLIC_TRAIT_MANIFEST unsorted or duplicate: `{a:?}` >= `{b:?}`");
    }
}

#[test]
fn port_parity_rejects_unclassified_pub_trait_and_stale_manifest_entry() -> Result<(), String> {
    let dir = TempDir::new("port-parity-manifest")?;
    dir.write("crates/demo-rt/Cargo.toml", "[package]\nname = \"demo-rt\"\n")?;
    dir.write(
            "crates/demo-rt/src/lib.rs",
            "pub trait ClockPort {}\npub trait PureDomain {}\n#[cfg(test)]\npub trait TestOnlyTrait {}\n",
        )?;
    dir.write("crates/symbiote-sim/Cargo.toml", "[package]\nname = \"symbiote-sim\"\n")?;
    dir.write(
        "crates/symbiote-sim/src/lib.rs",
        "use demo_rt::ClockPort;\nstruct SimClock;\nimpl ClockPort for SimClock {}\n",
    )?;

    let valid_manifest = [
        super::PublicTraitManifestEntry {
            crate_name: "demo-rt",
            trait_name: "ClockPort",
            kind: super::PublicTraitKind::Port,
        },
        super::PublicTraitManifestEntry {
            crate_name: "demo-rt",
            trait_name: "PureDomain",
            kind: super::PublicTraitKind::DomainTrait,
        },
    ];
    assert_eq!(super::check_port_parity_with(&dir.path, &valid_manifest), Ok(()));

    // Adding a new unclassified `pub trait` must fail loudly.
    dir.write(
        "crates/demo-rt/src/lib.rs",
        "pub trait ClockPort {}\npub trait PureDomain {}\npub trait SneakyPort {}\n",
    )?;
    let unclassified_err = super::check_port_parity_with(&dir.path, &valid_manifest)
        .err()
        .ok_or_else(|| "expected unclassified pub trait to fail".to_owned())?;
    assert!(
        unclassified_err.contains("SneakyPort") && unclassified_err.contains("unclassified"),
        "unexpected error: {unclassified_err}"
    );

    // Removing a trait declared in the manifest must fail as a stale entry.
    dir.write("crates/demo-rt/src/lib.rs", "pub trait ClockPort {}\n")?;
    let stale_err = super::check_port_parity_with(&dir.path, &valid_manifest)
        .err()
        .ok_or_else(|| "expected stale manifest entry to fail".to_owned())?;
    assert!(
        stale_err.contains("PureDomain") && stale_err.contains("stale"),
        "unexpected error: {stale_err}"
    );

    // Also detect `pub trait` declarations brought in via `include!()`.
    dir.write("crates/demo-rt/src/extra.inc", "pub trait IncludedPort {}\n")?;
    dir.write(
        "crates/demo-rt/src/lib.rs",
        "pub trait ClockPort {}\npub trait PureDomain {}\ninclude!(\"extra.inc\");\n",
    )?;
    let inc_err = super::check_port_parity_with(&dir.path, &valid_manifest)
        .err()
        .ok_or_else(|| "expected included pub trait to fail".to_owned())?;
    assert!(inc_err.contains("IncludedPort"), "unexpected error: {inc_err}");

    Ok(())
}

#[test]
fn port_parity_rejects_missing_or_shadowed_sim_impl_and_accepts_aliases() -> Result<(), String> {
    let dir = TempDir::new("port-parity-sim-impls")?;
    dir.write("crates/demo-rt/Cargo.toml", "[package]\nname = \"demo-rt\"\n")?;
    dir.write(
        "crates/demo-rt/src/lib.rs",
        "pub trait ClockPort {}\npub trait StoragePort {}\npub trait TransportPort {}\n",
    )?;
    dir.write("crates/symbiote-sim/Cargo.toml", "[package]\nname = \"symbiote-sim\"\n")?;

    let manifest = [
        super::PublicTraitManifestEntry {
            crate_name: "demo-rt",
            trait_name: "ClockPort",
            kind: super::PublicTraitKind::Port,
        },
        super::PublicTraitManifestEntry {
            crate_name: "demo-rt",
            trait_name: "StoragePort",
            kind: super::PublicTraitKind::Port,
        },
        super::PublicTraitManifestEntry {
            crate_name: "demo-rt",
            trait_name: "TransportPort",
            kind: super::PublicTraitKind::Port,
        },
    ];

    // Local shadowing trait (including alongside `use demo_rt::*;`) and `#[cfg(test)]` impl
    // must NOT satisfy parity.
    dir.write(
        "crates/symbiote-sim/src/lib.rs",
        concat!(
            "use demo_rt::*;\n",
            "trait ClockPort {}\n",
            "struct FakeClock;\n",
            "impl ClockPort for FakeClock {}\n",
            "mod shadowed_super {\n",
            "    use super::*;\n",
            "    trait TransportPort {}\n",
            "    struct LocalTransport;\n",
            "    impl TransportPort for LocalTransport {}\n",
            "}\n",
            "#[cfg(test)]\n",
            "mod tests {\n",
            "    use demo_rt::StoragePort;\n",
            "    struct TestStore;\n",
            "    impl StoragePort for TestStore {}\n",
            "}\n",
        ),
    )?;
    let missing_err = super::check_port_parity_with(&dir.path, &manifest)
        .err()
        .ok_or_else(|| "expected missing sim port impls to fail".to_owned())?;
    assert!(
        missing_err.contains("demo-rt::ClockPort")
            && missing_err.contains("demo-rt::StoragePort")
            && missing_err.contains("demo-rt::TransportPort"),
        "unexpected error: {missing_err}"
    );

    // Path-qualified, renamed-trait alias, and aliased-crate `impl` blocks must all pass.
    dir.write(
        "crates/symbiote-sim/src/lib.rs",
        concat!(
            "use demo_rt::ClockPort as SimClockTrait;\n",
            "use demo_rt as rt;\n",
            "struct SimClock;\n",
            "impl SimClockTrait for SimClock {}\n",
            "struct SimStore;\n",
            "impl rt::StoragePort for SimStore {}\n",
            "include!(\"transport_impl.inc\");\n",
        ),
    )?;
    dir.write(
        "crates/symbiote-sim/src/transport_impl.inc",
        "struct SimTransport;\nimpl ::demo_rt::TransportPort for SimTransport {}\n",
    )?;
    assert_eq!(super::check_port_parity_with(&dir.path, &manifest), Ok(()));
    Ok(())
}

#[test]
fn port_parity_ignores_disconnected_and_test_only_included_or_inner_cfg_files() -> Result<(), String>
{
    let dir = TempDir::new("port-parity-reachability")?;
    dir.write("crates/demo-rt/Cargo.toml", "[package]\nname = \"demo-rt\"\n")?;
    dir.write("crates/demo-rt/src/lib.rs", "pub trait ClockPort {}\n")?;
    // Disconnected file in `demo-rt/src/` must not trigger an unclassified pub trait error.
    dir.write("crates/demo-rt/src/orphan.rs", "pub trait OrphanTrait {}\n")?;
    // Inner `#![cfg(test)]` module must not register a production trait.
    dir.write(
        "crates/demo-rt/src/lib.rs",
        "pub trait ClockPort {}\nmod test_only;\n#[cfg(test)]\nmod test_parent;\n",
    )?;
    dir.write("crates/demo-rt/src/test_only.rs", "#![cfg(test)]\npub trait InnerCfgTrait {}\n")?;
    dir.write("crates/demo-rt/src/test_parent.rs", "mod nested_test;\n")?;
    dir.write("crates/demo-rt/src/test_parent/nested_test.rs", "pub trait NestedTestTrait {}\n")?;

    dir.write("crates/symbiote-sim/Cargo.toml", "[package]\nname = \"symbiote-sim\"\n")?;
    // `#[cfg(test)] include!("test_clock.rs");` and disconnected `orphan_clock.rs` must NOT satisfy parity.
    dir.write(
        "crates/symbiote-sim/src/lib.rs",
        "#[cfg(test)]\ninclude!(\"test_clock.rs\");\nmod inner_test_clock;\n",
    )?;
    dir.write(
        "crates/symbiote-sim/src/test_clock.rs",
        "struct FakeClock;\nimpl demo_rt::ClockPort for FakeClock {}\n",
    )?;
    dir.write(
        "crates/symbiote-sim/src/orphan_clock.rs",
        "struct OrphanClock;\nimpl demo_rt::ClockPort for OrphanClock {}\n",
    )?;
    dir.write(
        "crates/symbiote-sim/src/inner_test_clock.rs",
        "#![cfg(test)]\nstruct InnerClock;\nimpl demo_rt::ClockPort for InnerClock {}\n",
    )?;

    let manifest = [super::PublicTraitManifestEntry {
        crate_name: "demo-rt",
        trait_name: "ClockPort",
        kind: super::PublicTraitKind::Port,
    }];
    let err = super::check_port_parity_with(&dir.path, &manifest)
        .err()
        .ok_or_else(|| "expected test-only and disconnected sim files to fail parity".to_owned())?;
    assert!(err.contains("demo-rt::ClockPort"), "unexpected error: {err}");

    // Out-of-line `mod child;` must inherit parent `use` alias for `use super::RealPort;`.
    dir.write(
        "crates/symbiote-sim/src/lib.rs",
        "use demo_rt::ClockPort as RealPort;\nmod child;\n",
    )?;
    dir.write(
        "crates/symbiote-sim/src/child.rs",
        "use super::RealPort;\nstruct ChildClock;\nimpl RealPort for ChildClock {}\n",
    )?;
    assert_eq!(super::check_port_parity_with(&dir.path, &manifest), Ok(()));
    Ok(())
}

#[test]
fn port_parity_handles_cfg_any_cfg_attr_concat_literals_and_macro_rules_fail_closed()
-> Result<(), String> {
    let dir = TempDir::new("port-parity-cfg-and-include")?;
    dir.write("crates/demo-rt/Cargo.toml", "[package]\nname = \"demo-rt\"\n")?;
    dir.write("crates/demo-rt/src/lib.rs", "pub trait ClockPort {}\n")?;
    dir.write("crates/symbiote-sim/Cargo.toml", "[package]\nname = \"symbiote-sim\"\n")?;
    let manifest = [super::PublicTraitManifestEntry {
        crate_name: "demo-rt",
        trait_name: "ClockPort",
        kind: super::PublicTraitKind::Port,
    }];

    // `#[cfg(any())]` and `#[cfg_attr(all(), cfg(test))]` must NOT credit production parity.
    dir.write(
        "crates/symbiote-sim/src/lib.rs",
        concat!(
            "#[cfg(any())]\n",
            "impl demo_rt::ClockPort for () {}\n",
            "#[cfg_attr(all(), cfg(test))]\n",
            "impl demo_rt::ClockPort for u8 {}\n",
            "#[cfg_attr(not(test), cfg_attr(all(), cfg(any())))]\n",
            "impl demo_rt::ClockPort for u16 {}\n",
        ),
    )?;
    let cfg_err = super::check_port_parity_with(&dir.path, &manifest)
        .err()
        .ok_or_else(|| "expected cfg(any()) and cfg_attr(all(), cfg(test)) to fail".to_owned())?;
    assert!(cfg_err.contains("demo-rt::ClockPort"), "unexpected error: {cfg_err}");

    // Valid sim impl for the remaining trait-discovery checks.
    dir.write(
        "crates/symbiote-sim/src/lib.rs",
        "struct SimClock;\nimpl demo_rt::ClockPort for SimClock {}\n",
    )?;

    // Numeric/char/bool literals inside `include!(concat!(...))` must be discovered.
    dir.write("crates/demo-rt/src/ports1xtrue.inc", "pub trait ConcatPort {}\n")?;
    dir.write(
        "crates/demo-rt/src/lib.rs",
        "pub trait ClockPort {}\ninclude!(concat!(\"ports\", 1, 'x', true, \".inc\"));\n",
    )?;
    let concat_err = super::check_port_parity_with(&dir.path, &manifest)
        .err()
        .ok_or_else(|| "expected concat literal include pub trait to fail".to_owned())?;
    assert!(concat_err.contains("ConcatPort"), "unexpected error: {concat_err}");

    // `#[cfg_attr(feature = "alternate", path = "alternate.inc")] mod ports;` must be discovered.
    dir.write("crates/demo-rt/src/ports.rs", "pub trait ClockPort {}\n")?;
    dir.write("crates/demo-rt/src/alternate.inc", "pub trait AlternatePort {}\n")?;
    dir.write(
        "crates/demo-rt/src/lib.rs",
        "#[cfg_attr(feature = \"alternate\", path = \"alternate.inc\")]\nmod ports;\n",
    )?;
    let alt_err = super::check_port_parity_with(&dir.path, &manifest)
        .err()
        .ok_or_else(|| "expected cfg_attr path alternate module pub trait to fail".to_owned())?;
    assert!(alt_err.contains("AlternatePort"), "unexpected error: {alt_err}");

    // Unsupported `include!` expression must fail closed.
    dir.write(
        "crates/demo-rt/src/lib.rs",
        "pub trait ClockPort {}\ninclude!(env!(\"OUT_DIR\"));\n",
    )?;
    let inc_err = super::check_port_parity_with(&dir.path, &manifest)
        .err()
        .ok_or_else(|| "expected unsupported include! to fail closed".to_owned())?;
    assert!(inc_err.contains("unsupported `include!`"), "unexpected error: {inc_err}");

    // `macro_rules!` generating a `pub trait` must fail closed.
    dir.write(
        "crates/demo-rt/src/lib.rs",
        concat!(
            "pub trait ClockPort {}\n",
            "macro_rules! mk_port { () => { pub trait HiddenPort {} }; }\n",
            "mk_port!();\n",
        ),
    )?;
    let mac_err = super::check_port_parity_with(&dir.path, &manifest)
        .err()
        .ok_or_else(|| "expected macro_rules! trait generator to fail closed".to_owned())?;
    assert!(
        mac_err.contains("unsupported item macro invocation `mk_port!`"),
        "unexpected error: {mac_err}"
    );

    Ok(())
}

#[test]
fn port_parity_rejects_duplicate_pub_trait_names_and_requires_exact_module_path()
-> Result<(), String> {
    let dir = TempDir::new("port-parity-module-identity")?;
    dir.write("crates/demo-rt/Cargo.toml", "[package]\nname = \"demo-rt\"\n")?;
    dir.write("crates/symbiote-sim/Cargo.toml", "[package]\nname = \"symbiote-sim\"\n")?;
    let manifest = [super::PublicTraitManifestEntry {
        crate_name: "demo-rt",
        trait_name: "ClockPort",
        kind: super::PublicTraitKind::Port,
    }];

    // Two distinct `pub trait ClockPort` declarations across modules must NOT collapse.
    dir.write(
        "crates/demo-rt/src/lib.rs",
        "pub trait ClockPort {}\npub mod v2 {\n    pub trait ClockPort {}\n}\n",
    )?;
    dir.write(
        "crates/symbiote-sim/src/lib.rs",
        "struct SimClock;\nimpl demo_rt::ClockPort for SimClock {}\n",
    )?;
    let dup_err = super::check_port_parity_with(&dir.path, &manifest)
        .err()
        .ok_or_else(|| "expected duplicate pub trait in separate modules to fail".to_owned())?;
    assert!(
        dup_err.contains("ambiguous duplicate `pub trait ClockPort`")
            && dup_err.contains("demo-rt::v2"),
        "unexpected error: {dup_err}"
    );

    // Single module-scoped trait without root re-export must reject wrong module path impls.
    dir.write("crates/demo-rt/src/lib.rs", "pub mod v2 {\n    pub trait ClockPort {}\n}\n")?;
    dir.write(
        "crates/symbiote-sim/src/lib.rs",
        "struct SimClock;\nimpl demo_rt::v1::ClockPort for SimClock {}\n",
    )?;
    let wrong_mod_err = super::check_port_parity_with(&dir.path, &manifest)
        .err()
        .ok_or_else(|| "expected wrong module path impl to fail parity".to_owned())?;
    assert!(wrong_mod_err.contains("demo-rt::ClockPort"), "unexpected error: {wrong_mod_err}");

    // Exact defining module path satisfies parity.
    dir.write(
        "crates/symbiote-sim/src/lib.rs",
        "struct SimClock;\nimpl demo_rt::v2::ClockPort for SimClock {}\n",
    )?;
    assert_eq!(super::check_port_parity_with(&dir.path, &manifest), Ok(()));

    Ok(())
}

#[test]
fn concrete_port_manifests_are_sorted_and_unique() {
    for pair in super::CONCRETE_REAL_WORLD_PORTS.windows(2) {
        let a = (pair[0].crate_name, pair[0].type_name);
        let b = (pair[1].crate_name, pair[1].type_name);
        assert!(a < b, "CONCRETE_REAL_WORLD_PORTS unsorted or duplicate: `{a:?}` >= `{b:?}`");
    }
    for entry in super::CONCRETE_REAL_WORLD_PORTS {
        for pair in entry.implemented_ports.windows(2) {
            assert!(
                pair[0] < pair[1],
                "implemented_ports for `{}::{}` unsorted: `{}` >= `{}`",
                entry.crate_name,
                entry.type_name,
                pair[0],
                pair[1]
            );
        }
    }
    for pair in super::EXEMPT_PORT_IMPLEMENTATIONS.windows(2) {
        let a = (pair[0].crate_name, pair[0].type_name, pair[0].port_trait);
        let b = (pair[1].crate_name, pair[1].type_name, pair[1].port_trait);
        assert!(a < b, "EXEMPT_PORT_IMPLEMENTATIONS unsorted or duplicate: `{a:?}` >= `{b:?}`");
    }
    for pair in super::COMPOSITION_ROOT_ALLOWLIST.windows(2) {
        assert!(
            pair[0].rel_file < pair[1].rel_file,
            "COMPOSITION_ROOT_ALLOWLIST unsorted: `{}` >= `{}`",
            pair[0].rel_file,
            pair[1].rel_file
        );
    }
    for entry in super::COMPOSITION_ROOT_ALLOWLIST {
        for pair in entry.allowed_ports.windows(2) {
            assert!(
                pair[0] < pair[1],
                "allowed_ports for `{}` unsorted: `{}` >= `{}`",
                entry.rel_file,
                pair[0],
                pair[1]
            );
        }
    }
}

fn setup_composition_root_fixture(label: &str) -> Result<TempDir, String> {
    let dir = TempDir::new(label)?;
    dir.write("crates/demo-rt/Cargo.toml", "[package]\nname = \"demo-rt\"\n")?;
    dir.write("crates/demo-rt/src/lib.rs", "pub mod clock;\npub use clock::SystemClock;\n")?;
    dir.write(
        "crates/demo-rt/src/clock.rs",
        concat!(
            "pub trait ClockPort { fn now(&self) -> u64; }\n",
            "#[derive(Clone, Default)]\n",
            "pub struct SystemClock;\n",
            "impl SystemClock {\n",
            "    pub fn new() -> Self { SystemClock }\n",
            "    pub fn read_readonly() -> u64 { 0 }\n",
            "}\n",
            "impl ClockPort for SystemClock {\n",
            "    fn now(&self) -> u64 { 0 }\n",
            "}\n",
        ),
    )?;
    dir.write("crates/demo-cli/Cargo.toml", "[package]\nname = \"demo-cli\"\n")?;
    dir.write(
        "crates/demo-cli/src/lib.rs",
        "pub mod runner;\npub use runner::StdProcessRunner;\n",
    )?;
    dir.write(
        "crates/demo-cli/src/runner.rs",
        "pub struct StdProcessRunner;\nimpl StdProcessRunner { pub fn new() -> Self { Self } }\n",
    )?;
    dir.write("crates/demo-core/Cargo.toml", "[package]\nname = \"demo-core\"\n")?;
    dir.write(
        "crates/demo-core/src/lib.rs",
        concat!(
            "use demo_rt::SystemClock;\n",
            "pub struct Service<C = SystemClock>(C);\n",
            "pub fn accept_clock(clock: &SystemClock) -> u64 {\n",
            "    #[cfg(test)]\n",
            "    demo_rt::SystemClock::new();\n",
            "    #[cfg(any())]\n",
            "    demo_cli::StdProcessRunner::new();\n",
            "    match 0u8 {\n",
            "        #[cfg(test)]\n",
            "        1 => { let _ = demo_rt::SystemClock::new(); }\n",
            "        _ => {}\n",
            "    }\n",
            "    let _ = SystemClock::read_readonly();\n",
            "    <SystemClock as demo_rt::clock::ClockPort>::now(clock)\n",
            "}\n",
            "#[cfg(test)]\n",
            "mod tests {\n",
            "    use demo_rt::SystemClock;\n",
            "    use demo_cli::StdProcessRunner;\n",
            "    fn ok_in_cfg_test() {\n",
            "        let _ = SystemClock::new();\n",
            "        let _ = StdProcessRunner::new();\n",
            "    }\n",
            "}\n",
        ),
    )?;
    dir.write(
        "crates/demo-core/tests/integration.rs",
        "fn ok_in_tests_dir() { let _ = demo_rt::SystemClock::new(); }\n",
    )?;
    dir.write("apps/demo-app/Cargo.toml", "[package]\nname = \"demo-app\"\n")?;
    dir.write(
        "apps/demo-app/src/lib.rs",
        concat!(
            "use demo_rt::SystemClock;\n",
            "use demo_cli::StdProcessRunner;\n",
            "pub fn wire() {\n",
            "    let _ = SystemClock::new();\n",
            "    let _ = StdProcessRunner::new();\n",
            "}\n",
        ),
    )?;
    Ok(dir)
}

#[test]
fn composition_root_isolation_rejects_non_root_construction_and_allows_roots_and_tests()
-> Result<(), String> {
    let dir = setup_composition_root_fixture("composition-root-isolation")?;
    let concrete = [
        super::ConcreteRealWorldPort {
            crate_name: "demo-cli",
            type_name: "StdProcessRunner",
            defining_file: "crates/demo-cli/src/runner.rs",
            implemented_ports: &[],
        },
        super::ConcreteRealWorldPort {
            crate_name: "demo-rt",
            type_name: "SystemClock",
            defining_file: "crates/demo-rt/src/clock.rs",
            implemented_ports: &[],
        },
    ];
    let allowlist = [super::CompositionRootAllowance {
        rel_file: "apps/demo-app/src/lib.rs",
        allowed_ports: &["StdProcessRunner", "SystemClock"],
    }];

    assert_eq!(
        super::check_composition_root_isolation_with(&dir.path, &concrete, &allowlist),
        Ok(())
    );

    for (label, snippet, expected_port) in [
        (
            "associated constructor",
            "use demo_rt::SystemClock;\npub fn bad() { let _ = SystemClock::new(); }\n",
            "demo-rt::SystemClock",
        ),
        (
            "qualified constructor",
            "pub fn bad() { let _ = demo_cli::StdProcessRunner::new(); }\n",
            "demo-cli::StdProcessRunner",
        ),
        (
            "unit struct expression",
            "use demo_rt::SystemClock;\npub fn bad() { let _ = SystemClock; }\n",
            "demo-rt::SystemClock",
        ),
        (
            "aliased import",
            "use demo_rt::SystemClock as Clock;\npub fn bad() { let _ = Clock::new(); }\n",
            "demo-rt::SystemClock",
        ),
        (
            "type alias",
            "type MyRunner = demo_cli::StdProcessRunner;\npub fn bad() { let _ = MyRunner::new(); }\n",
            "demo-cli::StdProcessRunner",
        ),
        (
            "out-of-order chained type aliases",
            "type A = B;\ntype B = demo_rt::SystemClock;\npub fn bad() { let _ = A::new(); }\n",
            "demo-rt::SystemClock",
        ),
        (
            "out-of-order chained type aliases through glob",
            "use demo_rt::*;\ntype A = B;\ntype B = SystemClock;\npub fn bad() { let _ = A::new(); }\n",
            "demo-rt::SystemClock",
        ),
        (
            "qualified self trait default",
            "use demo_rt::SystemClock;\npub fn bad() { let _ = <SystemClock as Default>::default(); }\n",
            "demo-rt::SystemClock",
        ),
        (
            "glob multi-segment associated constructor",
            "use demo_rt::*;\npub fn bad() { let _ = SystemClock::new(); }\n",
            "demo-rt::SystemClock",
        ),
        (
            "direct super path expression",
            "use demo_rt::SystemClock as Real;\nmod child { pub fn bad() { let _ = super::Real::new(); } }\n",
            "demo-rt::SystemClock",
        ),
        (
            "macro argument",
            "use demo_rt::SystemClock;\npub fn bad() { let _ = vec![SystemClock::new()]; }\n",
            "demo-rt::SystemClock",
        ),
        (
            "repeat-form macro argument",
            "pub fn bad() { let _ = vec![demo_rt::SystemClock::new(); 2]; }\n",
            "demo-rt::SystemClock",
        ),
        (
            "matches macro expression argument",
            "pub fn bad() { let _ = matches!(demo_rt::SystemClock::new(), _); }\n",
            "demo-rt::SystemClock",
        ),
    ] {
        dir.write("crates/demo-core/src/lib.rs", snippet)?;
        let err = super::check_composition_root_isolation_with(&dir.path, &concrete, &allowlist)
            .err()
            .ok_or_else(|| format!("expected `{label}` to fail composition-root check"))?;
        assert!(
            err.contains("crates/demo-core/src/lib.rs") && err.contains(expected_port),
            "case `{label}` expected path and `{expected_port}`, got: {err}"
        );
    }

    Ok(())
}

#[test]
fn composition_root_isolation_rejects_file_artifact_store_construction_outside_roots()
-> Result<(), String> {
    let dir = TempDir::new("composition-root-file-artifact-store")?;
    dir.write("crates/symbiote-runtime/Cargo.toml", "[package]\nname = \"symbiote-runtime\"\n")?;
    dir.write(
        "crates/symbiote-runtime/src/lib.rs",
        "pub mod artifact_store;\npub mod file_store;\npub use artifact_store::ArtifactStore;\npub use file_store::FileArtifactStore;\n",
    )?;
    dir.write(
        "crates/symbiote-runtime/src/artifact_store.rs",
        "pub trait ArtifactStore { fn put(&self); }\n",
    )?;
    dir.write(
        "crates/symbiote-runtime/src/file_store.rs",
        concat!(
            "mod artifact;\n",
            "pub use self::artifact::FileArtifactStore;\n",
            "pub struct SessionPersistence;\n",
            "impl SessionPersistence {\n",
            "    pub fn open_artifact_store(&self) -> FileArtifactStore { FileArtifactStore::open(\"x\") }\n",
            "    pub fn open_readonly_artifact_store(&self) -> FileArtifactStore { FileArtifactStore::open_readonly(\"x\") }\n",
            "}\n",
        ),
    )?;
    dir.write(
        "crates/symbiote-runtime/src/file_store/artifact.rs",
        concat!(
            "use crate::artifact_store::ArtifactStore;\n",
            "pub struct FileArtifactStore;\n",
            "impl FileArtifactStore {\n",
            "    pub fn open(_dir: &str) -> Self { Self }\n",
            "    pub fn open_readonly(_dir: &str) -> Self { Self }\n",
            "}\n",
            "impl ArtifactStore for FileArtifactStore { fn put(&self) {} }\n",
        ),
    )?;
    dir.write("crates/demo-consumer/Cargo.toml", "[package]\nname = \"demo-consumer\"\n")?;
    dir.write("crates/demo-consumer/src/lib.rs", "pub fn noop() {}\n")?;

    let concrete = [super::ConcreteRealWorldPort {
        crate_name: "symbiote-runtime",
        type_name: "FileArtifactStore",
        defining_file: "crates/symbiote-runtime/src/file_store/artifact.rs",
        implemented_ports: &["ArtifactStore"],
    }];
    let allowlist = [super::CompositionRootAllowance {
        rel_file: "crates/symbiote-runtime/src/file_store.rs",
        allowed_ports: &["FileArtifactStore"],
    }];

    assert_eq!(
        super::check_composition_root_isolation_with(&dir.path, &concrete, &allowlist),
        Ok(())
    );

    for (label, snippet) in [
        (
            "FileArtifactStore::open",
            "use symbiote_runtime::FileArtifactStore;\npub fn bad() { let _ = FileArtifactStore::open(\"x\"); }\n",
        ),
        (
            "FileArtifactStore::open_readonly",
            "pub fn bad() { let _ = symbiote_runtime::FileArtifactStore::open_readonly(\"x\"); }\n",
        ),
    ] {
        dir.write("crates/demo-consumer/src/lib.rs", snippet)?;
        let err = super::check_composition_root_isolation_with(&dir.path, &concrete, &allowlist)
            .err()
            .ok_or_else(|| format!("expected `{label}` outside composition roots to fail"))?;
        assert!(
            err.contains("crates/demo-consumer/src/lib.rs")
                && err.contains("symbiote-runtime::FileArtifactStore"),
            "case `{label}` unexpected error: {err}"
        );
    }

    assert!(
        super::CONCRETE_REAL_WORLD_PORTS.iter().any(|entry| {
            entry.crate_name == "symbiote-runtime"
                && entry.type_name == "FileArtifactStore"
                && entry.defining_file == "crates/symbiote-runtime/src/file_store/artifact.rs"
                && entry.implemented_ports == ["ArtifactStore"]
        }),
        "FileArtifactStore must be registered in CONCRETE_REAL_WORLD_PORTS"
    );

    Ok(())
}

fn setup_port_classification_fixture(label: &str) -> Result<TempDir, String> {
    let dir = TempDir::new(label)?;
    dir.write("crates/symbiote-runtime/Cargo.toml", "[package]\nname = \"symbiote-runtime\"\n")?;
    dir.write(
        "crates/symbiote-runtime/src/lib.rs",
        "pub mod artifact_store;\npub mod file_store;\npub use artifact_store::{ArtifactStore, InMemoryArtifactStore};\npub use file_store::FileArtifactStore;\n",
    )?;
    dir.write(
        "crates/symbiote-runtime/src/artifact_store.rs",
        concat!(
            "pub trait ArtifactStore { fn put(&self); }\n",
            "pub struct InMemoryArtifactStore;\n",
            "impl ArtifactStore for InMemoryArtifactStore { fn put(&self) {} }\n",
            "impl<A: ArtifactStore + ?Sized> ArtifactStore for &A { fn put(&self) {} }\n",
        ),
    )?;
    dir.write(
        "crates/symbiote-runtime/src/file_store.rs",
        "mod artifact;\npub use self::artifact::FileArtifactStore;\n",
    )?;
    dir.write(
        "crates/symbiote-runtime/src/file_store/artifact.rs",
        concat!(
            "use crate::artifact_store::ArtifactStore;\n",
            "pub struct FileArtifactStore;\n",
            "impl FileArtifactStore { pub fn open(_dir: &str) -> Self { Self } }\n",
            "impl ArtifactStore for FileArtifactStore { fn put(&self) {} }\n",
        ),
    )?;
    // Simulator implementations in `symbiote-sim` are excluded from non-sim classification.
    dir.write("crates/symbiote-sim/Cargo.toml", "[package]\nname = \"symbiote-sim\"\n")?;
    dir.write(
        "crates/symbiote-sim/src/lib.rs",
        concat!(
            "use symbiote_runtime::ArtifactStore;\n",
            "pub struct SimArtifactStore;\n",
            "impl ArtifactStore for SimArtifactStore { fn put(&self) {} }\n",
        ),
    )?;
    dir.write("crates/demo-consumer/Cargo.toml", "[package]\nname = \"demo-consumer\"\n")?;
    dir.write("crates/demo-consumer/src/lib.rs", "pub fn ok() {}\n")?;
    Ok(dir)
}

#[test]
fn composition_root_isolation_rejects_unclassified_non_sim_port_impl() -> Result<(), String> {
    let dir = setup_port_classification_fixture("composition-root-unclassified-port")?;
    let port_manifest = [super::PublicTraitManifestEntry {
        crate_name: "symbiote-runtime",
        trait_name: "ArtifactStore",
        kind: super::PublicTraitKind::Port,
    }];
    let concrete = [super::ConcreteRealWorldPort {
        crate_name: "symbiote-runtime",
        type_name: "FileArtifactStore",
        defining_file: "crates/symbiote-runtime/src/file_store/artifact.rs",
        implemented_ports: &["ArtifactStore"],
    }];
    let exempt = [super::ExemptPortImplementation {
        crate_name: "symbiote-runtime",
        type_name: "InMemoryArtifactStore",
        port_trait: "ArtifactStore",
        rationale: "in-memory store with no disk I/O",
    }];

    assert_eq!(
        super::check_composition_root_isolation_with_classification(
            &dir.path,
            &concrete,
            &[],
            &port_manifest,
            &exempt,
        ),
        Ok(())
    );

    dir.write(
        "crates/demo-consumer/src/lib.rs",
        concat!(
            "use symbiote_runtime::ArtifactStore;\n",
            "pub struct UnclassifiedStore;\n",
            "impl ArtifactStore for UnclassifiedStore { fn put(&self) {} }\n",
        ),
    )?;
    let unclassified_err = super::check_composition_root_isolation_with_classification(
        &dir.path,
        &concrete,
        &[],
        &port_manifest,
        &exempt,
    )
    .err()
    .ok_or_else(|| "expected unclassified port impl to fail".to_owned())?;
    assert!(
        unclassified_err.contains("unclassified concrete port implementation")
            && unclassified_err.contains("demo-consumer::UnclassifiedStore")
            && unclassified_err.contains("ArtifactStore"),
        "unexpected error for unclassified impl: {unclassified_err}"
    );
    Ok(())
}

#[test]
fn composition_root_isolation_rejects_stale_and_conflicting_port_classifications()
-> Result<(), String> {
    let dir = setup_port_classification_fixture("composition-root-stale-port")?;
    let port_manifest = [super::PublicTraitManifestEntry {
        crate_name: "symbiote-runtime",
        trait_name: "ArtifactStore",
        kind: super::PublicTraitKind::Port,
    }];
    let concrete = [super::ConcreteRealWorldPort {
        crate_name: "symbiote-runtime",
        type_name: "FileArtifactStore",
        defining_file: "crates/symbiote-runtime/src/file_store/artifact.rs",
        implemented_ports: &["ArtifactStore"],
    }];
    let exempt = [super::ExemptPortImplementation {
        crate_name: "symbiote-runtime",
        type_name: "InMemoryArtifactStore",
        port_trait: "ArtifactStore",
        rationale: "in-memory store with no disk I/O",
    }];

    let stale_exempt = [
        exempt[0],
        super::ExemptPortImplementation {
            crate_name: "symbiote-runtime",
            type_name: "GhostArtifactStore",
            port_trait: "ArtifactStore",
            rationale: "stale test entry",
        },
    ];
    let stale_exempt_err = super::check_composition_root_isolation_with_classification(
        &dir.path,
        &concrete,
        &[],
        &port_manifest,
        &stale_exempt,
    )
    .err()
    .ok_or_else(|| "expected stale EXEMPT_PORT_IMPLEMENTATIONS entry to fail".to_owned())?;
    assert!(
        stale_exempt_err.contains("stale `EXEMPT_PORT_IMPLEMENTATIONS`")
            && stale_exempt_err.contains("GhostArtifactStore"),
        "unexpected error for stale exempt entry: {stale_exempt_err}"
    );

    let conflicting_exempt = [
        exempt[0],
        super::ExemptPortImplementation {
            crate_name: "symbiote-runtime",
            type_name: "FileArtifactStore",
            port_trait: "ArtifactStore",
            rationale: "conflicting entry",
        },
    ];
    let conflict_err = super::check_composition_root_isolation_with_classification(
        &dir.path,
        &concrete,
        &[],
        &port_manifest,
        &conflicting_exempt,
    )
    .err()
    .ok_or_else(|| "expected conflicting port classification to fail".to_owned())?;
    assert!(
        conflict_err.contains("conflicting port classification")
            && conflict_err.contains("FileArtifactStore"),
        "unexpected error for conflicting entry: {conflict_err}"
    );

    dir.write(
        "crates/symbiote-runtime/src/file_store/artifact.rs",
        "pub struct FileArtifactStore;\nimpl FileArtifactStore { pub fn open(_dir: &str) -> Self { Self } }\n",
    )?;
    let stale_concrete_err = super::check_composition_root_isolation_with_classification(
        &dir.path,
        &concrete,
        &[],
        &port_manifest,
        &exempt,
    )
    .err()
    .ok_or_else(|| "expected stale CONCRETE_REAL_WORLD_PORTS impl entry to fail".to_owned())?;
    assert!(
        stale_concrete_err.contains("stale `CONCRETE_REAL_WORLD_PORTS`")
            && stale_concrete_err.contains("FileArtifactStore")
            && stale_concrete_err.contains("ArtifactStore"),
        "unexpected error for stale concrete port impl: {stale_concrete_err}"
    );
    Ok(())
}

#[test]
fn composition_root_isolation_enforces_shrinking_allowlist_and_valid_definitions()
-> Result<(), String> {
    let dir = setup_composition_root_fixture("composition-root-stale")?;
    let concrete = [
        super::ConcreteRealWorldPort {
            crate_name: "demo-cli",
            type_name: "StdProcessRunner",
            defining_file: "crates/demo-cli/src/runner.rs",
            implemented_ports: &[],
        },
        super::ConcreteRealWorldPort {
            crate_name: "demo-rt",
            type_name: "SystemClock",
            defining_file: "crates/demo-rt/src/clock.rs",
            implemented_ports: &[],
        },
    ];
    let allowlist = [super::CompositionRootAllowance {
        rel_file: "apps/demo-app/src/lib.rs",
        allowed_ports: &["StdProcessRunner", "SystemClock"],
    }];

    // Stale allowance must fail once the file stops constructing that concrete port.
    dir.write(
        "apps/demo-app/src/lib.rs",
        "use demo_rt::SystemClock;\npub fn wire() { let _ = SystemClock::new(); }\n",
    )?;
    let stale_err = super::check_composition_root_isolation_with(&dir.path, &concrete, &allowlist)
        .err()
        .ok_or_else(|| "expected stale composition-root allowance to fail".to_owned())?;
    assert!(
        stale_err.contains("stale `COMPOSITION_ROOT_ALLOWLIST`")
            && stale_err.contains("StdProcessRunner"),
        "unexpected error: {stale_err}"
    );

    // Stale concrete port definition must fail if renamed or removed.
    dir.write("crates/demo-rt/src/clock.rs", "pub struct RenamedClock;\n")?;
    let def_err = super::check_composition_root_isolation_with(&dir.path, &concrete, &allowlist)
        .err()
        .ok_or_else(|| "expected missing concrete port definition to fail".to_owned())?;
    assert!(
        def_err.contains("stale `CONCRETE_REAL_WORLD_PORTS`") && def_err.contains("SystemClock"),
        "unexpected error: {def_err}"
    );

    Ok(())
}

#[test]
fn composition_root_isolation_inherits_parent_scope_into_out_of_line_child_and_skips_test_files()
-> Result<(), String> {
    let dir = setup_composition_root_fixture("composition-root-out-of-line-parent")?;
    let concrete = [
        super::ConcreteRealWorldPort {
            crate_name: "demo-cli",
            type_name: "StdProcessRunner",
            defining_file: "crates/demo-cli/src/runner.rs",
            implemented_ports: &[],
        },
        super::ConcreteRealWorldPort {
            crate_name: "demo-rt",
            type_name: "SystemClock",
            defining_file: "crates/demo-rt/src/clock.rs",
            implemented_ports: &[],
        },
    ];
    let allowlist = [super::CompositionRootAllowance {
        rel_file: "apps/demo-app/src/lib.rs",
        allowed_ports: &["StdProcessRunner", "SystemClock"],
    }];

    // Disconnected or `#![cfg(test)]` files under `src/` must not false-positive.
    dir.write(
        "crates/demo-core/src/orphan.rs",
        "pub fn ok_orphan() { let _ = demo_rt::SystemClock::new(); }\n",
    )?;
    dir.write(
        "crates/demo-core/src/lib.rs",
        "mod test_only;\n#[cfg(test)]\ninclude!(\"test_inc.rs\");\n",
    )?;
    dir.write(
        "crates/demo-core/src/test_only.rs",
        "#![cfg(test)]\npub fn ok() { let _ = demo_rt::SystemClock::new(); }\n",
    )?;
    dir.write(
        "crates/demo-core/src/test_inc.rs",
        "pub fn ok_inc() { let _ = demo_rt::SystemClock::new(); }\n",
    )?;
    assert_eq!(
        super::check_composition_root_isolation_with(&dir.path, &concrete, &allowlist),
        Ok(())
    );

    // Out-of-line `mod child;` using `use super::Real;` must detect the concrete constructor.
    dir.write("crates/demo-core/src/lib.rs", "use demo_rt::SystemClock as Real;\nmod child;\n")?;
    dir.write(
        "crates/demo-core/src/child.rs",
        "use super::Real;\npub fn bad() { let _ = Real::new(); }\n",
    )?;
    let err = super::check_composition_root_isolation_with(&dir.path, &concrete, &allowlist)
        .err()
        .ok_or_else(|| "expected out-of-line child super alias to fail".to_owned())?;
    assert!(
        err.contains("crates/demo-core/src/child.rs") && err.contains("demo-rt::SystemClock"),
        "unexpected error: {err}"
    );

    Ok(())
}

#[test]
fn composition_root_isolation_scans_nested_constructors_inside_exempt_struct_literals()
-> Result<(), String> {
    let dir = setup_composition_root_fixture("composition-root-nested-struct")?;
    let concrete = [
        super::ConcreteRealWorldPort {
            crate_name: "demo-cli",
            type_name: "StdProcessRunner",
            defining_file: "crates/demo-cli/src/runner.rs",
            implemented_ports: &[],
        },
        super::ConcreteRealWorldPort {
            crate_name: "demo-rt",
            type_name: "SystemClock",
            defining_file: "crates/demo-rt/src/clock.rs",
            implemented_ports: &[],
        },
    ];
    let allowlist = [super::CompositionRootAllowance {
        rel_file: "apps/demo-app/src/lib.rs",
        allowed_ports: &["StdProcessRunner", "SystemClock"],
    }];

    for (label, runner_src) in [
        (
            "explicit exempt struct literal field",
            concat!(
                "pub struct StdProcessRunner { pub clock: demo_rt::SystemClock }\n",
                "impl StdProcessRunner {\n",
                "    pub fn new() -> Self {\n",
                "        crate::StdProcessRunner { clock: demo_rt::SystemClock::new() }\n",
                "    }\n",
                "}\n",
            ),
        ),
        (
            "Self exempt struct literal field",
            concat!(
                "pub struct StdProcessRunner { pub clock: demo_rt::SystemClock }\n",
                "impl crate::StdProcessRunner {\n",
                "    pub fn new() -> Self {\n",
                "        Self { clock: demo_rt::SystemClock::new() }\n",
                "    }\n",
                "}\n",
            ),
        ),
        (
            "exempt struct literal rest base expression",
            concat!(
                "pub struct StdProcessRunner { pub clock: demo_rt::SystemClock }\n",
                "fn mk(_c: demo_rt::SystemClock) -> StdProcessRunner { loop {} }\n",
                "impl crate::StdProcessRunner {\n",
                "    pub fn new() -> Self {\n",
                "        Self { ..mk(demo_rt::SystemClock::new()) }\n",
                "    }\n",
                "}\n",
            ),
        ),
    ] {
        dir.write("crates/demo-cli/src/runner.rs", runner_src)?;
        let err = super::check_composition_root_isolation_with(&dir.path, &concrete, &allowlist)
            .err()
            .ok_or_else(|| format!("expected `{label}` to fail composition isolation"))?;
        assert!(
            err.contains("crates/demo-cli/src/runner.rs") && err.contains("demo-rt::SystemClock"),
            "case `{label}` expected runner.rs and SystemClock, got: {err}"
        );
    }

    Ok(())
}

#[test]
fn custom_cargo_roots_resolve_child_modules_relative_to_root_parent() -> Result<(), String> {
    // Port parity: `[lib] path = "src/entry.rs"` resolves `mod child;` to `src/child.rs`,
    // NOT `src/entry/child.rs`, in both trait discovery and simulator impl discovery.
    let dir = TempDir::new("custom-cargo-root-parity")?;
    dir.write(
        "crates/demo-rt/Cargo.toml",
        "[package]\nname = \"demo-rt\"\n\n[lib]\npath = \"src/entry.rs\"\n",
    )?;
    dir.write("crates/demo-rt/src/entry.rs", "pub mod child;\npub use child::ClockPort;\n")?;
    dir.write("crates/demo-rt/src/child.rs", "pub trait ClockPort {}\n")?;
    dir.write("crates/demo-rt/src/entry/child.rs", "pub trait OrphanNestedTrait {}\n")?;

    dir.write(
        "crates/symbiote-sim/Cargo.toml",
        "[package]\nname = \"symbiote-sim\"\n\n[lib]\npath = \"src/entry.rs\"\n",
    )?;
    dir.write("crates/symbiote-sim/src/entry.rs", "mod child;\n")?;
    // Only `src/entry/child.rs` exists initially: must NOT satisfy parity.
    dir.write(
        "crates/symbiote-sim/src/entry/child.rs",
        "struct FakeClock;\nimpl demo_rt::ClockPort for FakeClock {}\n",
    )?;

    let manifest = [super::PublicTraitManifestEntry {
        crate_name: "demo-rt",
        trait_name: "ClockPort",
        kind: super::PublicTraitKind::Port,
    }];
    let err = super::check_port_parity_with(&dir.path, &manifest)
        .err()
        .ok_or_else(|| "expected disconnected src/entry/child.rs impl to fail parity".to_owned())?;
    assert!(err.contains("demo-rt::ClockPort"), "unexpected error: {err}");

    // Real sibling `src/child.rs` satisfies parity.
    dir.write(
        "crates/symbiote-sim/src/child.rs",
        "struct SimClock;\nimpl demo_rt::ClockPort for SimClock {}\n",
    )?;
    assert_eq!(super::check_port_parity_with(&dir.path, &manifest), Ok(()));

    // Composition-root isolation: custom `[lib] path` and `[[bin]] path` resolve `mod child;`
    // to `src/child.rs`.
    let comp = setup_composition_root_fixture("custom-cargo-root-comp")?;
    let concrete = [
        super::ConcreteRealWorldPort {
            crate_name: "demo-cli",
            type_name: "StdProcessRunner",
            defining_file: "crates/demo-cli/src/runner.rs",
            implemented_ports: &[],
        },
        super::ConcreteRealWorldPort {
            crate_name: "demo-rt",
            type_name: "SystemClock",
            defining_file: "crates/demo-rt/src/clock.rs",
            implemented_ports: &[],
        },
    ];
    let allowlist = [super::CompositionRootAllowance {
        rel_file: "apps/demo-app/src/lib.rs",
        allowed_ports: &["StdProcessRunner", "SystemClock"],
    }];

    comp.write(
        "crates/demo-core/Cargo.toml",
        "[package]\nname = \"demo-core\"\n\n[lib]\npath = \"src/entry.rs\"\n",
    )?;
    comp.write("crates/demo-core/src/entry.rs", "mod child;\n")?;
    comp.write(
        "crates/demo-core/src/child.rs",
        "pub fn bad() { let _ = demo_rt::SystemClock::new(); }\n",
    )?;
    let lib_err = super::check_composition_root_isolation_with(&comp.path, &concrete, &allowlist)
        .err()
        .ok_or_else(|| "expected custom lib root child violation to fail".to_owned())?;
    assert!(
        lib_err.contains("crates/demo-core/src/child.rs")
            && lib_err.contains("demo-rt::SystemClock"),
        "unexpected error: {lib_err}"
    );

    comp.write(
            "crates/demo-core/Cargo.toml",
            "[package]\nname = \"demo-core\"\nautolib = false\nautobins = false\n\n[[bin]]\nname = \"tool\"\npath = \"src/custom_bin.rs\"\n",
        )?;
    comp.write("crates/demo-core/src/custom_bin.rs", "mod bin_child;\n")?;
    comp.write(
        "crates/demo-core/src/bin_child.rs",
        "pub fn bad() { let _ = demo_rt::SystemClock::new(); }\n",
    )?;
    let bin_err = super::check_composition_root_isolation_with(&comp.path, &concrete, &allowlist)
        .err()
        .ok_or_else(|| "expected custom bin root child violation to fail".to_owned())?;
    assert!(
        bin_err.contains("crates/demo-core/src/bin_child.rs")
            && bin_err.contains("demo-rt::SystemClock"),
        "unexpected error: {bin_err}"
    );

    Ok(())
}

#[test]
fn autolib_and_autobins_false_exclude_orphan_default_targets() -> Result<(), String> {
    let dir = TempDir::new("autolib-autobins-false")?;
    dir.write("crates/demo-rt/Cargo.toml", "[package]\nname = \"demo-rt\"\n")?;
    dir.write("crates/demo-rt/src/lib.rs", "pub trait ClockPort {}\n")?;
    // Orphan `src/lib.rs` in `symbiote-sim` with `autolib = false` must NOT satisfy parity.
    dir.write(
        "crates/symbiote-sim/Cargo.toml",
        "[package]\nname = \"symbiote-sim\"\nautolib = false\nautobins = false\n",
    )?;
    dir.write(
        "crates/symbiote-sim/src/lib.rs",
        "struct OrphanSim;\nimpl demo_rt::ClockPort for OrphanSim {}\n",
    )?;
    dir.write(
        "crates/symbiote-sim/src/main.rs",
        "struct OrphanBinSim;\nimpl demo_rt::ClockPort for OrphanBinSim {}\n",
    )?;
    dir.write(
        "crates/symbiote-sim/src/bin/extra.rs",
        "struct OrphanExtraSim;\nimpl demo_rt::ClockPort for OrphanExtraSim {}\n",
    )?;
    let manifest = [super::PublicTraitManifestEntry {
        crate_name: "demo-rt",
        trait_name: "ClockPort",
        kind: super::PublicTraitKind::Port,
    }];
    let err = super::check_port_parity_with(&dir.path, &manifest).err().ok_or_else(|| {
        "expected autolib=false and autobins=false orphan targets to fail parity".to_owned()
    })?;
    assert!(err.contains("demo-rt::ClockPort"), "unexpected error: {err}");

    // Explicit `[[bin]] name = "tool"` (not matching package name) must NOT admit orphan
    // `src/main.rs` when `autobins = false`.
    dir.write(
            "crates/symbiote-sim/Cargo.toml",
            "[package]\nname = \"symbiote-sim\"\nautolib = false\nautobins = false\n\n[[bin]]\nname = \"tool\"\n",
        )?;
    dir.write("crates/symbiote-sim/src/bin/tool.rs", "fn main() {}\n")?;
    let named_bin_err = super::check_port_parity_with(&dir.path, &manifest)
        .err()
        .ok_or_else(|| "expected named bin not to admit orphan src/main.rs".to_owned())?;
    assert!(named_bin_err.contains("demo-rt::ClockPort"), "unexpected error: {named_bin_err}");

    // Explicit `[lib]` table without `path` still enables default `src/lib.rs`.
    dir.write(
        "crates/symbiote-sim/Cargo.toml",
        "[package]\nname = \"symbiote-sim\"\nautolib = false\nautobins = false\n\n[lib]\n",
    )?;
    assert_eq!(super::check_port_parity_with(&dir.path, &manifest), Ok(()));

    // Composition-root isolation also ignores orphan `src/lib.rs` when `autolib = false`.
    let comp = setup_composition_root_fixture("autolib-false-comp")?;
    let concrete = [
        super::ConcreteRealWorldPort {
            crate_name: "demo-cli",
            type_name: "StdProcessRunner",
            defining_file: "crates/demo-cli/src/runner.rs",
            implemented_ports: &[],
        },
        super::ConcreteRealWorldPort {
            crate_name: "demo-rt",
            type_name: "SystemClock",
            defining_file: "crates/demo-rt/src/clock.rs",
            implemented_ports: &[],
        },
    ];
    let allowlist = [super::CompositionRootAllowance {
        rel_file: "apps/demo-app/src/lib.rs",
        allowed_ports: &["StdProcessRunner", "SystemClock"],
    }];
    comp.write(
        "crates/demo-core/Cargo.toml",
        "[package]\nname = \"demo-core\"\nautolib = false\nautobins = false\n",
    )?;
    comp.write(
        "crates/demo-core/src/lib.rs",
        "pub fn orphan() { let _ = demo_rt::SystemClock::new(); }\n",
    )?;
    assert_eq!(
        super::check_composition_root_isolation_with(&comp.path, &concrete, &allowlist),
        Ok(())
    );

    Ok(())
}

#[test]
fn literal_boolean_cfg_and_cfg_attr_predicates_are_evaluated_explicitly() -> Result<(), String> {
    let dir = TempDir::new("literal-bool-cfg")?;
    dir.write("crates/demo-rt/Cargo.toml", "[package]\nname = \"demo-rt\"\n")?;
    dir.write("crates/demo-rt/src/lib.rs", "pub trait ClockPort {}\n")?;
    dir.write("crates/symbiote-sim/Cargo.toml", "[package]\nname = \"symbiote-sim\"\n")?;
    let manifest = [super::PublicTraitManifestEntry {
        crate_name: "demo-rt",
        trait_name: "ClockPort",
        kind: super::PublicTraitKind::Port,
    }];

    // `#[cfg(false)]`, `#[cfg(not(true))]`, and `#[cfg_attr(true, cfg(false))]` must NOT
    // satisfy parity.
    dir.write(
        "crates/symbiote-sim/src/lib.rs",
        concat!(
            "#[cfg(false)]\n",
            "impl demo_rt::ClockPort for () {}\n",
            "#[cfg(not(true))]\n",
            "impl demo_rt::ClockPort for u8 {}\n",
            "#[cfg_attr(true, cfg(false))]\n",
            "impl demo_rt::ClockPort for u16 {}\n",
            "#[cfg_attr(false, path = \"dead_impl.rs\")]\n",
            "mod m;\n",
        ),
    )?;
    dir.write("crates/symbiote-sim/src/dead_impl.rs", "impl demo_rt::ClockPort for u32 {}\n")?;
    dir.write("crates/symbiote-sim/src/m.rs", "")?;
    let false_err = super::check_port_parity_with(&dir.path, &manifest)
        .err()
        .ok_or_else(|| "expected cfg(false) impls not to satisfy parity".to_owned())?;
    assert!(false_err.contains("demo-rt::ClockPort"), "unexpected error: {false_err}");

    // `#[cfg_attr(true, path = "alternate.rs")]` MUST load `alternate.rs` and skip the
    // unreachable default `m.rs`, and `#[cfg_attr(false, cfg(test))]` keeps the impl live.
    dir.write(
        "crates/symbiote-sim/src/lib.rs",
        "#[cfg_attr(true, path = \"alternate.rs\")]\nmod m;\n",
    )?;
    dir.write("crates/symbiote-sim/src/m.rs", "impl demo_rt::ClockPort for u32 {}\n")?;
    dir.write("crates/symbiote-sim/src/alternate.rs", "")?;
    let alt_miss = super::check_port_parity_with(&dir.path, &manifest).err().ok_or_else(|| {
        "expected unreachable default m.rs under cfg_attr(true, path=...) to fail".to_owned()
    })?;
    assert!(alt_miss.contains("demo-rt::ClockPort"), "unexpected error: {alt_miss}");

    dir.write(
        "crates/symbiote-sim/src/alternate.rs",
        "#[cfg(true)]\n#[cfg_attr(false, cfg(test))]\nimpl demo_rt::ClockPort for u32 {}\n",
    )?;
    assert_eq!(super::check_port_parity_with(&dir.path, &manifest), Ok(()));

    // Trait discovery also honors `#[cfg_attr(true, path = "alternate.rs")]`.
    dir.write("crates/demo-rt/src/lib.rs", "#[cfg_attr(true, path = \"alt_trait.rs\")]\nmod m;\n")?;
    dir.write("crates/demo-rt/src/m.rs", "pub trait UnreachableTrait {}\n")?;
    dir.write("crates/demo-rt/src/alt_trait.rs", "pub trait ClockPort {}\n")?;
    dir.write("crates/symbiote-sim/src/lib.rs", "impl demo_rt::m::ClockPort for () {}\n")?;
    assert_eq!(super::check_port_parity_with(&dir.path, &manifest), Ok(()));

    Ok(())
}

#[test]
fn contradictory_inherited_cfg_and_complementary_cfg_attr_paths_are_excluded() -> Result<(), String>
{
    let dir = TempDir::new("contradictory-inherited-cfg")?;
    dir.write("crates/demo-rt/Cargo.toml", "[package]\nname = \"demo-rt\"\n")?;
    dir.write("crates/demo-rt/src/lib.rs", "pub trait ClockPort {}\n")?;
    dir.write("crates/symbiote-sim/Cargo.toml", "[package]\nname = \"symbiote-sim\"\n")?;
    let manifest = [super::PublicTraitManifestEntry {
        crate_name: "demo-rt",
        trait_name: "ClockPort",
        kind: super::PublicTraitKind::Port,
    }];

    // Contradictory parent `#[cfg(feature = "x")] mod child;` and child
    // `#[cfg(not(feature = "x"))] impl demo_rt::ClockPort` must NOT satisfy parity.
    dir.write("crates/symbiote-sim/src/lib.rs", "#[cfg(feature = \"x\")]\nmod child;\n")?;
    dir.write(
        "crates/symbiote-sim/src/child.rs",
        "#[cfg(not(feature = \"x\"))]\nimpl demo_rt::ClockPort for () {}\n",
    )?;
    let contra_err = super::check_port_parity_with(&dir.path, &manifest)
        .err()
        .ok_or_else(|| "expected contradictory inherited cfg impl to fail parity".to_owned())?;
    assert!(contra_err.contains("demo-rt::ClockPort"), "unexpected error: {contra_err}");

    // Complementary `cfg_attr` path alternatives make the default `child.rs` unreachable.
    dir.write(
        "crates/symbiote-sim/src/lib.rs",
        concat!(
            "#[cfg_attr(feature = \"a\", path = \"alt_a.rs\")]\n",
            "#[cfg_attr(not(feature = \"a\"), path = \"alt_b.rs\")]\n",
            "mod child;\n",
        ),
    )?;
    dir.write("crates/symbiote-sim/src/alt_a.rs", "")?;
    dir.write(
        "crates/symbiote-sim/src/alt_b.rs",
        "#[cfg(feature = \"a\")]\nimpl demo_rt::ClockPort for () {}\n",
    )?;
    dir.write("crates/symbiote-sim/src/child.rs", "impl demo_rt::ClockPort for u8 {}\n")?;
    let comp_err = super::check_port_parity_with(&dir.path, &manifest).err().ok_or_else(|| {
        "expected unreachable default child.rs and contradicted alt_b.rs to fail".to_owned()
    })?;
    assert!(comp_err.contains("demo-rt::ClockPort"), "unexpected error: {comp_err}");

    // Same complementary `cfg_attr` exclusion for trait discovery: unreachable default
    // `ports.rs` must not trigger an unclassified trait error.
    dir.write(
        "crates/demo-rt/src/lib.rs",
        concat!(
            "#[cfg_attr(feature = \"a\", path = \"ports_a.rs\")]\n",
            "#[cfg_attr(not(feature = \"a\"), path = \"ports_b.rs\")]\n",
            "pub mod ports;\n",
        ),
    )?;
    dir.write("crates/demo-rt/src/ports_a.rs", "pub trait ClockPort {}\n")?;
    dir.write("crates/demo-rt/src/ports_b.rs", "")?;
    dir.write("crates/demo-rt/src/ports.rs", "pub trait UnreachablePort {}\n")?;
    dir.write("crates/symbiote-sim/src/lib.rs", "impl demo_rt::ports::ClockPort for () {}\n")?;
    assert_eq!(super::check_port_parity_with(&dir.path, &manifest), Ok(()));

    // Composition-root isolation also excludes contradictory inherited cfg blocks.
    let comp = setup_composition_root_fixture("contradictory-cfg-comp")?;
    let concrete = [
        super::ConcreteRealWorldPort {
            crate_name: "demo-cli",
            type_name: "StdProcessRunner",
            defining_file: "crates/demo-cli/src/runner.rs",
            implemented_ports: &[],
        },
        super::ConcreteRealWorldPort {
            crate_name: "demo-rt",
            type_name: "SystemClock",
            defining_file: "crates/demo-rt/src/clock.rs",
            implemented_ports: &[],
        },
    ];
    let allowlist = [super::CompositionRootAllowance {
        rel_file: "apps/demo-app/src/lib.rs",
        allowed_ports: &["StdProcessRunner", "SystemClock"],
    }];
    comp.write("crates/demo-core/src/lib.rs", "#[cfg(feature = \"x\")]\nmod child;\n")?;
    comp.write(
            "crates/demo-core/src/child.rs",
            "#[cfg(not(feature = \"x\"))]\npub fn unreachable() { let _ = demo_rt::SystemClock::new(); }\n",
        )?;
    assert_eq!(
        super::check_composition_root_isolation_with(&comp.path, &concrete, &allowlist),
        Ok(())
    );

    Ok(())
}

#[test]
fn included_local_declarations_and_imports_update_containing_module_scope() -> Result<(), String> {
    let dir = TempDir::new("included-scope-shadowing")?;
    dir.write("crates/demo-rt/Cargo.toml", "[package]\nname = \"demo-rt\"\n")?;
    dir.write("crates/demo-rt/src/lib.rs", "pub trait ClockPort {}\n")?;
    dir.write("crates/symbiote-sim/Cargo.toml", "[package]\nname = \"symbiote-sim\"\n")?;
    let manifest = [super::PublicTraitManifestEntry {
        crate_name: "demo-rt",
        trait_name: "ClockPort",
        kind: super::PublicTraitKind::Port,
    }];

    // `include!("local.inc")` declaring `trait ClockPort {}` MUST shadow `use demo_rt::*;`
    // in the containing module.
    dir.write(
        "crates/symbiote-sim/src/lib.rs",
        concat!(
            "use demo_rt::*;\n",
            "include!(\"local.inc\");\n",
            "struct Sim;\n",
            "impl ClockPort for Sim {}\n",
        ),
    )?;
    dir.write("crates/symbiote-sim/src/local.inc", "trait ClockPort {}\n")?;
    let shadow_err = super::check_port_parity_with(&dir.path, &manifest)
        .err()
        .ok_or_else(|| "expected included local trait ClockPort to shadow demo_rt::*".to_owned())?;
    assert!(shadow_err.contains("demo-rt::ClockPort"), "unexpected error: {shadow_err}");

    // Nested include shadowing (`a.inc` -> `b.inc`) also shadows `demo_rt::*`.
    dir.write("crates/symbiote-sim/src/local.inc", "include!(\"nested.inc\");\n")?;
    dir.write("crates/symbiote-sim/src/nested.inc", "trait ClockPort {}\n")?;
    let nested_err =
        super::check_port_parity_with(&dir.path, &manifest).err().ok_or_else(|| {
            "expected nested included trait ClockPort to shadow demo_rt::*".to_owned()
        })?;
    assert!(nested_err.contains("demo-rt::ClockPort"), "unexpected error: {nested_err}");

    // Included `use` import makes alias visible to enclosing module impls.
    dir.write(
        "crates/symbiote-sim/src/lib.rs",
        concat!("include!(\"imports.inc\");\n", "struct Sim;\n", "impl RealClock for Sim {}\n",),
    )?;
    dir.write("crates/symbiote-sim/src/imports.inc", "use demo_rt::ClockPort as RealClock;\n")?;
    assert_eq!(super::check_port_parity_with(&dir.path, &manifest), Ok(()));

    // Composition-root isolation: included local struct shadows glob, and included type
    // alias resolves in the containing module.
    let comp = setup_composition_root_fixture("included-scope-comp")?;
    let concrete = [
        super::ConcreteRealWorldPort {
            crate_name: "demo-cli",
            type_name: "StdProcessRunner",
            defining_file: "crates/demo-cli/src/runner.rs",
            implemented_ports: &[],
        },
        super::ConcreteRealWorldPort {
            crate_name: "demo-rt",
            type_name: "SystemClock",
            defining_file: "crates/demo-rt/src/clock.rs",
            implemented_ports: &[],
        },
    ];
    let allowlist = [super::CompositionRootAllowance {
        rel_file: "apps/demo-app/src/lib.rs",
        allowed_ports: &["StdProcessRunner", "SystemClock"],
    }];
    comp.write(
        "crates/demo-core/src/lib.rs",
        concat!(
            "use demo_rt::*;\n",
            "include!(\"shadow.inc\");\n",
            "pub fn ok() { let _ = SystemClock::new(); }\n",
        ),
    )?;
    comp.write(
        "crates/demo-core/src/shadow.inc",
        "struct SystemClock;\nimpl SystemClock { fn new() -> Self { Self } }\n",
    )?;
    assert_eq!(
        super::check_composition_root_isolation_with(&comp.path, &concrete, &allowlist),
        Ok(())
    );

    comp.write(
        "crates/demo-core/src/lib.rs",
        concat!("include!(\"alias.inc\");\n", "pub fn bad() { let _ = IncludedAlias::new(); }\n",),
    )?;
    comp.write("crates/demo-core/src/alias.inc", "type IncludedAlias = demo_rt::SystemClock;\n")?;
    let alias_err = super::check_composition_root_isolation_with(&comp.path, &concrete, &allowlist)
        .err()
        .ok_or_else(|| "expected included type alias violation to fail".to_owned())?;
    assert!(
        alias_err.contains("crates/demo-core/src/lib.rs")
            && alias_err.contains("demo-rt::SystemClock"),
        "unexpected error: {alias_err}"
    );

    Ok(())
}

#[test]
fn port_parity_resolves_transitive_reexports_and_explicit_glob_shadowing() -> Result<(), String> {
    let dir = TempDir::new("port-parity-reexport-identity")?;
    dir.write("crates/demo-rt/Cargo.toml", "[package]\nname = \"demo-rt\"\n")?;
    dir.write("crates/symbiote-sim/Cargo.toml", "[package]\nname = \"symbiote-sim\"\n")?;
    let manifest = [super::PublicTraitManifestEntry {
        crate_name: "demo-rt",
        trait_name: "ClockPort",
        kind: super::PublicTraitKind::Port,
    }];

    // Explicit external reexport shadows root glob `pub use v2::*;`.
    dir.write(
        "crates/demo-rt/src/lib.rs",
        concat!(
            "pub mod v2 {\n",
            "    pub trait ClockPort {}\n",
            "    pub struct Marker;\n",
            "}\n",
            "pub use v2::*;\n",
            "pub use std::cmp::Eq as ClockPort;\n",
        ),
    )?;
    dir.write(
        "crates/symbiote-sim/src/lib.rs",
        "#[derive(PartialEq)]\nstruct Sim;\nimpl demo_rt::ClockPort for Sim {}\n",
    )?;
    let shadow_err =
        super::check_port_parity_with(&dir.path, &manifest).err().ok_or_else(|| {
            "expected explicit reexport shadowing root glob to reject demo_rt::ClockPort".to_owned()
        })?;
    assert!(shadow_err.contains("demo-rt::ClockPort"), "unexpected error: {shadow_err}");

    // Leading-colon explicit reexport also shadows root glob.
    dir.write(
        "crates/demo-rt/src/lib.rs",
        concat!(
            "pub mod v2 { pub trait ClockPort {} }\n",
            "pub use v2::*;\n",
            "pub use ::std::cmp::Eq as ClockPort;\n",
        ),
    )?;
    let leading_err = super::check_port_parity_with(&dir.path, &manifest)
        .err()
        .ok_or_else(|| "expected leading-colon explicit reexport to shadow glob".to_owned())?;
    assert!(leading_err.contains("demo-rt::ClockPort"), "unexpected error: {leading_err}");

    // Intermediate module shadowing propagates to root glob.
    dir.write(
        "crates/demo-rt/src/lib.rs",
        concat!(
            "pub mod v2 { pub trait ClockPort {} }\n",
            "pub mod mid {\n",
            "    pub use super::v2::*;\n",
            "    pub use std::cmp::Eq as ClockPort;\n",
            "}\n",
            "pub use mid::*;\n",
        ),
    )?;
    let mid_shadow_err = super::check_port_parity_with(&dir.path, &manifest)
        .err()
        .ok_or_else(|| "expected intermediate module shadowing to block root glob".to_owned())?;
    assert!(mid_shadow_err.contains("demo-rt::ClockPort"), "unexpected error: {mid_shadow_err}");

    // Legitimate chained reexport through intermediate module succeeds at both root and mid.
    dir.write(
        "crates/demo-rt/src/lib.rs",
        concat!(
            "mod inner { pub trait ClockPort {} }\n",
            "pub mod mid { pub use crate::inner::ClockPort; }\n",
            "pub use mid::ClockPort;\n",
        ),
    )?;
    assert_eq!(super::check_port_parity_with(&dir.path, &manifest), Ok(()));

    dir.write(
        "crates/symbiote-sim/src/lib.rs",
        "struct Sim;\nimpl demo_rt::mid::ClockPort for Sim {}\n",
    )?;
    assert_eq!(super::check_port_parity_with(&dir.path, &manifest), Ok(()));

    // Chained glob reexport through intermediate module also succeeds.
    dir.write(
        "crates/demo-rt/src/lib.rs",
        concat!(
            "mod inner { pub trait ClockPort {} }\n",
            "pub mod mid { pub use super::inner::*; }\n",
            "pub use mid::*;\n",
        ),
    )?;
    dir.write(
        "crates/symbiote-sim/src/lib.rs",
        "struct Sim;\nimpl demo_rt::ClockPort for Sim {}\n",
    )?;
    assert_eq!(super::check_port_parity_with(&dir.path, &manifest), Ok(()));

    Ok(())
}

#[test]
fn composition_root_preserves_multi_segment_glob_candidates_through_type_aliases()
-> Result<(), String> {
    let comp = setup_composition_root_fixture("multi-seg-glob-alias")?;
    let concrete = [
        super::ConcreteRealWorldPort {
            crate_name: "demo-cli",
            type_name: "StdProcessRunner",
            defining_file: "crates/demo-cli/src/runner.rs",
            implemented_ports: &[],
        },
        super::ConcreteRealWorldPort {
            crate_name: "demo-rt",
            type_name: "SystemClock",
            defining_file: "crates/demo-rt/src/clock.rs",
            implemented_ports: &[],
        },
    ];
    let allowlist = [super::CompositionRootAllowance {
        rel_file: "apps/demo-app/src/lib.rs",
        allowed_ports: &["StdProcessRunner", "SystemClock"],
    }];

    comp.write(
        "crates/demo-core/src/lib.rs",
        concat!(
            "use demo_cli::*;\n",
            "use demo_rt::*;\n",
            "type A = B;\n",
            "type B = clock::SystemClock;\n",
            "pub fn bad() { let _ = A::new(); }\n",
        ),
    )?;
    let err = super::check_composition_root_isolation_with(&comp.path, &concrete, &allowlist)
        .err()
        .ok_or_else(|| {
            "expected multi-segment glob chained type alias violation to fail".to_owned()
        })?;
    assert!(
        err.contains("crates/demo-core/src/lib.rs") && err.contains("demo-rt::SystemClock"),
        "unexpected error: {err}"
    );

    Ok(())
}

#[test]
fn recursive_super_imports_preserve_all_parent_glob_candidates() -> Result<(), String> {
    let comp = setup_composition_root_fixture("recursive-super-globs")?;
    let concrete = [
        super::ConcreteRealWorldPort {
            crate_name: "demo-cli",
            type_name: "StdProcessRunner",
            defining_file: "crates/demo-cli/src/runner.rs",
            implemented_ports: &[],
        },
        super::ConcreteRealWorldPort {
            crate_name: "demo-rt",
            type_name: "SystemClock",
            defining_file: "crates/demo-rt/src/clock.rs",
            implemented_ports: &[],
        },
    ];
    let allowlist = [super::CompositionRootAllowance {
        rel_file: "apps/demo-app/src/lib.rs",
        allowed_ports: &["StdProcessRunner", "SystemClock"],
    }];

    // Explicit `use super::SystemClock;` with multiple parent globs (`demo_cli::*` before
    // `demo_rt::*`) must preserve the `demo_rt::SystemClock` candidate.
    comp.write("crates/demo-core/src/lib.rs", "use demo_cli::*;\nuse demo_rt::*;\nmod child;\n")?;
    comp.write(
        "crates/demo-core/src/child.rs",
        "use super::SystemClock;\npub fn bad() { let _ = SystemClock::new(); }\n",
    )?;
    let err = super::check_composition_root_isolation_with(&comp.path, &concrete, &allowlist)
        .err()
        .ok_or_else(|| "expected super import from second parent glob to fail".to_owned())?;
    assert!(
        err.contains("crates/demo-core/src/child.rs") && err.contains("demo-rt::SystemClock"),
        "unexpected error: {err}"
    );

    // Nested `use super::super::Real;` resolves grandparent aliases recursively.
    comp.write(
        "crates/demo-core/src/lib.rs",
        concat!(
            "use demo_rt::SystemClock as Real;\n",
            "mod mid {\n",
            "    mod leaf {\n",
            "        use super::super::Real;\n",
            "        pub fn bad() { let _ = Real::new(); }\n",
            "    }\n",
            "}\n",
        ),
    )?;
    let nested_err =
        super::check_composition_root_isolation_with(&comp.path, &concrete, &allowlist)
            .err()
            .ok_or_else(|| "expected super::super::Real import violation to fail".to_owned())?;
    assert!(
        nested_err.contains("crates/demo-core/src/lib.rs")
            && nested_err.contains("demo-rt::SystemClock"),
        "unexpected error: {nested_err}"
    );

    // Nested `use super::super::*;` inherits grandparent bindings across multiple globs.
    comp.write(
        "crates/demo-core/src/lib.rs",
        concat!(
            "use demo_cli::*;\n",
            "use demo_rt::*;\n",
            "mod mid {\n",
            "    mod leaf {\n",
            "        use super::super::*;\n",
            "        pub fn bad() { let _ = SystemClock::new(); }\n",
            "    }\n",
            "}\n",
        ),
    )?;
    let super_glob_err =
        super::check_composition_root_isolation_with(&comp.path, &concrete, &allowlist)
            .err()
            .ok_or_else(|| "expected super::super::* import violation to fail".to_owned())?;
    assert!(
        super_glob_err.contains("crates/demo-core/src/lib.rs")
            && super_glob_err.contains("demo-rt::SystemClock"),
        "unexpected error: {super_glob_err}"
    );

    Ok(())
}

#[test]
fn forwarding_and_shadowed_macro_rules_fail_closed_with_scoped_safety() -> Result<(), String> {
    let dir = TempDir::new("macro-rules-scoped-safety")?;
    dir.write("crates/demo-rt/Cargo.toml", "[package]\nname = \"demo-rt\"\n")?;
    dir.write("crates/symbiote-sim/Cargo.toml", "[package]\nname = \"symbiote-sim\"\n")?;
    dir.write(
        "crates/symbiote-sim/src/lib.rs",
        "struct Sim;\nimpl demo_rt::ClockPort for Sim {}\n",
    )?;
    let manifest = [super::PublicTraitManifestEntry {
        crate_name: "demo-rt",
        trait_name: "ClockPort",
        kind: super::PublicTraitKind::Port,
    }];

    // Forwarding `$item:item` macro MUST fail closed.
    dir.write(
        "crates/demo-rt/src/lib.rs",
        concat!(
            "pub trait ClockPort {}\n",
            "macro_rules! emit { ($item:item) => { $item }; }\n",
            "emit! { pub trait HiddenPort {} }\n",
        ),
    )?;
    let item_err = super::check_port_parity_with(&dir.path, &manifest)
        .err()
        .ok_or_else(|| "expected $item:item forwarding macro to fail closed".to_owned())?;
    assert!(
        item_err.contains("unsupported item macro invocation `emit!`"),
        "unexpected error: {item_err}"
    );

    // Forwarding `$($t:tt)*` macro MUST fail closed.
    dir.write(
        "crates/demo-rt/src/lib.rs",
        concat!(
            "pub trait ClockPort {}\n",
            "macro_rules! emit_tt { ($($t:tt)*) => { $($t)* }; }\n",
            "emit_tt! { pub trait HiddenPort {} }\n",
        ),
    )?;
    let tt_err = super::check_port_parity_with(&dir.path, &manifest)
        .err()
        .ok_or_else(|| "expected $t:tt forwarding macro to fail closed".to_owned())?;
    assert!(
        tt_err.contains("unsupported item macro invocation `emit_tt!`"),
        "unexpected error: {tt_err}"
    );

    // Shadowing an earlier safe macro with an unsafe macro in a child module MUST fail closed.
    dir.write(
        "crates/demo-rt/src/lib.rs",
        concat!(
            "pub trait ClockPort {}\n",
            "macro_rules! m { () => {}; }\n",
            "mod child {\n",
            "    macro_rules! m { () => { pub trait HiddenPort {} }; }\n",
            "    m!();\n",
            "}\n",
        ),
    )?;
    let shadow_err = super::check_port_parity_with(&dir.path, &manifest)
        .err()
        .ok_or_else(|| "expected shadowed unsafe macro in child mod to fail closed".to_owned())?;
    assert!(
        shadow_err.contains("unsupported item macro invocation `m!`"),
        "unexpected error: {shadow_err}"
    );

    // Safe macro in one Cargo target (`src/lib.rs`) MUST NOT leak into another (`src/main.rs`).
    dir.write(
        "crates/demo-rt/src/lib.rs",
        "pub trait ClockPort {}\nmacro_rules! helper { ($ty:ty) => { impl Copy for $ty {} }; }\n",
    )?;
    dir.write("crates/demo-rt/src/main.rs", "helper!(u8);\nfn main() {}\n")?;
    let target_err = super::check_port_parity_with(&dir.path, &manifest)
        .err()
        .ok_or_else(|| "expected safe macro in lib.rs not to leak into main.rs".to_owned())?;
    assert!(
        target_err.contains("unsupported item macro invocation `helper!`"),
        "unexpected error: {target_err}"
    );

    // Safe non-forwarding `$ty:ty` macro invoked in the same scope succeeds.
    dir.write("crates/demo-rt/src/main.rs", "fn main() {}\n")?;
    dir.write(
        "crates/demo-rt/src/lib.rs",
        concat!(
            "pub trait ClockPort {}\n",
            "trait Marker {}\n",
            "macro_rules! impl_marker { ($($ty:ty),+) => { $(impl Marker for $ty {})+ }; }\n",
            "impl_marker!(u8, u16);\n",
        ),
    )?;
    assert_eq!(super::check_port_parity_with(&dir.path, &manifest), Ok(()));

    Ok(())
}

#[test]
fn constructor_scan_resolves_type_aliases_in_return_types() -> Result<(), String> {
    let comp = setup_composition_root_fixture("ctor-return-alias")?;
    let concrete = [
        super::ConcreteRealWorldPort {
            crate_name: "demo-cli",
            type_name: "StdProcessRunner",
            defining_file: "crates/demo-cli/src/runner.rs",
            implemented_ports: &[],
        },
        super::ConcreteRealWorldPort {
            crate_name: "demo-rt",
            type_name: "SystemClock",
            defining_file: "crates/demo-rt/src/clock.rs",
            implemented_ports: &[],
        },
    ];
    let allowlist = [super::CompositionRootAllowance {
        rel_file: "apps/demo-app/src/lib.rs",
        allowed_ports: &["StdProcessRunner", "SystemClock"],
    }];

    comp.write(
        "crates/demo-rt/src/clock.rs",
        concat!(
            "pub trait ClockPort { fn now(&self) -> u64; }\n",
            "#[derive(Clone, Default)]\n",
            "pub struct SystemClock;\n",
            "pub type ClockAlias = SystemClock;\n",
            "pub type ClockResult = Result<ClockAlias, ()>;\n",
            "impl SystemClock {\n",
            "    pub fn new() -> Self { SystemClock }\n",
            "    pub fn build() -> ClockAlias { SystemClock }\n",
            "    pub fn try_build() -> ClockResult { Ok(SystemClock) }\n",
            "    pub fn read_readonly() -> u64 { 0 }\n",
            "}\n",
            "impl ClockPort for SystemClock {\n",
            "    fn now(&self) -> u64 { 0 }\n",
            "}\n",
        ),
    )?;

    for (label, snippet) in [
        (
            "direct return alias constructor",
            "use demo_rt::SystemClock;\npub fn bad() { let _ = SystemClock::build(); }\n",
        ),
        (
            "chained Result return alias constructor",
            "use demo_rt::SystemClock;\npub fn bad() { let _ = SystemClock::try_build(); }\n",
        ),
    ] {
        comp.write("crates/demo-core/src/lib.rs", snippet)?;
        let err = super::check_composition_root_isolation_with(&comp.path, &concrete, &allowlist)
            .err()
            .ok_or_else(|| format!("expected `{label}` to fail composition isolation"))?;
        assert!(
            err.contains("crates/demo-core/src/lib.rs") && err.contains("demo-rt::SystemClock"),
            "case `{label}` got unexpected error: {err}"
        );
    }

    Ok(())
}

#[test]
fn constructor_scan_classifies_derived_non_constructors_and_unresolved_calls() -> Result<(), String>
{
    let comp = setup_composition_root_fixture("ctor-derived-traits")?;
    let concrete = [
        super::ConcreteRealWorldPort {
            crate_name: "demo-cli",
            type_name: "StdProcessRunner",
            defining_file: "crates/demo-cli/src/runner.rs",
            implemented_ports: &[],
        },
        super::ConcreteRealWorldPort {
            crate_name: "demo-rt",
            type_name: "SystemClock",
            defining_file: "crates/demo-rt/src/clock.rs",
            implemented_ports: &[],
        },
    ];
    let allowlist = [super::CompositionRootAllowance {
        rel_file: "apps/demo-app/src/lib.rs",
        allowed_ports: &["StdProcessRunner", "SystemClock"],
    }];

    comp.write(
        "crates/demo-rt/src/clock.rs",
        concat!(
            "pub trait ClockPort { fn now(&self) -> u64; }\n",
            "#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]\n",
            "pub struct SystemClock;\n",
            "impl SystemClock {\n",
            "    pub fn new() -> Self { SystemClock }\n",
            "    pub fn read_readonly() -> u64 { 0 }\n",
            "}\n",
            "impl ClockPort for SystemClock {\n",
            "    fn now(&self) -> u64 { 0 }\n",
            "}\n",
        ),
    )?;

    let info = super::verify_concrete_port_definition_exists(&comp.path, concrete[1])?;
    assert_eq!(info.classify_assoc("new"), super::AssocCallKind::KnownConstructor);
    assert_eq!(info.classify_assoc("default"), super::AssocCallKind::KnownConstructor);
    assert_eq!(info.classify_assoc("eq"), super::AssocCallKind::KnownNonConstructor);
    assert_eq!(info.classify_assoc("clone"), super::AssocCallKind::KnownNonConstructor);
    assert_eq!(info.classify_assoc("cmp"), super::AssocCallKind::KnownNonConstructor);
    assert_eq!(info.classify_assoc("hash"), super::AssocCallKind::KnownNonConstructor);
    assert_eq!(info.classify_assoc("fmt"), super::AssocCallKind::KnownNonConstructor);
    assert_eq!(info.classify_assoc("unknown_ext_ctor"), super::AssocCallKind::Unresolved);

    // Derived trait non-constructing associated calls must NOT false-positive.
    comp.write(
            "crates/demo-core/src/lib.rs",
            concat!(
                "use core::fmt::{self, Debug};\n",
                "use core::hash::{Hash, Hasher};\n",
                "use demo_rt::SystemClock;\n",
                "pub fn inspect(left: &SystemClock, right: &SystemClock, h: &mut impl Hasher, f: &mut fmt::Formatter<'_>) {\n",
                "    let _ = SystemClock::eq(left, right);\n",
                "    let _ = SystemClock::ne(left, right);\n",
                "    let _ = SystemClock::clone(left);\n",
                "    let _ = SystemClock::cmp(left, right);\n",
                "    let _ = SystemClock::partial_cmp(left, right);\n",
                "    let _ = SystemClock::hash(left, h);\n",
                "    let _ = SystemClock::fmt(left, f);\n",
                "    let _ = <SystemClock as PartialEq>::eq(left, right);\n",
                "    let _ = <SystemClock as Clone>::clone(left);\n",
                "}\n",
            ),
        )?;
    assert_eq!(
        super::check_composition_root_isolation_with(&comp.path, &concrete, &allowlist),
        Ok(())
    );

    // Derived `Default::default` and unresolved associated calls still fail closed.
    for (label, snippet) in [
        (
            "derived Default::default",
            "use demo_rt::SystemClock;\npub fn bad() { let _ = SystemClock::default(); }\n",
        ),
        (
            "unresolved associated call",
            "use demo_rt::SystemClock;\npub fn bad() { let _ = SystemClock::unknown_ext_ctor(); }\n",
        ),
    ] {
        comp.write("crates/demo-core/src/lib.rs", snippet)?;
        let err = super::check_composition_root_isolation_with(&comp.path, &concrete, &allowlist)
            .err()
            .ok_or_else(|| format!("expected `{label}` to fail composition isolation"))?;
        assert!(
            err.contains("crates/demo-core/src/lib.rs") && err.contains("demo-rt::SystemClock"),
            "case `{label}` got unexpected error: {err}"
        );
    }

    Ok(())
}

#[test]
fn cfg_parser_accepts_trailing_comma_in_literal_cfg_predicates() -> Result<(), String> {
    let dir = TempDir::new("cfg-trailing-comma")?;
    dir.write("crates/demo-rt/Cargo.toml", "[package]\nname = \"demo-rt\"\n")?;
    dir.write("crates/demo-rt/src/lib.rs", "pub trait ClockPort {}\n")?;
    dir.write("crates/symbiote-sim/Cargo.toml", "[package]\nname = \"symbiote-sim\"\n")?;
    let manifest = [super::PublicTraitManifestEntry {
        crate_name: "demo-rt",
        trait_name: "ClockPort",
        kind: super::PublicTraitKind::Port,
    }];

    for (label, sim_src) in [
        (
            "literal false with trailing comma",
            "struct Sim;\n#[cfg(false,)]\nimpl demo_rt::ClockPort for Sim {}\n",
        ),
        (
            "cfg(test,) with trailing comma",
            "struct Sim;\n#[cfg(test,)]\nimpl demo_rt::ClockPort for Sim {}\n",
        ),
        (
            "cfg_attr nested cfg(false,) with trailing comma",
            "struct Sim;\n#[cfg_attr(all(), cfg(false,))]\nimpl demo_rt::ClockPort for Sim {}\n",
        ),
    ] {
        dir.write("crates/symbiote-sim/src/lib.rs", sim_src)?;
        let err = super::check_port_parity_with(&dir.path, &manifest)
            .err()
            .ok_or_else(|| format!("expected `{label}` not to satisfy parity"))?;
        assert!(err.contains("demo-rt::ClockPort"), "case `{label}` got unexpected error: {err}");
    }

    // `#[cfg(true,)]` remains reachable and satisfies parity.
    dir.write(
        "crates/symbiote-sim/src/lib.rs",
        "struct Sim;\n#[cfg(true,)]\nimpl demo_rt::ClockPort for Sim {}\n",
    )?;
    assert_eq!(super::check_port_parity_with(&dir.path, &manifest), Ok(()));

    // Malformed trailing tokens after the comma are still rejected by `parse_cfg_expr_tokens`.
    let extra_tokens: proc_macro2::TokenStream =
        "false, extra".parse().map_err(|err| format!("failed to lex test tokens: {err}"))?;
    assert_eq!(super::parse_cfg_expr_tokens(extra_tokens), None);

    Ok(())
}

#[test]
fn dpll_budget_exhaustion_returns_indeterminate_and_blocks_sim_parity() -> Result<(), String> {
    // Eight independent `any(aN, bN)` clauses followed by four contradictory `(c, d)` clauses
    // exhaust the 256-split DPLL budget and must return `Indeterminate` (never `Sat`).
    let hard_cfg = concat!(
        "all(",
        "any(a0, b0), any(a1, b1), any(a2, b2), any(a3, b3), ",
        "any(a4, b4), any(a5, b5), any(a6, b6), any(a7, b7), ",
        "any(c, d), any(c, not(d)), any(not(c), d), any(not(c), not(d))",
        ")"
    );
    let tokens: proc_macro2::TokenStream =
        hard_cfg.parse().map_err(|err| format!("failed to lex hard cfg predicate: {err}"))?;
    let parsed = super::parse_cfg_expr_tokens(tokens)
        .ok_or_else(|| "expected hard cfg predicate to parse".to_owned())?;
    assert_eq!(parsed.satisfiability(), super::Satisfiability::Indeterminate);
    assert!(!parsed.is_definitely_satisfiable());
    assert!(parsed.is_possibly_satisfiable());

    let dir = TempDir::new("dpll-indeterminate-parity")?;
    dir.write("crates/demo-rt/Cargo.toml", "[package]\nname = \"demo-rt\"\n")?;
    dir.write("crates/demo-rt/src/lib.rs", "pub trait ClockPort {}\n")?;
    dir.write("crates/symbiote-sim/Cargo.toml", "[package]\nname = \"symbiote-sim\"\n")?;
    dir.write(
        "crates/symbiote-sim/src/lib.rs",
        &format!("struct Sim;\n#[cfg({hard_cfg})]\nimpl demo_rt::ClockPort for Sim {{}}\n"),
    )?;
    let manifest = [super::PublicTraitManifestEntry {
        crate_name: "demo-rt",
        trait_name: "ClockPort",
        kind: super::PublicTraitKind::Port,
    }];
    let err = super::check_port_parity_with(&dir.path, &manifest)
        .err()
        .ok_or_else(|| "expected indeterminate cfg impl not to credit parity".to_owned())?;
    assert!(err.contains("demo-rt::ClockPort"), "unexpected error: {err}");

    // A genuinely satisfiable cfg impl still credits simulator parity.
    dir.write(
            "crates/symbiote-sim/src/lib.rs",
            "struct Sim;\n#[cfg(all(feature = \"a\", not(feature = \"b\")))]\nimpl demo_rt::ClockPort for Sim {}\n",
        )?;
    assert_eq!(super::check_port_parity_with(&dir.path, &manifest), Ok(()));

    Ok(())
}

#[test]
fn custom_bin_root_resolves_nested_submodules_without_bin_dir_heuristic() -> Result<(), String> {
    let dir = TempDir::new("custom-bin-nested-mod")?;
    dir.write("crates/demo-rt/Cargo.toml", "[package]\nname = \"demo-rt\"\n")?;
    dir.write("crates/demo-rt/src/lib.rs", "pub trait ClockPort {}\n")?;
    dir.write(
        "crates/symbiote-sim/Cargo.toml",
        concat!(
            "[package]\n",
            "name = \"symbiote-sim\"\n",
            "autolib = false\n",
            "autobins = false\n",
            "[[bin]]\n",
            "name = \"tool\"\n",
            "path = \"src/bin/tool.rs\"\n",
        ),
    )?;
    dir.write("crates/symbiote-sim/src/bin/tool.rs", "mod child;\nfn main() {}\n")?;
    dir.write("crates/symbiote-sim/src/bin/child.rs", "mod nested;\n")?;
    // Disconnected `src/bin/nested.rs` must NOT satisfy parity.
    dir.write(
        "crates/symbiote-sim/src/bin/nested.rs",
        "struct Disconnected;\nimpl demo_rt::ClockPort for Disconnected {}\n",
    )?;
    dir.write("crates/symbiote-sim/src/bin/child/nested.rs", "pub struct Empty;\n")?;
    let manifest = [super::PublicTraitManifestEntry {
        crate_name: "demo-rt",
        trait_name: "ClockPort",
        kind: super::PublicTraitKind::Port,
    }];
    let err = super::check_port_parity_with(&dir.path, &manifest).err().ok_or_else(|| {
        "expected disconnected src/bin/nested.rs not to satisfy parity".to_owned()
    })?;
    assert!(err.contains("demo-rt::ClockPort"), "unexpected error: {err}");

    // Actual `src/bin/child/nested.rs` implementation satisfies parity.
    dir.write(
        "crates/symbiote-sim/src/bin/child/nested.rs",
        "struct RealSim;\nimpl demo_rt::ClockPort for RealSim {}\n",
    )?;
    assert_eq!(super::check_port_parity_with(&dir.path, &manifest), Ok(()));

    // Same nested module resolution applies to composition-root isolation.
    let comp = setup_composition_root_fixture("custom-bin-nested-comp")?;
    let concrete = [
        super::ConcreteRealWorldPort {
            crate_name: "demo-cli",
            type_name: "StdProcessRunner",
            defining_file: "crates/demo-cli/src/runner.rs",
            implemented_ports: &[],
        },
        super::ConcreteRealWorldPort {
            crate_name: "demo-rt",
            type_name: "SystemClock",
            defining_file: "crates/demo-rt/src/clock.rs",
            implemented_ports: &[],
        },
    ];
    let allowlist = [super::CompositionRootAllowance {
        rel_file: "apps/demo-app/src/lib.rs",
        allowed_ports: &["StdProcessRunner", "SystemClock"],
    }];
    comp.write(
        "crates/demo-core/Cargo.toml",
        concat!(
            "[package]\n",
            "name = \"demo-core\"\n",
            "autolib = false\n",
            "autobins = false\n",
            "[[bin]]\n",
            "name = \"tool\"\n",
            "path = \"src/bin/tool.rs\"\n",
        ),
    )?;
    comp.write("crates/demo-core/src/bin/tool.rs", "mod child;\nfn main() {}\n")?;
    comp.write("crates/demo-core/src/bin/child.rs", "mod nested;\n")?;
    comp.write(
        "crates/demo-core/src/bin/nested.rs",
        "pub fn disconnected() { let _ = demo_rt::SystemClock::new(); }\n",
    )?;
    comp.write("crates/demo-core/src/bin/child/nested.rs", "pub fn clean() {}\n")?;
    assert_eq!(
        super::check_composition_root_isolation_with(&comp.path, &concrete, &allowlist),
        Ok(())
    );
    comp.write(
        "crates/demo-core/src/bin/child/nested.rs",
        "pub fn bad() { let _ = demo_rt::SystemClock::new(); }\n",
    )?;
    let comp_err = super::check_composition_root_isolation_with(&comp.path, &concrete, &allowlist)
        .err()
        .ok_or_else(|| "expected nested src/bin/child/nested.rs construction to fail".to_owned())?;
    assert!(
        comp_err.contains("crates/demo-core/src/bin/child/nested.rs")
            && comp_err.contains("demo-rt::SystemClock"),
        "unexpected error: {comp_err}"
    );

    Ok(())
}

#[test]
fn included_files_resolve_child_modules_relative_to_included_directory() -> Result<(), String> {
    let dir = TempDir::new("included-mod-base-dir")?;
    dir.write("crates/demo-rt/Cargo.toml", "[package]\nname = \"demo-rt\"\n")?;
    dir.write("crates/demo-rt/src/lib.rs", "pub trait ClockPort {}\n")?;
    dir.write("crates/symbiote-sim/Cargo.toml", "[package]\nname = \"symbiote-sim\"\n")?;
    dir.write(
        "crates/symbiote-sim/src/lib.rs",
        "use demo_rt::ClockPort as RealClock;\ninclude!(\"generated/items.inc\");\n",
    )?;
    dir.write(
        "crates/symbiote-sim/src/generated/items.inc",
        "#[path = \"leaf.rs\"]\nmod child;\n",
    )?;
    // Wrong `src/leaf.rs` must NOT satisfy parity.
    dir.write(
        "crates/symbiote-sim/src/leaf.rs",
        "struct Wrong;\nimpl super::RealClock for Wrong {}\n",
    )?;
    dir.write("crates/symbiote-sim/src/generated/leaf.rs", "pub struct Empty;\n")?;
    let manifest = [super::PublicTraitManifestEntry {
        crate_name: "demo-rt",
        trait_name: "ClockPort",
        kind: super::PublicTraitKind::Port,
    }];
    let err = super::check_port_parity_with(&dir.path, &manifest).err().ok_or_else(|| {
        "expected src/leaf.rs not to satisfy parity for included #[path] mod".to_owned()
    })?;
    assert!(err.contains("demo-rt::ClockPort"), "unexpected error: {err}");

    // Actual `src/generated/leaf.rs` shares enclosing lexical scope (`super::RealClock`)
    // and satisfies parity.
    dir.write(
        "crates/symbiote-sim/src/generated/leaf.rs",
        "struct Right;\nimpl super::RealClock for Right {}\n",
    )?;
    assert_eq!(super::check_port_parity_with(&dir.path, &manifest), Ok(()));

    // Same rule applies to composition-root isolation for included `#[path]` and plain `mod`.
    let comp = setup_composition_root_fixture("included-mod-base-dir-comp")?;
    let concrete = [
        super::ConcreteRealWorldPort {
            crate_name: "demo-cli",
            type_name: "StdProcessRunner",
            defining_file: "crates/demo-cli/src/runner.rs",
            implemented_ports: &[],
        },
        super::ConcreteRealWorldPort {
            crate_name: "demo-rt",
            type_name: "SystemClock",
            defining_file: "crates/demo-rt/src/clock.rs",
            implemented_ports: &[],
        },
    ];
    let allowlist = [super::CompositionRootAllowance {
        rel_file: "apps/demo-app/src/lib.rs",
        allowed_ports: &["StdProcessRunner", "SystemClock"],
    }];
    comp.write(
        "crates/demo-core/src/lib.rs",
        "use demo_rt::SystemClock as Real;\ninclude!(\"generated/items.inc\");\n",
    )?;
    comp.write("crates/demo-core/src/generated/items.inc", "#[path = \"leaf.rs\"]\nmod child;\n")?;
    comp.write("crates/demo-core/src/leaf.rs", "pub fn wrong() { let _ = super::Real::new(); }\n")?;
    comp.write("crates/demo-core/src/generated/leaf.rs", "pub fn clean() {}\n")?;
    assert_eq!(
        super::check_composition_root_isolation_with(&comp.path, &concrete, &allowlist),
        Ok(())
    );
    comp.write(
        "crates/demo-core/src/generated/leaf.rs",
        "pub fn bad() { let _ = super::Real::new(); }\n",
    )?;
    let comp_err = super::check_composition_root_isolation_with(&comp.path, &concrete, &allowlist)
        .err()
        .ok_or_else(|| {
            "expected src/generated/leaf.rs construction to fail isolation".to_owned()
        })?;
    assert!(
        comp_err.contains("crates/demo-core/src/generated/leaf.rs")
            && comp_err.contains("demo-rt::SystemClock"),
        "unexpected error: {comp_err}"
    );

    // Plain `mod plain;` inside an included file also resolves relative to `src/generated/`.
    comp.write("crates/demo-core/src/generated/items.inc", "mod plain;\n")?;
    comp.write(
        "crates/demo-core/src/generated/plain.rs",
        "pub fn bad() { let _ = super::Real::new(); }\n",
    )?;
    let plain_err = super::check_composition_root_isolation_with(&comp.path, &concrete, &allowlist)
        .err()
        .ok_or_else(|| {
            "expected src/generated/plain.rs construction to fail isolation".to_owned()
        })?;
    assert!(
        plain_err.contains("crates/demo-core/src/generated/plain.rs")
            && plain_err.contains("demo-rt::SystemClock"),
        "unexpected error: {plain_err}"
    );

    Ok(())
}

#[test]
fn function_local_super_imports_preserve_enclosing_module_ancestry() -> Result<(), String> {
    let comp = setup_composition_root_fixture("fn-local-super-ancestry")?;
    let concrete = [
        super::ConcreteRealWorldPort {
            crate_name: "demo-cli",
            type_name: "StdProcessRunner",
            defining_file: "crates/demo-cli/src/runner.rs",
            implemented_ports: &[],
        },
        super::ConcreteRealWorldPort {
            crate_name: "demo-rt",
            type_name: "SystemClock",
            defining_file: "crates/demo-rt/src/clock.rs",
            implemented_ports: &[],
        },
    ];
    let allowlist = [super::CompositionRootAllowance {
        rel_file: "apps/demo-app/src/lib.rs",
        allowed_ports: &["StdProcessRunner", "SystemClock"],
    }];

    for (label, snippet) in [
        (
            "function-local use super::SystemClock",
            concat!(
                "use demo_cli::*;\n",
                "use demo_rt::*;\n",
                "mod child {\n",
                "    pub fn bad() {\n",
                "        use super::SystemClock;\n",
                "        let _ = SystemClock::new();\n",
                "    }\n",
                "}\n",
            ),
        ),
        (
            "function-local use super::super::*",
            concat!(
                "use demo_cli::*;\n",
                "use demo_rt::*;\n",
                "mod mid {\n",
                "    mod leaf {\n",
                "        pub fn bad() {\n",
                "            use super::super::*;\n",
                "            let _ = SystemClock::new();\n",
                "        }\n",
                "    }\n",
                "}\n",
            ),
        ),
        (
            "nested block use super::SystemClock",
            concat!(
                "use demo_cli::*;\n",
                "use demo_rt::*;\n",
                "mod child {\n",
                "    pub fn bad() {\n",
                "        {\n",
                "            use super::SystemClock;\n",
                "            let _ = SystemClock::new();\n",
                "        }\n",
                "    }\n",
                "}\n",
            ),
        ),
    ] {
        comp.write("crates/demo-core/src/lib.rs", snippet)?;
        let err = super::check_composition_root_isolation_with(&comp.path, &concrete, &allowlist)
            .err()
            .ok_or_else(|| format!("expected `{label}` to fail composition isolation"))?;
        assert!(
            err.contains("crates/demo-core/src/lib.rs") && err.contains("demo-rt::SystemClock"),
            "case `{label}` got unexpected error: {err}"
        );
    }

    Ok(())
}

#[test]
fn self_qualified_included_local_module_cannot_masquerade_as_external_crate() -> Result<(), String>
{
    let dir = TempDir::new("self-local-mod-shadow")?;
    dir.write("crates/demo-rt/Cargo.toml", "[package]\nname = \"demo-rt\"\n")?;
    dir.write("crates/demo-rt/src/lib.rs", "pub trait ClockPort {}\n")?;
    dir.write("crates/symbiote-sim/Cargo.toml", "[package]\nname = \"symbiote-sim\"\n")?;
    dir.write(
        "crates/symbiote-sim/src/local_mod.inc",
        "mod demo_rt {\n    pub(super) trait ClockPort {}\n}\n",
    )?;
    dir.write(
        "crates/symbiote-sim/src/lib.rs",
        concat!(
            "include!(\"local_mod.inc\");\n",
            "use self::demo_rt::ClockPort;\n",
            "struct Sim;\n",
            "impl ClockPort for Sim {}\n",
        ),
    )?;
    let manifest = [super::PublicTraitManifestEntry {
        crate_name: "demo-rt",
        trait_name: "ClockPort",
        kind: super::PublicTraitKind::Port,
    }];
    let err = super::check_port_parity_with(&dir.path, &manifest).err().ok_or_else(|| {
        "expected included local mod demo_rt via self:: not to satisfy parity".to_owned()
    })?;
    assert!(err.contains("demo-rt::ClockPort"), "unexpected error: {err}");

    // Direct `impl self::demo_rt::ClockPort for Sim {}` also must not masquerade as external.
    dir.write(
        "crates/symbiote-sim/src/lib.rs",
        concat!(
            "include!(\"local_mod.inc\");\n",
            "struct Sim;\n",
            "impl self::demo_rt::ClockPort for Sim {}\n",
        ),
    )?;
    let direct_err =
        super::check_port_parity_with(&dir.path, &manifest).err().ok_or_else(|| {
            "expected direct self::demo_rt::ClockPort not to satisfy parity".to_owned()
        })?;
    assert!(direct_err.contains("demo-rt::ClockPort"), "unexpected error: {direct_err}");

    // Explicit leading-colon `use ::demo_rt::ClockPort;` bypasses local `mod demo_rt`.
    dir.write(
        "crates/symbiote-sim/src/lib.rs",
        concat!(
            "include!(\"local_mod.inc\");\n",
            "use ::demo_rt::ClockPort;\n",
            "struct Sim;\n",
            "impl ClockPort for Sim {}\n",
        ),
    )?;
    assert_eq!(super::check_port_parity_with(&dir.path, &manifest), Ok(()));

    // Legitimate `use demo_rt as rt; use self::rt::ClockPort;` still resolves to `demo_rt`.
    dir.write(
        "crates/symbiote-sim/src/lib.rs",
        concat!(
            "use demo_rt as rt;\n",
            "use self::rt::ClockPort;\n",
            "struct Sim;\n",
            "impl ClockPort for Sim {}\n",
        ),
    )?;
    assert_eq!(super::check_port_parity_with(&dir.path, &manifest), Ok(()));

    Ok(())
}

#[test]
fn conditional_include_imports_do_not_leak_across_contradictory_cfgs() -> Result<(), String> {
    let dir = TempDir::new("cond-include-import-cfg")?;
    dir.write("crates/demo-rt/Cargo.toml", "[package]\nname = \"demo-rt\"\n")?;
    dir.write("crates/demo-rt/src/lib.rs", "pub trait ClockPort {}\n")?;
    dir.write("crates/symbiote-sim/Cargo.toml", "[package]\nname = \"symbiote-sim\"\n")?;
    dir.write("crates/symbiote-sim/src/imports.inc", "use demo_rt::ClockPort as Bound;\n")?;
    dir.write(
        "crates/symbiote-sim/src/lib.rs",
        concat!(
            "#[cfg(feature = \"x\")]\n",
            "include!(\"imports.inc\");\n",
            "#[cfg(not(feature = \"x\"))]\n",
            "trait Bound {}\n",
            "struct Sim;\n",
            "#[cfg(not(feature = \"x\"))]\n",
            "impl Bound for Sim {}\n",
        ),
    )?;
    let manifest = [super::PublicTraitManifestEntry {
        crate_name: "demo-rt",
        trait_name: "ClockPort",
        kind: super::PublicTraitKind::Port,
    }];
    let err = super::check_port_parity_with(&dir.path, &manifest).err().ok_or_else(|| {
        "expected conditional include import not to leak into contradictory cfg impl".to_owned()
    })?;
    assert!(err.contains("demo-rt::ClockPort"), "unexpected error: {err}");

    // Direct conditional `use` also must not leak into contradictory `#[cfg(not(...))]` impl.
    dir.write(
        "crates/symbiote-sim/src/lib.rs",
        concat!(
            "#[cfg(feature = \"x\")]\n",
            "use demo_rt::ClockPort as Bound;\n",
            "#[cfg(not(feature = \"x\"))]\n",
            "trait Bound {}\n",
            "struct Sim;\n",
            "#[cfg(not(feature = \"x\"))]\n",
            "impl Bound for Sim {}\n",
        ),
    )?;
    let direct_err =
        super::check_port_parity_with(&dir.path, &manifest).err().ok_or_else(|| {
            "expected conditional use import not to leak into contradictory cfg impl".to_owned()
        })?;
    assert!(direct_err.contains("demo-rt::ClockPort"), "unexpected error: {direct_err}");

    // Matching `#[cfg(feature = "x")]` on both include and impl satisfies parity.
    dir.write(
        "crates/symbiote-sim/src/lib.rs",
        concat!(
            "#[cfg(feature = \"x\")]\n",
            "include!(\"imports.inc\");\n",
            "#[cfg(not(feature = \"x\"))]\n",
            "trait Bound {}\n",
            "struct Sim;\n",
            "#[cfg(feature = \"x\")]\n",
            "impl Bound for Sim {}\n",
        ),
    )?;
    assert_eq!(super::check_port_parity_with(&dir.path, &manifest), Ok(()));

    Ok(())
}

#[test]
fn import_candidate_retention_does_not_truncate_at_64_and_fails_closed_on_overflow()
-> Result<(), String> {
    let comp = setup_composition_root_fixture("many-glob-candidates")?;
    let concrete = [
        super::ConcreteRealWorldPort {
            crate_name: "demo-cli",
            type_name: "StdProcessRunner",
            defining_file: "crates/demo-cli/src/runner.rs",
            implemented_ports: &[],
        },
        super::ConcreteRealWorldPort {
            crate_name: "demo-rt",
            type_name: "SystemClock",
            defining_file: "crates/demo-rt/src/clock.rs",
            implemented_ports: &[],
        },
    ];
    let allowlist = [super::CompositionRootAllowance {
        rel_file: "apps/demo-app/src/lib.rs",
        allowed_ports: &["StdProcessRunner", "SystemClock"],
    }];

    // 63 unrelated globs followed by `demo_rt::*` puts `demo_rt::clock::SystemClock`
    // at candidate slot #65 (after raw `clock::SystemClock`), which must still be caught.
    let mut src = String::new();
    for idx in 0..63 {
        use std::fmt::Write as _;
        let _ = writeln!(src, "use unrelated_{idx}::*;");
    }
    src.push_str("use demo_rt::*;\n");
    src.push_str("type ClockAlias = clock::SystemClock;\n");
    src.push_str("pub fn bad() { let _ = ClockAlias::new(); }\n");
    comp.write("crates/demo-core/src/lib.rs", &src)?;
    let err = super::check_composition_root_isolation_with(&comp.path, &concrete, &allowlist)
        .err()
        .ok_or_else(|| "expected candidate #65 after 63 unrelated globs to fail".to_owned())?;
    assert!(
        err.contains("crates/demo-core/src/lib.rs") && err.contains("demo-rt::SystemClock"),
        "unexpected error: {err}"
    );

    // Overflowing the bounded candidate collector returns an explicit fail-closed diagnostic.
    let mut resolved = Vec::new();
    super::push_unique_resolved_bounded(
        &mut resolved,
        vec!["a".to_owned()],
        super::CfgExpr::True,
        1,
    )?;
    let overflow_err = super::push_unique_resolved_bounded(
        &mut resolved,
        vec!["b".to_owned()],
        super::CfgExpr::True,
        1,
    )
    .err()
    .ok_or_else(|| "expected bounded candidate overflow to return error".to_owned())?;
    assert!(
        overflow_err.contains("incomplete import resolution"),
        "unexpected overflow error: {overflow_err}"
    );

    let mut targets = Vec::new();
    super::push_unique_target_bounded(
        &mut targets,
        super::ImportTarget {
            path: vec!["a".to_owned()],
            absolute: false,
            cfg: super::CfgExpr::True,
        },
        1,
    )?;
    let target_overflow_err = super::push_unique_target_bounded(
        &mut targets,
        super::ImportTarget {
            path: vec!["b".to_owned()],
            absolute: false,
            cfg: super::CfgExpr::True,
        },
        1,
    )
    .err()
    .ok_or_else(|| "expected bounded target overflow to return error".to_owned())?;
    assert!(
        target_overflow_err.contains("incomplete import resolution"),
        "unexpected target overflow error: {target_overflow_err}"
    );

    Ok(())
}

#[test]
fn reexport_fixpoint_resolves_independently_of_module_alphabetical_order() -> Result<(), String> {
    let dir = TempDir::new("reexport-order-independent")?;
    dir.write("crates/demo-rt/Cargo.toml", "[package]\nname = \"demo-rt\"\n")?;
    dir.write("crates/symbiote-sim/Cargo.toml", "[package]\nname = \"symbiote-sim\"\n")?;
    let manifest = [super::PublicTraitManifestEntry {
        crate_name: "demo-rt",
        trait_name: "ClockPort",
        kind: super::PublicTraitKind::Port,
    }];

    // `a` precedes `z` alphabetically in `BTreeMap`, yet `a` explicitly reexports from `z`,
    // which reexports from `inner`, and root globs `a::*`.
    dir.write(
        "crates/demo-rt/src/lib.rs",
        concat!(
            "mod inner { pub trait ClockPort {} }\n",
            "pub mod z { pub use crate::inner::ClockPort; }\n",
            "pub mod a { pub use crate::z::ClockPort; }\n",
            "pub use a::*;\n",
        ),
    )?;
    dir.write(
        "crates/symbiote-sim/src/lib.rs",
        "struct Sim;\nimpl demo_rt::ClockPort for Sim {}\n",
    )?;
    assert_eq!(super::check_port_parity_with(&dir.path, &manifest), Ok(()));

    // Genuine ambiguity between two distinct glob reexports still fails closed.
    dir.write(
        "crates/demo-rt/src/lib.rs",
        concat!(
            "pub mod v2 { pub trait ClockPort {} }\n",
            "pub mod v3 { pub use std::cmp::Eq as ClockPort; }\n",
            "pub use v2::*;\n",
            "pub use v3::*;\n",
        ),
    )?;
    let ambig_err = super::check_port_parity_with(&dir.path, &manifest)
        .err()
        .ok_or_else(|| "expected ambiguous glob reexport at root to fail parity".to_owned())?;
    assert!(ambig_err.contains("demo-rt::ClockPort"), "unexpected error: {ambig_err}");

    Ok(())
}

#[test]
fn speculative_glob_candidates_validate_intermediate_module_paths() -> Result<(), String> {
    let comp = setup_composition_root_fixture("speculative-glob-intermediate")?;
    let concrete = [
        super::ConcreteRealWorldPort {
            crate_name: "demo-cli",
            type_name: "StdProcessRunner",
            defining_file: "crates/demo-cli/src/runner.rs",
            implemented_ports: &[],
        },
        super::ConcreteRealWorldPort {
            crate_name: "demo-rt",
            type_name: "SystemClock",
            defining_file: "crates/demo-rt/src/clock.rs",
            implemented_ports: &[],
        },
    ];
    let allowlist = [super::CompositionRootAllowance {
        rel_file: "apps/demo-app/src/lib.rs",
        allowed_ports: &["StdProcessRunner", "SystemClock"],
    }];

    // `demo_rt::other_crate::SystemClock` does NOT exist in `demo_rt`, so speculative glob
    // expansion must not produce a false positive for `other_crate::SystemClock`.
    comp.write(
        "crates/demo-core/src/lib.rs",
        concat!(
            "use demo_rt::*;\n",
            "type A = other_crate::SystemClock;\n",
            "pub fn ok() { let _ = A::new(); }\n",
        ),
    )?;
    assert_eq!(
        super::check_composition_root_isolation_with(&comp.path, &concrete, &allowlist),
        Ok(())
    );

    // Real `demo_rt::clock::SystemClock` via `use demo_rt::*;` still fails isolation.
    comp.write(
        "crates/demo-core/src/lib.rs",
        concat!(
            "use demo_rt::*;\n",
            "type A = clock::SystemClock;\n",
            "pub fn bad() { let _ = A::new(); }\n",
        ),
    )?;
    let err = super::check_composition_root_isolation_with(&comp.path, &concrete, &allowlist)
        .err()
        .ok_or_else(|| "expected valid demo_rt::clock::SystemClock glob path to fail".to_owned())?;
    assert!(
        err.contains("crates/demo-core/src/lib.rs") && err.contains("demo-rt::SystemClock"),
        "unexpected error: {err}"
    );

    Ok(())
}

#[test]
fn forwarded_ident_metavariables_in_macro_rules_fail_closed() -> Result<(), String> {
    let dir = TempDir::new("macro-rules-ident-forward")?;
    dir.write("crates/demo-rt/Cargo.toml", "[package]\nname = \"demo-rt\"\n")?;
    dir.write("crates/symbiote-sim/Cargo.toml", "[package]\nname = \"symbiote-sim\"\n")?;
    dir.write(
        "crates/symbiote-sim/src/lib.rs",
        "struct Sim;\nimpl demo_rt::ClockPort for Sim {}\n",
    )?;
    let manifest = [super::PublicTraitManifestEntry {
        crate_name: "demo-rt",
        trait_name: "ClockPort",
        kind: super::PublicTraitKind::Port,
    }];

    for (label, lib_src, macro_name) in [
        (
            "forwarded ident emitting pub trait",
            concat!(
                "pub trait ClockPort {}\n",
                "macro_rules! emit { ($kw:ident) => { pub $kw HiddenPort {} }; }\n",
                "emit!(trait);\n",
            ),
            "emit!",
        ),
        (
            "forwarded ident emitting mod",
            concat!(
                "pub trait ClockPort {}\n",
                "macro_rules! emit_mod { ($kw:ident) => { $kw hidden; }; }\n",
                "emit_mod!(mod);\n",
            ),
            "emit_mod!",
        ),
    ] {
        dir.write("crates/demo-rt/src/lib.rs", lib_src)?;
        let err = super::check_port_parity_with(&dir.path, &manifest)
            .err()
            .ok_or_else(|| format!("expected `{label}` to fail closed"))?;
        assert!(
            err.contains(&format!("unsupported item macro invocation `{macro_name}`")),
            "case `{label}` got unexpected error: {err}"
        );
    }

    Ok(())
}

#[test]
fn conditional_macro_rules_definitions_combine_safety_across_cfg_branches() -> Result<(), String> {
    let dir = TempDir::new("macro-rules-cfg-branches")?;
    dir.write("crates/demo-rt/Cargo.toml", "[package]\nname = \"demo-rt\"\n")?;
    dir.write("crates/symbiote-sim/Cargo.toml", "[package]\nname = \"symbiote-sim\"\n")?;
    dir.write(
        "crates/symbiote-sim/src/lib.rs",
        "struct Sim;\nimpl demo_rt::ClockPort for Sim {}\n",
    )?;
    let manifest = [super::PublicTraitManifestEntry {
        crate_name: "demo-rt",
        trait_name: "ClockPort",
        kind: super::PublicTraitKind::Port,
    }];

    // Trait-emitting macro under `cfg(feature = "x")` followed by harmless definition under
    // `cfg(not(feature = "x"))` MUST fail closed on unconditional `m!()`.
    dir.write(
        "crates/demo-rt/src/lib.rs",
        concat!(
            "pub trait ClockPort {}\n",
            "#[cfg(feature = \"x\")]\n",
            "macro_rules! m { () => { pub trait HiddenPort {} }; }\n",
            "#[cfg(not(feature = \"x\"))]\n",
            "macro_rules! m { () => {}; }\n",
            "m!();\n",
        ),
    )?;
    let err = super::check_port_parity_with(&dir.path, &manifest).err().ok_or_else(|| {
        "expected conditional unsafe macro followed by safe complement to fail closed".to_owned()
    })?;
    assert!(err.contains("unsupported item macro invocation `m!`"), "unexpected error: {err}");

    // Invoking `m!()` exclusively under the safe `cfg(not(feature = "x"))` branch succeeds.
    dir.write(
        "crates/demo-rt/src/lib.rs",
        concat!(
            "pub trait ClockPort {}\n",
            "#[cfg(feature = \"x\")]\n",
            "macro_rules! m { () => { pub trait HiddenPort {} }; }\n",
            "#[cfg(not(feature = \"x\"))]\n",
            "macro_rules! m { () => {}; }\n",
            "#[cfg(not(feature = \"x\"))]\n",
            "m!();\n",
        ),
    )?;
    assert_eq!(super::check_port_parity_with(&dir.path, &manifest), Ok(()));

    Ok(())
}

#[test]
fn constructor_scan_resolves_namespace_qualified_return_type_aliases() -> Result<(), String> {
    let comp = setup_composition_root_fixture("ctor-ns-return-alias")?;
    let concrete = [
        super::ConcreteRealWorldPort {
            crate_name: "demo-cli",
            type_name: "StdProcessRunner",
            defining_file: "crates/demo-cli/src/runner.rs",
            implemented_ports: &[],
        },
        super::ConcreteRealWorldPort {
            crate_name: "demo-rt",
            type_name: "SystemClock",
            defining_file: "crates/demo-rt/src/clock.rs",
            implemented_ports: &[],
        },
    ];
    let allowlist = [super::CompositionRootAllowance {
        rel_file: "apps/demo-app/src/lib.rs",
        allowed_ports: &["StdProcessRunner", "SystemClock"],
    }];

    comp.write(
        "crates/demo-rt/src/clock.rs",
        concat!(
            "pub trait ClockPort { fn now(&self) -> u64; }\n",
            "#[derive(Clone, Default)]\n",
            "pub struct SystemClock;\n",
            "mod aliases {\n",
            "    pub type Clock = super::SystemClock;\n",
            "    pub type ClockResult = Result<Clock, ()>;\n",
            "}\n",
            "mod other {\n",
            "    pub type Clock = u64;\n",
            "}\n",
            "impl SystemClock {\n",
            "    pub fn new() -> Self { SystemClock }\n",
            "    pub fn build() -> aliases::Clock { SystemClock }\n",
            "    pub fn try_build() -> aliases::ClockResult { Ok(SystemClock) }\n",
            "    pub fn read_other() -> other::Clock { 0 }\n",
            "}\n",
            "impl ClockPort for SystemClock {\n",
            "    fn now(&self) -> u64 { 0 }\n",
            "}\n",
        ),
    )?;

    let info = super::verify_concrete_port_definition_exists(&comp.path, concrete[1])?;
    assert_eq!(info.classify_assoc("build"), super::AssocCallKind::KnownConstructor);
    assert_eq!(info.classify_assoc("try_build"), super::AssocCallKind::KnownConstructor);
    assert_eq!(info.classify_assoc("read_other"), super::AssocCallKind::KnownNonConstructor);

    // Calling `read_other` (returning `other::Clock = u64`) is NOT a constructor violation.
    comp.write(
        "crates/demo-core/src/lib.rs",
        "use demo_rt::SystemClock;\npub fn ok() { let _ = SystemClock::read_other(); }\n",
    )?;
    assert_eq!(
        super::check_composition_root_isolation_with(&comp.path, &concrete, &allowlist),
        Ok(())
    );

    // Calling `build` or `try_build` (returning `aliases::Clock` / `aliases::ClockResult`) fails.
    for (label, snippet) in [
        (
            "namespace-qualified return alias",
            "use demo_rt::SystemClock;\npub fn bad() { let _ = SystemClock::build(); }\n",
        ),
        (
            "chained namespace-qualified Result alias",
            "use demo_rt::SystemClock;\npub fn bad() { let _ = SystemClock::try_build(); }\n",
        ),
    ] {
        comp.write("crates/demo-core/src/lib.rs", snippet)?;
        let err = super::check_composition_root_isolation_with(&comp.path, &concrete, &allowlist)
            .err()
            .ok_or_else(|| format!("expected `{label}` to fail composition isolation"))?;
        assert!(
            err.contains("crates/demo-core/src/lib.rs") && err.contains("demo-rt::SystemClock"),
            "case `{label}` got unexpected error: {err}"
        );
    }

    Ok(())
}

#[test]
fn trait_alias_cannot_suppress_known_constructor_in_qualified_call() -> Result<(), String> {
    let comp = setup_composition_root_fixture("trait-alias-qualified-ctor")?;
    let concrete = [
        super::ConcreteRealWorldPort {
            crate_name: "demo-cli",
            type_name: "StdProcessRunner",
            defining_file: "crates/demo-cli/src/runner.rs",
            implemented_ports: &[],
        },
        super::ConcreteRealWorldPort {
            crate_name: "demo-rt",
            type_name: "SystemClock",
            defining_file: "crates/demo-rt/src/clock.rs",
            implemented_ports: &[],
        },
    ];
    let allowlist = [super::CompositionRootAllowance {
        rel_file: "apps/demo-app/src/lib.rs",
        allowed_ports: &["StdProcessRunner", "SystemClock"],
    }];

    // Aliasing `core::default::Default as Debug` MUST NOT suppress `<SystemClock as Debug>::default()`.
    for (label, snippet) in [
        (
            "Default aliased as Debug",
            concat!(
                "use core::default::Default as Debug;\n",
                "use demo_rt::SystemClock;\n",
                "pub fn bad() { let _ = <SystemClock as Debug>::default(); }\n",
            ),
        ),
        (
            "custom factory trait aliased as PartialEq",
            concat!(
                "use demo_rt::SystemClock;\n",
                "trait Factory { fn make() -> SystemClock; }\n",
                "use self::Factory as PartialEq;\n",
                "pub fn bad() { let _ = <SystemClock as PartialEq>::make(); }\n",
            ),
        ),
        (
            "local shadowed Debug trait with unknown constructor method",
            concat!(
                "use demo_rt::SystemClock;\n",
                "trait Debug { fn make() -> SystemClock; }\n",
                "pub fn bad() { let _ = <SystemClock as Debug>::make(); }\n",
            ),
        ),
    ] {
        comp.write("crates/demo-core/src/lib.rs", snippet)?;
        let err = super::check_composition_root_isolation_with(&comp.path, &concrete, &allowlist)
            .err()
            .ok_or_else(|| format!("expected `{label}` to fail composition isolation"))?;
        assert!(
            err.contains("crates/demo-core/src/lib.rs") && err.contains("demo-rt::SystemClock"),
            "case `{label}` got unexpected error: {err}"
        );
    }

    // Legitimate aliased `core::fmt::Debug as Dbg` calling verified `fmt` stays allowed.
    comp.write(
        "crates/demo-core/src/lib.rs",
        concat!(
            "use core::fmt::{self, Debug as Dbg};\n",
            "use demo_rt::SystemClock;\n",
            "pub fn ok(clock: &SystemClock, f: &mut fmt::Formatter<'_>) {\n",
            "    let _ = <SystemClock as Dbg>::fmt(clock, f);\n",
            "}\n",
        ),
    )?;
    assert_eq!(
        super::check_composition_root_isolation_with(&comp.path, &concrete, &allowlist),
        Ok(())
    );

    Ok(())
}

#[test]
fn xtask_command_doc_parity_validates_commands_and_planned_annotations() -> Result<(), String> {
    let dir = TempDir::new("xtask-cmd-doc-parity")?;

    // Valid commands, placeholders, bare router mentions, flags, and planned annotations pass.
    dir.write(
            "AGENTS.md",
            concat!(
                "Run `cargo xtask <cmd>` or `cargo xtask` directly.\n",
                "- Active: `cargo xtask check`, `cargo xtask verify`, `cargo xtask primitive-audit --strict`.\n",
                "- Planned: `cargo xtask dst-mutants` — planned (`T-DST-DIFF-MUTANTS`); ",
                "`cargo xtask dst` — planned (`T-DST-GEN-AND-ORACLE-HARDENING`).\n",
            ),
        )?;
    dir.write(
        "docs/guide.md",
        concat!(
            "Run `cargo xtask coverage --report-only` or wrapped planned\n",
            "`cargo xtask future-sweep`\n",
            "(planned (`T-FUTURE`)).\n",
            "```bash\n",
            "cargo xtask rti\n",
            "```\n",
        ),
    )?;
    dir.write("spec/PREFERENCES.md", "Check with `cargo xtask verus`.\n")?;
    dir.write("skills/symbiote-test/SKILL.md", "Run `cargo xtask ci`.\n")?;
    assert_eq!(super::check_xtask_command_doc_parity(&dir.path), Ok(()));

    // Unannotated unimplemented command in AGENTS.md fails.
    dir.write("AGENTS.md", "Run `cargo xtask mutants` locally.\n")?;
    let agents_err = super::check_xtask_command_doc_parity(&dir.path);
    assert!(
        agents_err
            .as_ref()
            .is_err_and(|m| m.contains("cargo xtask mutants") && m.contains("AGENTS.md")),
        "expected AGENTS.md rejection, got: {agents_err:?}"
    );
    dir.write("AGENTS.md", "Run `cargo xtask check`.\n")?;

    // Separate sentence with planned() does NOT excuse an unannotated second sentence.
    dir.write(
        "docs/guide.md",
        "Use `cargo xtask dst` (planned (`T-DST`)). Also run `cargo xtask bogus`.\n",
    )?;
    let sentence_err = super::check_xtask_command_doc_parity(&dir.path);
    assert!(
        sentence_err
            .as_ref()
            .is_err_and(|m| m.contains("cargo xtask bogus") && m.contains("guide.md")),
        "expected separate-sentence rejection, got: {sentence_err:?}"
    );

    // Empty planned () does NOT excuse an unimplemented command.
    dir.write("docs/guide.md", "Use `cargo xtask bogus` (planned ()).\n")?;
    let empty_planned = super::check_xtask_command_doc_parity(&dir.path);
    assert!(
        empty_planned.as_ref().is_err_and(|m| m.contains("cargo xtask bogus")),
        "expected empty planned() rejection, got: {empty_planned:?}"
    );

    // Unknown command inside fenced code block fails.
    dir.write("docs/guide.md", "```bash\ncargo xtask fuzz\n```\n")?;
    let fence_err = super::check_xtask_command_doc_parity(&dir.path);
    assert!(
        fence_err.as_ref().is_err_and(|m| m.contains("cargo xtask fuzz") && m.contains("fenced")),
        "expected fenced block rejection, got: {fence_err:?}"
    );
    dir.write("docs/guide.md", "Run `cargo xtask verify`.\n")?;

    // Unknown command in spec/ and skills/ fails.
    dir.write("spec/PREFERENCES.md", "Enforce via `cargo xtask ghost-check`.\n")?;
    let spec_err = super::check_xtask_command_doc_parity(&dir.path);
    assert!(spec_err.as_ref().is_err_and(|m| m.contains("cargo xtask ghost-check")));
    dir.write("spec/PREFERENCES.md", "Enforce via `cargo xtask verify`.\n")?;

    dir.write("skills/symbiote-test/SKILL.md", "Run `cargo xtask phantom`.\n")?;
    let skill_err = super::check_xtask_command_doc_parity(&dir.path);
    assert!(skill_err.as_ref().is_err_and(|m| m.contains("cargo xtask phantom")));

    Ok(())
}

fn init_temp_git_repo(dir: &Path) -> Result<String, String> {
    for args in [
        vec!["init", "--quiet"],
        vec!["config", "user.email", "test@example.com"],
        vec!["config", "user.name", "Test User"],
        vec!["commit", "--allow-empty", "--quiet", "-m", "Initial commit"],
    ] {
        let status = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(&args)
            .status()
            .map_err(|err| format!("failed to run git {args:?}: {err}"))?;
        if !status.success() {
            return Err(format!("git {args:?} failed with {status}"));
        }
    }
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["rev-parse", "HEAD"])
        .output()
        .map_err(|err| format!("failed to resolve HEAD: {err}"))?;
    if !output.status.success() {
        return Err(format!("git rev-parse HEAD failed with {}", output.status));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

#[test]
fn plan_yaml_provenance_enforces_evidence_and_duplicate_task_ids() -> Result<(), String> {
    let dir = TempDir::new("plan-provenance-ev")?;
    let head_oid = init_temp_git_repo(&dir.path)?;
    let broken_oid = "0ff7b1d452f00000000000000000000000000000";

    // Positive fixture: valid commit OID + evidence / evidence_waived + decision record + allowlisted legacy debt.
    dir.write(
        "plan.yaml",
        &format!(
            concat!(
                "tasks:\n",
                "- id: T-OK-EVIDENCE\n",
                "  status: completed\n",
                "  git_head_revision: {head_oid}\n",
                "  evidence: 'HEAD {head_oid}: cargo xtask ci PASS'\n",
                "- id: T-OK-WAIVED\n",
                "  status: completed\n",
                "  git_head_revision: {head_oid}\n",
                "  evidence_waived: 'docs-only migration'\n",
                "- id: T-OK-DECISION\n",
                "  status: completed\n",
                "  decision:\n",
                "    answer: 'Keep single leaf crate'\n",
                "    decision_maker: 'Dan Kubb'\n",
                "    evidence: 'Recorded in triage'\n",
                "- id: T-LEGACY-DEBT\n",
                "  status: completed\n",
                "  git_head_revision: {broken_oid}\n",
                "- id: T-PENDING\n",
                "  status: pending\n",
            ),
            head_oid = head_oid,
            broken_oid = broken_oid,
        ),
    )?;
    assert_eq!(
        super::check_plan_yaml_provenance_with(&dir.path, &["T-LEGACY-DEBT"], &["T-LEGACY-DEBT"],),
        Ok(())
    );

    // Negative: decision task missing decision.evidence fails.
    dir.write(
        "plan.yaml",
        concat!(
            "tasks:\n",
            "- id: T-BAD-DECISION\n",
            "  status: completed\n",
            "  decision:\n",
            "    answer: 'Keep'\n",
            "    decision_maker: 'Dan Kubb'\n",
        ),
    )?;
    let bad_decision = super::check_plan_yaml_provenance_with(&dir.path, &[], &[]);
    assert!(bad_decision.as_ref().is_err_and(|m| m.contains("T-BAD-DECISION")));

    // Negative: decision task carrying a bogus git_head_revision still fails OID validation.
    dir.write(
        "plan.yaml",
        &format!(
            concat!(
                "tasks:\n",
                "- id: T-BAD-DECISION-OID\n",
                "  status: completed\n",
                "  git_head_revision: {broken_oid}\n",
                "  decision:\n",
                "    answer: 'Keep'\n",
                "    decision_maker: 'Dan Kubb'\n",
                "    evidence: 'Recorded'\n",
            ),
            broken_oid = broken_oid,
        ),
    )?;
    let bad_decision_oid = super::check_plan_yaml_provenance_with(&dir.path, &[], &[]);
    assert!(bad_decision_oid.as_ref().is_err_and(|m| m.contains("T-BAD-DECISION-OID")));

    // Negative: new completed task missing both evidence and evidence_waived fails.
    dir.write(
        "plan.yaml",
        &format!("tasks:\n- id: T-NO-EV\n  status: completed\n  git_head_revision: {head_oid}\n"),
    )?;
    let no_ev = super::check_plan_yaml_provenance_with(&dir.path, &[], &[]);
    assert!(no_ev.as_ref().is_err_and(|m| m.contains("T-NO-EV") && m.contains("evidence:")));

    // Negative: whitespace-only evidence fails.
    dir.write(
            "plan.yaml",
            &format!(
                "tasks:\n- id: T-EMPTY-EV\n  status: completed\n  git_head_revision: {head_oid}\n  evidence: '   '\n"
            ),
        )?;
    let empty_ev = super::check_plan_yaml_provenance_with(&dir.path, &[], &[]);
    assert!(empty_ev.as_ref().is_err_and(|m| m.contains("T-EMPTY-EV")));

    // Negative: duplicate task ID fails.
    dir.write(
            "plan.yaml",
            &format!(
                "tasks:\n- id: T-DUP\n  status: completed\n  git_head_revision: {head_oid}\n  evidence: 'ok'\n- id: T-DUP\n  status: pending\n"
            ),
        )?;
    let dup = super::check_plan_yaml_provenance_with(&dir.path, &[], &[]);
    assert!(dup.as_ref().is_err_and(|m| m.contains("duplicate task `id` `T-DUP`")));

    Ok(())
}

#[test]
fn plan_yaml_provenance_enforces_oid_resolution_and_shrinking_allowlists() -> Result<(), String> {
    let dir = TempDir::new("plan-provenance-oid")?;
    let head_oid = init_temp_git_repo(&dir.path)?;
    let broken_oid = "0ff7b1d452f00000000000000000000000000000";

    // Negative: missing git_head_revision fails.
    dir.write("plan.yaml", "tasks:\n- id: T-NO-OID\n  status: completed\n  evidence: 'ok'\n")?;
    let no_oid = super::check_plan_yaml_provenance_with(&dir.path, &[], &[]);
    assert!(
        no_oid
            .as_ref()
            .is_err_and(|m| m.contains("T-NO-OID") && m.contains("missing `git_head_revision`"))
    );

    // Negative: non-hex ref name fails.
    dir.write(
            "plan.yaml",
            "tasks:\n- id: T-REF-OID\n  status: completed\n  git_head_revision: main\n  evidence: 'ok'\n",
        )?;
    let ref_oid = super::check_plan_yaml_provenance_with(&dir.path, &[], &[]);
    assert!(
        ref_oid
            .as_ref()
            .is_err_and(|m| m.contains("T-REF-OID") && m.contains("invalid OID syntax"))
    );

    // Negative: unresolvable 40-hex commit OID not in allowlist fails.
    dir.write(
            "plan.yaml",
            &format!(
                "tasks:\n- id: T-BAD-OID\n  status: completed\n  git_head_revision: {broken_oid}\n  evidence: 'ok'\n"
            ),
        )?;
    let bad_oid = super::check_plan_yaml_provenance_with(&dir.path, &[], &[]);
    assert!(
        bad_oid
            .as_ref()
            .is_err_and(|m| m.contains("T-BAD-OID") && m.contains("unresolvable commit OID"))
    );

    // Negative: stale broken-OID and missing-evidence allowlist entries fail.
    dir.write(
            "plan.yaml",
            &format!(
                "tasks:\n- id: T-REPAIRED\n  status: completed\n  git_head_revision: {head_oid}\n  evidence: 'ok'\n"
            ),
        )?;
    let stale_oid = super::check_plan_yaml_provenance_with(&dir.path, &["T-REPAIRED"], &[]);
    assert!(stale_oid.as_ref().is_err_and(|m| m.contains("stale PLAN_BROKEN_OID_ALLOWLIST")));

    let stale_ev = super::check_plan_yaml_provenance_with(&dir.path, &[], &["T-REPAIRED"]);
    assert!(stale_ev.as_ref().is_err_and(|m| m.contains("stale PLAN_MISSING_EVIDENCE_ALLOWLIST")));

    Ok(())
}

#[test]
fn architecture_doc_parity_checks_workspace_crates_and_trait_manifest() -> Result<(), String> {
    let dir = TempDir::new("arch-doc-parity")?;
    dir.write("Cargo.toml", "[workspace]\nmembers = [\"crates/*\", \"apps/*\"]\n")?;
    dir.write("crates/symbiote-core/Cargo.toml", "[package]\nname = \"symbiote-core\"\n")?;
    dir.write("crates/symbiote-rt/Cargo.toml", "[package]\nname = \"symbiote-rt\"\n")?;
    dir.write("apps/symbiote/Cargo.toml", "[package]\nname = \"symbiote\"\n")?;

    let manifest = [
        super::PublicTraitManifestEntry {
            crate_name: "symbiote-core",
            trait_name: "CoreTrait",
            kind: super::PublicTraitKind::DomainTrait,
        },
        super::PublicTraitManifestEntry {
            crate_name: "symbiote-rt",
            trait_name: "RtPort",
            kind: super::PublicTraitKind::Port,
        },
    ];

    let valid_doc = "\
# Architecture

Crates: `symbiote-core`, `symbiote-rt`, `symbiote`.

| Crate | Trait | Kind | Role |
| --- | --- | --- | --- |
| `symbiote-core` | `CoreTrait` | `DomainTrait` | Core abstraction. |
| `symbiote-rt` | `RtPort` | `Port` | Runtime seam. |
";
    dir.write("docs/architecture.md", valid_doc)?;
    assert_eq!(super::check_architecture_doc_parity_with(&dir.path, &manifest), Ok(()));

    // Missing workspace package fails.
    dir.write("docs/architecture.md", valid_doc.replace(", `symbiote`", "").as_str())?;
    let missing_pkg = super::check_architecture_doc_parity_with(&dir.path, &manifest)
        .err()
        .ok_or("expected missing package error")?;
    assert!(missing_pkg.contains("`symbiote`"), "unexpected error: {missing_pkg}");

    // Stale `symbiote-*` crate name fails.
    dir.write("docs/architecture.md", &format!("{valid_doc}\nMention `symbiote-ghost`.\n"))?;
    let stale_pkg = super::check_architecture_doc_parity_with(&dir.path, &manifest)
        .err()
        .ok_or("expected stale package error")?;
    assert!(stale_pkg.contains("`symbiote-ghost`"), "unexpected error: {stale_pkg}");

    // Missing trait entry fails.
    dir.write(
        "docs/architecture.md",
        "\
# Architecture
Crates: `symbiote-core`, `symbiote-rt`, `symbiote`.
| Crate | Trait | Kind | Role |
| --- | --- | --- | --- |
| `symbiote-core` | `CoreTrait` | `DomainTrait` | Core abstraction. |
",
    )?;
    let missing_trait = super::check_architecture_doc_parity_with(&dir.path, &manifest)
        .err()
        .ok_or("expected missing trait error")?;
    assert!(missing_trait.contains("RtPort"), "unexpected error: {missing_trait}");

    // Wrong trait Kind fails.
    dir.write(
        "docs/architecture.md",
        valid_doc.replace("| `RtPort` | `Port` |", "| `RtPort` | `DomainTrait` |").as_str(),
    )?;
    let wrong_kind = super::check_architecture_doc_parity_with(&dir.path, &manifest)
        .err()
        .ok_or("expected wrong kind error")?;
    assert!(wrong_kind.contains("RtPort"), "unexpected error: {wrong_kind}");

    // Stale extra trait entry fails.
    dir.write(
        "docs/architecture.md",
        &format!("{valid_doc}| `symbiote-rt` | `OldPort` | `Port` | Removed. |\n"),
    )?;
    let stale_trait = super::check_architecture_doc_parity_with(&dir.path, &manifest)
        .err()
        .ok_or("expected stale trait error")?;
    assert!(stale_trait.contains("OldPort"), "unexpected error: {stale_trait}");

    // Duplicate trait row fails.
    dir.write(
        "docs/architecture.md",
        &format!("{valid_doc}| `symbiote-rt` | `RtPort` | `Port` | Duplicate. |\n"),
    )?;
    let dup_trait = super::check_architecture_doc_parity_with(&dir.path, &manifest)
        .err()
        .ok_or("expected duplicate trait error")?;
    assert!(dup_trait.contains("duplicate"), "unexpected error: {dup_trait}");

    // Missing inventory table header fails.
    dir.write(
        "docs/architecture.md",
        "# Architecture\nCrates: `symbiote-core`, `symbiote-rt`, `symbiote`.\n",
    )?;
    assert!(super::check_architecture_doc_parity_with(&dir.path, &manifest).is_err());

    Ok(())
}

#[test]
fn crate_tier_dependency_check_enforces_direction_metadata_and_shrinking_allowlist()
-> Result<(), String> {
    let dir = TempDir::new("crate-tier-deps")?;
    dir.write(
        "Cargo.toml",
        "\
[workspace]
members = [\"crates/*\", \"apps/*\"]

[workspace.dependencies]
symbiote-rt = { path = \"crates/symbiote-rt\" }
",
    )?;
    dir.write(
        "crates/symbiote-t0/Cargo.toml",
        "[package]\nname = \"symbiote-t0\"\n[package.metadata.symbiote]\ntier = 0\n",
    )?;
    dir.write(
        "crates/symbiote-t1a/Cargo.toml",
        "\
[package]
name = \"symbiote-t1a\"
[package.metadata.symbiote]
tier = 1
[dependencies]
symbiote-t0 = { path = \"../symbiote-t0\" }
",
    )?;
    dir.write(
        "crates/symbiote-t1b/Cargo.toml",
        "\
[package]
name = \"symbiote-t1b\"
[package.metadata.symbiote]
tier = 1
[dependencies]
symbiote-t1a = { path = \"../symbiote-t1a\" }
",
    )?;
    dir.write(
        "crates/symbiote-rt/Cargo.toml",
        "\
[package]
name = \"symbiote-rt\"
[package.metadata.symbiote]
tier = 2
[dependencies]
symbiote-t1b = { path = \"../symbiote-t1b\" }
",
    )?;
    dir.write(
        "crates/symbiote-a1/Cargo.toml",
        "\
[package]
name = \"symbiote-a1\"
[package.metadata.symbiote]
tier = 3
[dependencies]
symbiote-rt = { workspace = true }
",
    )?;
    dir.write(
        "crates/symbiote-a2/Cargo.toml",
        "\
[package]
name = \"symbiote-a2\"
[package.metadata.symbiote]
tier = 3
[dependencies]
symbiote-rt = { workspace = true }
symbiote-a1 = { path = \"../symbiote-a1\" }
",
    )?;
    dir.write(
        "apps/symbiote/Cargo.toml",
        "\
[package]
name = \"symbiote\"
[package.metadata.symbiote]
tier = 5
[dependencies]
symbiote-a2 = { path = \"../../crates/symbiote-a2\" }
",
    )?;

    let design = [super::StaticCrateEdge::new("symbiote-t1b", "symbiote-t1a")];
    let debt = [super::StaticCrateEdge::new("symbiote-a2", "symbiote-a1")];
    assert_eq!(super::check_crate_tier_dependencies_with(&dir.path, &design, &debt), Ok(()));

    // Unlisted lateral dependency fails.
    let lateral_err = super::check_crate_tier_dependencies_with(&dir.path, &design, &[])
        .err()
        .ok_or("expected forbidden lateral dependency error")?;
    assert!(
        lateral_err.contains("symbiote-a2") && lateral_err.contains("symbiote-a1"),
        "unexpected error: {lateral_err}"
    );

    // Stale debt allowlist entry fails once lateral edge is removed.
    dir.write(
        "crates/symbiote-a2/Cargo.toml",
        "\
[package]
name = \"symbiote-a2\"
[package.metadata.symbiote]
tier = 3
[dependencies]
symbiote-rt = { workspace = true }
",
    )?;
    let stale_debt = super::check_crate_tier_dependencies_with(&dir.path, &design, &debt)
        .err()
        .ok_or("expected stale debt allowlist error")?;
    assert!(stale_debt.contains("stale"), "unexpected error: {stale_debt}");
    assert_eq!(super::check_crate_tier_dependencies_with(&dir.path, &design, &[]), Ok(()));

    // Upward dependency via target-specific workspace-inherited dep fails.
    dir.write(
        "crates/symbiote-t1a/Cargo.toml",
        "\
[package]
name = \"symbiote-t1a\"
[package.metadata.symbiote]
tier = 1
[target.'cfg(unix)'.dependencies]
rt_alias = { package = \"symbiote-rt\", path = \"../symbiote-rt\" }
",
    )?;
    let upward_err = super::check_crate_tier_dependencies_with(&dir.path, &design, &[])
        .err()
        .ok_or("expected upward tier dependency error")?;
    assert!(
        upward_err.contains("upward") && upward_err.contains("symbiote-rt"),
        "unexpected error: {upward_err}"
    );

    // Restore t1a; out-of-range tier fails.
    dir.write(
        "crates/symbiote-t1a/Cargo.toml",
        "[package]\nname = \"symbiote-t1a\"\n[package.metadata.symbiote]\ntier = 9\n",
    )?;
    assert!(super::check_crate_tier_dependencies_with(&dir.path, &design, &[]).is_err());

    // Missing tier metadata fails.
    dir.write("crates/symbiote-t1a/Cargo.toml", "[package]\nname = \"symbiote-t1a\"\n")?;
    assert!(super::check_crate_tier_dependencies_with(&dir.path, &design, &[]).is_err());

    Ok(())
}

#[test]
fn gherkin_implementation_leakage_check_extracts_steps_and_rejects_symbols_and_test_doubles()
-> Result<(), String> {
    assert_eq!(extract_gherkin_step_text("    Given an empty EventLog"), Some("an empty EventLog"));
    assert_eq!(
        extract_gherkin_step_text("\tWhen\tadmitting Proposal 1:1"),
        Some("admitting Proposal 1:1")
    );
    assert_eq!(extract_gherkin_step_text("  Then admission succeeds"), Some("admission succeeds"));
    assert_eq!(
        extract_gherkin_step_text("  And EventId 1:1 is stored"),
        Some("EventId 1:1 is stored")
    );
    assert_eq!(
        extract_gherkin_step_text("  But rejected history stays empty"),
        Some("rejected history stays empty")
    );
    assert_eq!(extract_gherkin_step_text("Feature: Deterministic Simulation Testing"), None);
    assert_eq!(extract_gherkin_step_text("  Scenario: Clean scenario"), None);
    assert_eq!(extract_gherkin_step_text("  Givenness is not a step keyword"), None);

    assert_eq!(
        find_gherkin_implementation_leakage_in_step(
            "admission records EventId 1:1 in event_log.jsonl under --resume with deterministic order",
        ),
        None
    );

    let dir = TempDir::new("gherkin-leakage")?;
    dir.write(
        "spec/features/clean.feature",
        concat!(
            "Feature: Deterministic Simulation Testing\n",
            "  Rule: EventLog admission stays contract-level\n",
            "    @DEMO-01\n",
            "    Scenario: Admit root Proposal\n",
            "      Given an empty EventLog with deterministic ordering\n",
            "      When a producer submits Proposal 1:1 via --resume on event_log.jsonl\n",
            "      Then admission returns a sealed Accepted fact with EventId 1:1\n",
            "      And EventLog contains EventId 1:1\n",
            "      But rejected history stays empty\n",
        ),
    )?;
    assert_eq!(check_gherkin_no_implementation_leakage(&dir.path), Ok(()));

    for (label, bad_step, expected_fragment) in [
        ("rust path in Given", "      Given EventLog::new is empty\n", "::"),
        ("rust path in When", "      When EventLog::admit runs\n", "::"),
        ("rust path in Then", "      Then Refusal::MissingCause is returned\n", "::"),
        ("rust path in And", "      And TickOutcome::Completed finishes\n", "::"),
        ("rust path in But", "      But JobPhase::Cancelled is excluded\n", "::"),
        ("Fake prefix", "      Given a Coordinator over FakeProcessRunner\n", "FakeProcessRunner"),
        ("quoted Fake prefix", "      When `FakeHttpTransport` responds\n", "FakeHttpTransport"),
        ("InMemory prefix", "      Given an InMemoryEventLogStore\n", "InMemoryEventLogStore"),
        ("Scripted prefix", "      Given a ScriptedWorker with two responses\n", "ScriptedWorker"),
        ("Deterministic prefix", "      And DeterministicEnv advances\n", "DeterministicEnv"),
    ] {
        dir.write(
            "spec/features/leak.feature",
            &format!("Feature: Leak\n  @DEMO-02\n  Scenario: Bad\n{bad_step}"),
        )?;
        let err = check_gherkin_no_implementation_leakage(&dir.path)
            .err()
            .ok_or_else(|| format!("expected `{label}` fixture to fail leakage check"))?;
        assert!(
            err.contains("leak.feature:4") && err.contains(expected_fragment),
            "fixture `{label}` produced unexpected error: {err}"
        );
    }

    Ok(())
}

#[test]
fn external_test_layout_rejects_inline_test_mods_combined_cfg_and_flat_tests() -> Result<(), String>
{
    let dir = TempDir::new("external-test-layout")?;
    dir.write(
        "crates/demo/src/lib.rs",
        concat!(
            "pub fn f() -> u8 { 1 }\n",
            "#[cfg(test)]\n",
            "#[path = \"../tests/unit/lib.rs\"]\n",
            "mod tests;\n",
            "#[cfg(test)]\n",
            "#[cfg(feature = \"proptest\")]\n",
            "#[path = \"../tests/property/lib.rs\"]\n",
            "mod proptests;\n",
        ),
    )?;
    dir.write("crates/demo/tests/unit/lib.rs", "#[test] fn ok() {}\n")?;
    dir.write("crates/demo/tests/property/lib.rs", "")?;
    dir.write("crates/demo/tests/integration/scenarios.rs", "")?;
    assert_eq!(super::check_external_test_layout(&dir.path), Ok(()));

    // Inline `mod tests { ... }` in `src/` fails.
    dir.write("crates/demo/src/bad.rs", "#[cfg(test)]\nmod tests { #[test] fn x() {} }\n")?;
    let inline_err = super::check_external_test_layout(&dir.path)
        .err()
        .ok_or("expected inline mod tests to fail")?;
    assert!(inline_err.contains("inline `mod tests"), "unexpected error: {inline_err}");
    fs::remove_file(dir.path.join("crates/demo/src/bad.rs"))
        .map_err(|err| format!("cleanup failed: {err}"))?;

    // Combined `#[cfg(all(test, ...))]` on `#[path = "../tests/..."]` fails.
    dir.write(
        "crates/demo/src/bad_cfg.rs",
        "#[cfg(all(test, feature = \"serde\"))]\n#[path = \"../tests/unit/bad_cfg.rs\"]\nmod tests;\n",
    )?;
    let cfg_err = super::check_external_test_layout(&dir.path)
        .err()
        .ok_or("expected combined cfg(all(test, ...)) to fail")?;
    assert!(cfg_err.contains("cfg(all(test"), "unexpected error: {cfg_err}");
    fs::remove_file(dir.path.join("crates/demo/src/bad_cfg.rs"))
        .map_err(|err| format!("cleanup failed: {err}"))?;

    // Flat `tests/*.rs` file fails.
    dir.write("crates/demo/tests/flat.rs", "")?;
    let flat_err = super::check_external_test_layout(&dir.path)
        .err()
        .ok_or("expected flat tests/*.rs to fail")?;
    assert!(flat_err.contains("flat integration test"), "unexpected error: {flat_err}");

    Ok(())
}

fn write_valid_constraint_provenance_fixture(dir: &TempDir) -> Result<(), String> {
    dir.write(
        "spec/PREFERENCES.md",
        concat!(
            "# Preferences\n\n",
            "Intro paragraph.\n\n",
            "## 1. Rules\n\n",
            "- **Active rule:** Keep invariants tight.\n",
            "    - `origin_task`: `T-EXAMPLE-1`.\n",
            "    - `enforcement_owner`: `xtask verify` (`active`).\n",
            "    - `Revisit when:` compiler types subsume the check.\n",
            "- **Planned rule — planned (`T-EXAMPLE-2`):** Enforce later.\n",
            "    - `origin_task`: `T-EXAMPLE-2`.\n",
            "    - `enforcement_owner`: `clippy` (`planned (T-EXAMPLE-2)`).\n",
            "    - `Revisit when:` the lint graduates to active across the workspace.\n",
        ),
    )?;
    dir.write(
        "xtask/src/verify_checks.rs",
        concat!(
            "const DEMO_ALLOWLIST: &[&str] = &[];\n",
            "pub(crate) fn run_all(repo_root: &std::path::Path) -> Result<(), String> {\n",
            "    check_alpha(repo_root)?;\n",
            "    check_beta(repo_root)?;\n",
            "    Ok(())\n",
            "}\n",
        ),
    )?;
    dir.write(
        "xtask/src/main.rs",
        concat!(
            "fn run_verify(repo_root: &std::path::Path) -> Result<(), String> {\n",
            "    check_top(repo_root)?;\n",
            "    verify_checks::run_all(repo_root)?;\n",
            "    Ok(())\n",
            "}\n",
        ),
    )?;
    dir.write("xtask/src/primitive_audit.rs", "pub fn run() {}\n")?;
    dir.write("rules/ast-grep/primitive-obsession.yml", "id: demo\n")?;
    Ok(())
}

const SAMPLE_VERIFY_DESCRIPTORS: &[super::VerifyCheckDescriptor] = &[
    super::VerifyCheckDescriptor {
        name: "check_alpha",
        origin_task: "T-EXAMPLE-1",
        enforcement_owner: "xtask verify (active)",
        revisit_when: "compiler enforces alpha",
    },
    super::VerifyCheckDescriptor {
        name: "check_beta",
        origin_task: "T-EXAMPLE-2",
        enforcement_owner: "xtask verify (active)",
        revisit_when: "compiler enforces beta",
    },
];

const SAMPLE_TOP_DESCRIPTORS: &[super::VerifyCheckDescriptor] = &[super::VerifyCheckDescriptor {
    name: "check_top",
    origin_task: "T-EXAMPLE-0",
    enforcement_owner: "xtask verify (active)",
    revisit_when: "compiler enforces top",
}];

const SAMPLE_ALLOWLIST_DESCRIPTORS: &[super::AllowlistProvenanceDescriptor] =
    &[super::AllowlistProvenanceDescriptor {
        name: "DEMO_ALLOWLIST",
        source_file: "xtask/src/verify_checks.rs",
        origin_task: "T-EXAMPLE-1",
        enforcement_owner: "xtask verify (active)",
        revisit_when: "demo debt reaches zero",
    }];

const SAMPLE_PRIMITIVE_DESCRIPTORS: &[super::AllowlistProvenanceDescriptor] =
    &[super::AllowlistProvenanceDescriptor {
        name: "demo-exemption",
        source_file: "rules/ast-grep/primitive-obsession.yml",
        origin_task: "T-EXAMPLE-1",
        enforcement_owner: "cargo xtask primitive-audit (active)",
        revisit_when: "wire DTOs move to generated types",
    }];

#[test]
fn constraint_provenance_accepts_valid_fixture_and_rejects_preferences_omissions()
-> Result<(), String> {
    let dir = TempDir::new("constraint-provenance-prefs")?;
    write_valid_constraint_provenance_fixture(&dir)?;

    assert_eq!(
        super::check_constraint_provenance_with(
            &dir.path,
            SAMPLE_VERIFY_DESCRIPTORS,
            SAMPLE_TOP_DESCRIPTORS,
            SAMPLE_ALLOWLIST_DESCRIPTORS,
            SAMPLE_PRIMITIVE_DESCRIPTORS,
        ),
        Ok(())
    );

    for (label, bad_prefs, expected_fragment) in [
        ("empty sections", "# Preferences\n\nNo rules yet.\n", "no preference rule entries"),
        (
            "missing origin_task",
            "## 1. Rules\n\n- **Rule:** Body.\n    - `enforcement_owner`: `xtask verify` (`active`).\n    - `Revisit when:` later.\n",
            "missing `origin_task`",
        ),
        (
            "placeholder origin_task",
            "## 1. Rules\n\n- **Rule:** Body.\n    - `origin_task`: TBD\n    - `enforcement_owner`: `xtask verify` (`active`).\n    - `Revisit when:` later.\n",
            "empty or placeholder `origin_task`",
        ),
        (
            "missing enforcement_owner",
            "## 1. Rules\n\n- **Rule:** Body.\n    - `origin_task`: `T-1`.\n    - `Revisit when:` later.\n",
            "missing `enforcement_owner`",
        ),
        (
            "enforcement_owner missing active or planned status",
            "## 1. Rules\n\n- **Rule:** Body.\n    - `origin_task`: `T-1`.\n    - `enforcement_owner`: `xtask verify`.\n    - `Revisit when:` later.\n",
            "explicit `active` or `planned (<TASK-ID>)` status",
        ),
        (
            "planned without task ID",
            "## 1. Rules\n\n- **Rule:** Body.\n    - `origin_task`: `T-1`.\n    - `enforcement_owner`: `clippy` (`planned ()`).\n    - `Revisit when:` later.\n",
            "without a non-empty `(<TASK-ID>)`",
        ),
        (
            "bare planned without parens",
            "## 1. Rules\n\n- **Rule:** Body.\n    - `origin_task`: `T-1`.\n    - `enforcement_owner`: `clippy` (`planned`).\n    - `Revisit when:` later.\n",
            "without a non-empty `(<TASK-ID>)`",
        ),
        (
            "missing Revisit when",
            "## 1. Rules\n\n- **Rule:** Body.\n    - `origin_task`: `T-1`.\n    - `enforcement_owner`: `xtask verify` (`active`).\n",
            "missing `Revisit when:`",
        ),
        (
            "empty Revisit when",
            "## 1. Rules\n\n- **Rule:** Body.\n    - `origin_task`: `T-1`.\n    - `enforcement_owner`: `xtask verify` (`active`).\n    - `Revisit when:`   \n",
            "empty or placeholder `Revisit when:`",
        ),
        (
            "duplicate origin_task",
            "## 1. Rules\n\n- **Rule:** Body.\n    - `origin_task`: `T-1`.\n    - `origin_task`: `T-2`.\n    - `enforcement_owner`: `xtask verify` (`active`).\n    - `Revisit when:` later.\n",
            "duplicate `origin_task`",
        ),
    ] {
        dir.write("spec/PREFERENCES.md", bad_prefs)?;
        let err = super::check_constraint_provenance_with(
            &dir.path,
            SAMPLE_VERIFY_DESCRIPTORS,
            SAMPLE_TOP_DESCRIPTORS,
            SAMPLE_ALLOWLIST_DESCRIPTORS,
            SAMPLE_PRIMITIVE_DESCRIPTORS,
        )
        .err()
        .ok_or_else(|| format!("expected `{label}` fixture to fail provenance check"))?;
        assert!(
            err.contains(expected_fragment),
            "fixture `{label}` expected `{expected_fragment}`, got: {err}"
        );
    }

    Ok(())
}

#[test]
fn constraint_provenance_rejects_missing_stale_and_empty_verify_descriptors() -> Result<(), String>
{
    let dir = TempDir::new("constraint-provenance-verify-descs")?;
    write_valid_constraint_provenance_fixture(&dir)?;

    let missing_err = super::check_constraint_provenance_with(
        &dir.path,
        &SAMPLE_VERIFY_DESCRIPTORS[..1],
        SAMPLE_TOP_DESCRIPTORS,
        SAMPLE_ALLOWLIST_DESCRIPTORS,
        SAMPLE_PRIMITIVE_DESCRIPTORS,
    )
    .err()
    .ok_or("expected missing verify descriptor failure")?;
    assert!(
        missing_err.contains("missing `VERIFY_CHECK_DESCRIPTORS`")
            && missing_err.contains("check_beta"),
        "unexpected error: {missing_err}"
    );

    let mut with_stale = SAMPLE_VERIFY_DESCRIPTORS.to_vec();
    with_stale.push(super::VerifyCheckDescriptor {
        name: "check_ghost",
        origin_task: "T-GHOST",
        enforcement_owner: "xtask verify (active)",
        revisit_when: "never",
    });
    let stale_err = super::check_constraint_provenance_with(
        &dir.path,
        &with_stale,
        SAMPLE_TOP_DESCRIPTORS,
        SAMPLE_ALLOWLIST_DESCRIPTORS,
        SAMPLE_PRIMITIVE_DESCRIPTORS,
    )
    .err()
    .ok_or("expected stale verify descriptor failure")?;
    assert!(
        stale_err.contains("stale `VERIFY_CHECK_DESCRIPTORS`") && stale_err.contains("check_ghost"),
        "unexpected error: {stale_err}"
    );

    let mut empty_field = SAMPLE_VERIFY_DESCRIPTORS.to_vec();
    empty_field[0].revisit_when = "   ";
    let empty_err = super::check_constraint_provenance_with(
        &dir.path,
        &empty_field,
        SAMPLE_TOP_DESCRIPTORS,
        SAMPLE_ALLOWLIST_DESCRIPTORS,
        SAMPLE_PRIMITIVE_DESCRIPTORS,
    )
    .err()
    .ok_or("expected empty revisit_when failure")?;
    assert!(empty_err.contains("empty `revisit_when`"), "unexpected error: {empty_err}");

    let bad_top = [
        SAMPLE_TOP_DESCRIPTORS[0],
        super::VerifyCheckDescriptor {
            name: "check_unused_top",
            origin_task: "T-0",
            enforcement_owner: "xtask verify (active)",
            revisit_when: "removed",
        },
    ];
    let top_err = super::check_constraint_provenance_with(
        &dir.path,
        SAMPLE_VERIFY_DESCRIPTORS,
        &bad_top,
        SAMPLE_ALLOWLIST_DESCRIPTORS,
        SAMPLE_PRIMITIVE_DESCRIPTORS,
    )
    .err()
    .ok_or("expected stale top-level descriptor failure")?;
    assert!(
        top_err.contains("stale `TOP_LEVEL_VERIFY_CHECK_DESCRIPTORS`"),
        "unexpected error: {top_err}"
    );

    Ok(())
}

#[test]
fn constraint_provenance_rejects_missing_stale_and_empty_allowlist_descriptors()
-> Result<(), String> {
    let dir = TempDir::new("constraint-provenance-allowlist-descs")?;
    write_valid_constraint_provenance_fixture(&dir)?;

    let missing_allowlist_err = super::check_constraint_provenance_with(
        &dir.path,
        SAMPLE_VERIFY_DESCRIPTORS,
        SAMPLE_TOP_DESCRIPTORS,
        &[],
        SAMPLE_PRIMITIVE_DESCRIPTORS,
    )
    .err()
    .ok_or("expected missing allowlist descriptor failure")?;
    assert!(
        missing_allowlist_err.contains("DEMO_ALLOWLIST"),
        "unexpected error: {missing_allowlist_err}"
    );

    let mut stale_allowlists = SAMPLE_ALLOWLIST_DESCRIPTORS.to_vec();
    stale_allowlists.push(super::AllowlistProvenanceDescriptor {
        name: "GHOST_ALLOWLIST",
        source_file: "xtask/src/verify_checks.rs",
        origin_task: "T-GHOST",
        enforcement_owner: "xtask verify (active)",
        revisit_when: "deleted",
    });
    let stale_allowlist_err = super::check_constraint_provenance_with(
        &dir.path,
        SAMPLE_VERIFY_DESCRIPTORS,
        SAMPLE_TOP_DESCRIPTORS,
        &stale_allowlists,
        SAMPLE_PRIMITIVE_DESCRIPTORS,
    )
    .err()
    .ok_or("expected stale allowlist descriptor failure")?;
    assert!(
        stale_allowlist_err.contains("stale `ALLOWLIST_PROVENANCE_DESCRIPTORS`"),
        "unexpected error: {stale_allowlist_err}"
    );

    let empty_prim_err = super::check_constraint_provenance_with(
        &dir.path,
        SAMPLE_VERIFY_DESCRIPTORS,
        SAMPLE_TOP_DESCRIPTORS,
        SAMPLE_ALLOWLIST_DESCRIPTORS,
        &[],
    )
    .err()
    .ok_or("expected empty primitive-audit descriptor failure")?;
    assert!(
        empty_prim_err.contains("PRIMITIVE_AUDIT_EXEMPTION_DESCRIPTORS"),
        "unexpected error: {empty_prim_err}"
    );

    // Duplicate verify descriptor and missing allowlist source_file fail.
    let dup_verify = [SAMPLE_VERIFY_DESCRIPTORS[0], SAMPLE_VERIFY_DESCRIPTORS[0]];
    let dup_err = super::check_constraint_provenance_with(
        &dir.path,
        &dup_verify,
        SAMPLE_TOP_DESCRIPTORS,
        SAMPLE_ALLOWLIST_DESCRIPTORS,
        SAMPLE_PRIMITIVE_DESCRIPTORS,
    )
    .err()
    .ok_or("expected duplicate verify descriptor failure")?;
    assert!(
        dup_err.contains("duplicate `VERIFY_CHECK_DESCRIPTORS`"),
        "unexpected error: {dup_err}"
    );

    let missing_file_prim = [super::AllowlistProvenanceDescriptor {
        name: "missing-file-exemption",
        source_file: "rules/ast-grep/does-not-exist.yml",
        origin_task: "T-EXAMPLE-1",
        enforcement_owner: "cargo xtask primitive-audit (active)",
        revisit_when: "rule is deleted",
    }];
    let missing_file_err = super::check_constraint_provenance_with(
        &dir.path,
        SAMPLE_VERIFY_DESCRIPTORS,
        SAMPLE_TOP_DESCRIPTORS,
        SAMPLE_ALLOWLIST_DESCRIPTORS,
        &missing_file_prim,
    )
    .err()
    .ok_or("expected missing source_file failure")?;
    assert!(
        missing_file_err.contains("missing `source_file`"),
        "unexpected error: {missing_file_err}"
    );

    Ok(())
}

#[test]
fn constraint_provenance_scans_split_verify_checks_directory_tree() -> Result<(), String> {
    let dir = TempDir::new("constraint-provenance-split-dir")?;
    dir.write(
        "spec/PREFERENCES.md",
        concat!(
            "# Preferences\n\n",
            "## 1. Rules\n\n",
            "- **Active rule:** Keep invariants tight.\n",
            "    - `origin_task`: `T-EXAMPLE-1`.\n",
            "    - `enforcement_owner`: `xtask verify` (`active`).\n",
            "    - `Revisit when:` compiler types subsume the check.\n",
        ),
    )?;
    dir.write(
        "xtask/src/verify_checks/mod.rs",
        concat!(
            "pub(crate) fn run_all(repo_root: &std::path::Path) -> Result<(), String> {\n",
            "    check_alpha(repo_root)?;\n",
            "    check_beta(repo_root)?;\n",
            "    Ok(())\n",
            "}\n",
        ),
    )?;
    dir.write("xtask/src/verify_checks/submod.rs", "const SUBMOD_ALLOWLIST: &[&str] = &[];\n")?;
    dir.write("xtask/src/verify_checks/nested/mod.rs", "const NESTED_ALLOWLIST: &[&str] = &[];\n")?;
    dir.write(
        "xtask/src/main.rs",
        concat!(
            "fn run_verify(repo_root: &std::path::Path) -> Result<(), String> {\n",
            "    check_top(repo_root)?;\n",
            "    verify_checks::run_all(repo_root)?;\n",
            "    Ok(())\n",
            "}\n",
        ),
    )?;
    dir.write("xtask/src/primitive_audit.rs", "pub fn run() {}\n")?;
    dir.write("rules/ast-grep/primitive-obsession.yml", "id: demo\n")?;

    let valid_allowlists = [
        super::AllowlistProvenanceDescriptor {
            name: "SUBMOD_ALLOWLIST",
            source_file: "xtask/src/verify_checks/submod.rs",
            origin_task: "T-EXAMPLE-1",
            enforcement_owner: "xtask verify (active)",
            revisit_when: "submod debt reaches zero",
        },
        super::AllowlistProvenanceDescriptor {
            name: "NESTED_ALLOWLIST",
            source_file: "xtask/src/verify_checks/nested/mod.rs",
            origin_task: "T-EXAMPLE-2",
            enforcement_owner: "xtask verify (active)",
            revisit_when: "nested debt reaches zero",
        },
    ];
    assert_eq!(
        super::check_constraint_provenance_with(
            &dir.path,
            SAMPLE_VERIFY_DESCRIPTORS,
            SAMPLE_TOP_DESCRIPTORS,
            &valid_allowlists,
            SAMPLE_PRIMITIVE_DESCRIPTORS,
        ),
        Ok(())
    );

    // Omitting a nested submodule allowlist must fail loudly.
    let missing_nested_err = super::check_constraint_provenance_with(
        &dir.path,
        SAMPLE_VERIFY_DESCRIPTORS,
        SAMPLE_TOP_DESCRIPTORS,
        &valid_allowlists[..1],
        SAMPLE_PRIMITIVE_DESCRIPTORS,
    )
    .err()
    .ok_or("expected missing nested submodule allowlist failure")?;
    assert!(
        missing_nested_err.contains("NESTED_ALLOWLIST")
            && missing_nested_err.contains("xtask/src/verify_checks/nested/mod.rs"),
        "unexpected error: {missing_nested_err}"
    );

    // Pointing `source_file` at mod.rs instead of the declaring submodule must fail.
    let mut wrong_source_file = valid_allowlists;
    wrong_source_file[0].source_file = "xtask/src/verify_checks/mod.rs";
    let wrong_file_err = super::check_constraint_provenance_with(
        &dir.path,
        SAMPLE_VERIFY_DESCRIPTORS,
        SAMPLE_TOP_DESCRIPTORS,
        &wrong_source_file,
        SAMPLE_PRIMITIVE_DESCRIPTORS,
    )
    .err()
    .ok_or("expected wrong source_file failure")?;
    assert!(
        wrong_file_err.contains("SUBMOD_ALLOWLIST")
            && wrong_file_err.contains("xtask/src/verify_checks/submod.rs"),
        "unexpected error: {wrong_file_err}"
    );

    Ok(())
}

#[test]
fn repository_constraint_provenance_passes_end_to_end() -> Result<(), String> {
    let repo_root = crate::resolve_repo_root()?;
    super::check_constraint_provenance(&repo_root)
}

#[test]
fn regex_edge_cases_enforce_ascii_bounds_and_delimiters_across_verify_checks() -> Result<(), String>
{
    // Gherkin scenario tags: exact length bounds (32 prefix, 16 digits), ASCII-only digits,
    // and boundary checks.
    let max_prefix = "A".repeat(32);
    let over_prefix = "A".repeat(33);
    let max_digits = "9".repeat(16);
    let over_digits = "9".repeat(17);
    let max_tag = format!("@{max_prefix}-{max_digits}");
    assert_eq!(extract_scenario_tags(&format!("@@{max_prefix}-{max_digits}")), vec![max_tag]);
    assert_eq!(extract_scenario_tags(&format!("@{over_prefix}-01")), Vec::<String>::new());
    assert_eq!(extract_scenario_tags(&format!("@PETRI-{over_digits}")), Vec::<String>::new());
    // Arabic-Indic digits must not satisfy ASCII `[0-9]` tag bounds.
    assert_eq!(extract_scenario_tags("@PETRI-\u{0661}\u{0662}"), Vec::<String>::new());
    assert_eq!(extract_scenario_tags("@PETRI-01@CTX-02"), vec!["@PETRI-01".to_owned()]);

    // Gherkin leakage: ASCII identifier boundary behavior.
    assert_eq!(find_gherkin_implementation_leakage_in_step("v1FakeRunner _FakeRunner"), None);
    assert!(
        find_gherkin_implementation_leakage_in_step("123FakeRunner")
            .is_some_and(|msg| msg.contains("FakeRunner"))
    );

    // Glossary: empty backticks before a valid token and empty doc comment lines.
    assert_eq!(extract_rust_doc_comment_line("///"), Some(""));
    assert_eq!(extract_rust_doc_comment_line("  //!"), Some(""));
    let glossary_md = "| Term | Role | Scope | Def | Forbidden Synonyms |\n| :--- | :---: | ---: | --- | --- |\n| `EventLog` | Noun | `core` | History. | `` `ledger` `` |\n";
    let parsed_glossary = parse_glossary_forbidden_synonyms(glossary_md)?;
    assert!(parsed_glossary.get(&GlossaryScope::Core).is_some_and(|m| m.contains_key("ledger")));

    // Workflows: SemVer prerelease hyphenated digits, path-prefix traversal rejections,
    // ASCII-only digits, and `-latest` delimiter boundaries.
    for ok_ref in ["v1.2.3-0-1", "v1.2.3-rc.0+build-1", ".../v1.0.0"] {
        let yaml = format!(
            "jobs:\n  ci:\n    runs-on: ubuntu-24.04\n    steps:\n      - uses: actions/checkout@{ok_ref}\n"
        );
        assert_eq!(super::find_workflow_pinning_violation(&yaml), None, "expected ok: {ok_ref}");
    }
    for bad_ref in ["./v1.0.0", "../v1.0.0", "/v1.0.0", "v1.2.3+-", "v\u{0661}.\u{0662}.\u{0663}"] {
        let yaml = format!(
            "jobs:\n  ci:\n    runs-on: ubuntu-24.04\n    steps:\n      - uses: actions/checkout@{bad_ref}\n"
        );
        assert!(
            super::find_workflow_pinning_violation(&yaml).is_some(),
            "expected rejection for {bad_ref}"
        );
    }
    assert_eq!(
        super::find_workflow_pinning_violation("jobs:\n  ci:\n    runs-on: ubuntu-latest-custom\n"),
        None
    );
    assert!(
        super::find_workflow_pinning_violation("jobs:\n  ci:\n    runs-on: ubuntu-latest:\n")
            .is_some_and(|m| m.contains("ubuntu-latest"))
    );

    // Provenance: bold title with single `*`, adjacent `planned planned`, and `inactive` boundary.
    let dir = TempDir::new("regex-provenance-edge")?;
    write_valid_constraint_provenance_fixture(&dir)?;
    dir.write(
        "spec/PREFERENCES.md",
        concat!(
            "## 1. Rules\n\n",
            "- **Tightest `NonZero*` backing:** Body.\n",
            "    - **origin_task**: `T-1`.\n",
            "    - enforcement_owner: `xtask verify` (`active`, `unplanned`, `planned-work`).\n",
            "    - `Revisit when:` compiler enforces it.\n",
        ),
    )?;
    assert_eq!(
        super::check_constraint_provenance_with(
            &dir.path,
            SAMPLE_VERIFY_DESCRIPTORS,
            SAMPLE_TOP_DESCRIPTORS,
            SAMPLE_ALLOWLIST_DESCRIPTORS,
            SAMPLE_PRIMITIVE_DESCRIPTORS,
        ),
        Ok(())
    );

    for bad_owner in ["`xtask` (`inactive`).", "`xtask` (`planned planned (T-1)`)."] {
        dir.write(
            "spec/PREFERENCES.md",
            &format!(
                "## 1. Rules\n\n- **Rule:** Body.\n    - `origin_task`: `T-1`.\n    - `enforcement_owner`: {bad_owner}\n    - `Revisit when:` later.\n"
            ),
        )?;
        assert!(
            super::check_constraint_provenance_with(
                &dir.path,
                SAMPLE_VERIFY_DESCRIPTORS,
                SAMPLE_TOP_DESCRIPTORS,
                SAMPLE_ALLOWLIST_DESCRIPTORS,
                SAMPLE_PRIMITIVE_DESCRIPTORS,
            )
            .is_err(),
            "expected provenance failure for `{bad_owner}`"
        );
    }

    // xtask_docs: command boundaries, non-matching prefixes, and multi-planned clauses.
    let docs_dir = TempDir::new("regex-xtask-docs-edge")?;
    docs_dir.write(
        "docs/edge.md",
        concat!(
            "Ignore `mycargo xtask bogus` and `cargo xtask2 bogus`.\n",
            "12. Ordered item with `(cargo xtask check; cargo xtask lint)`.\n",
            "Empty then valid: `cargo xtask future` (planned () and PLANNED (`T-9`)).\n",
        ),
    )?;
    assert_eq!(super::check_xtask_command_doc_parity(&docs_dir.path), Ok(()));

    Ok(())
}
