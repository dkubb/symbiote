use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::domain::WorkStratum;

use super::{
    CARGO_DENY_RULE_DESCRIPTORS, CLIPPY_DISALLOWED_METHOD_DESCRIPTORS, ToolRuleDescriptor,
    WORKSPACE_LINT_DESCRIPTORS, check_preferences_union_provenance, collect_preferences_union,
    format_preferences_union, parse_args, parse_ast_grep_rule_preferences,
    parse_residual_preferences, validate_cargo_deny_descriptors,
    validate_clippy_disallowed_method_descriptors, validate_workspace_lint_descriptors,
};

static PREF_TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempRepo {
    path: PathBuf,
}

impl TempRepo {
    fn new(label: &str) -> Result<Self, String> {
        let pid = std::process::id();
        for _ in 0..64 {
            let id = PREF_TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!("symbiote-prefs-{label}-{pid}-{id}"));
            match fs::create_dir(&path) {
                Ok(()) => return Ok(Self { path }),
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                Err(err) => return Err(format!("mkdir failed: {err}")),
            }
        }
        Err("exhausted temp dir attempts".to_owned())
    }

    fn write(&self, rel: &str, content: &str) -> Result<(), String> {
        let target = self.path.join(rel);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).map_err(|err| format!("mkdir_all failed: {err}"))?;
        }
        fs::write(&target, content).map_err(|err| format!("write failed: {err}"))
    }
}

impl Drop for TempRepo {
    fn drop(&mut self) {
        drop(fs::remove_dir_all(&self.path));
    }
}

fn live_repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .map_or_else(|| PathBuf::from("."), Path::to_path_buf)
}

#[test]
fn parses_cli_arguments_and_stratum_forms() {
    assert_eq!(parse_args(&[]), Ok(None));
    assert_eq!(
        parse_args(&["--stratum".to_owned(), "L4".to_owned()]),
        Ok(Some(WorkStratum::L4Governance))
    );
    assert_eq!(
        parse_args(&["--stratum=L3".to_owned()]),
        Ok(Some(WorkStratum::L3ArchitectureAndBoundaries))
    );
    assert_eq!(
        parse_args(&["--stratum=L2".to_owned()]),
        Ok(Some(WorkStratum::L2ContractsAndDataModels))
    );
    assert_eq!(
        parse_args(&["--stratum=l1".to_owned()]),
        Ok(Some(WorkStratum::L1ConcreteExecutionAndTriage))
    );
    assert_eq!(
        parse_args(&["--stratum=L4 Governance".to_owned()]),
        Ok(Some(WorkStratum::L4Governance))
    );
    assert!(parse_args(&["--stratum=L9".to_owned()]).is_err());
    assert!(parse_args(&["--stratum".to_owned(), "bad".to_owned()]).is_err());
    assert!(parse_args(&["--unknown".to_owned()]).is_err());
    assert!(parse_args(&["a".to_owned(), "b".to_owned()]).is_err());
    assert!(parse_args(&["--stratum".to_owned(), "L4".to_owned(), "extra".to_owned()]).is_err());
}

#[test]
fn live_repo_passes_union_provenance_and_formats_all_and_filtered_strata() -> Result<(), String> {
    let root = live_repo_root();
    check_preferences_union_provenance(&root)?;
    let entries = collect_preferences_union(&root)?;
    assert!(entries.len() > 50);

    let full = format_preferences_union(&entries, None);
    assert!(full.contains("L4 Governance"));
    assert!(full.contains("L3 Architecture and Boundaries"));
    assert!(full.contains("L2 Contracts and Data Models"));
    assert!(full.contains("L1 Concrete Execution and Triage"));
    assert!(full.contains("[xtask verify]"));
    assert!(full.contains("[rustc]"));
    assert!(full.contains("[clippy]"));
    assert!(full.contains("[cargo-deny]"));
    assert!(full.contains("[ast-grep]"));
    assert!(full.contains("[spec/PREFERENCES.md]"));

    let only_l4 = format_preferences_union(&entries, Some(WorkStratum::L4Governance));
    assert!(only_l4.contains("L4 Governance"));
    assert!(!only_l4.contains("## L1 Concrete Execution and Triage"));

    super::run(&root, &["--stratum=L4".to_owned()])?;
    assert!(super::run(&root, &["--bad".to_owned()]).is_err());
    Ok(())
}

#[test]
fn rejects_invalid_or_mismatched_workspace_lint_and_deny_descriptors() -> Result<(), String> {
    let repo = TempRepo::new("lint-deny")?;

    // Missing Cargo.toml / invalid TOML / missing [workspace.lints] / missing group.
    assert!(validate_workspace_lint_descriptors(&repo.path, WORKSPACE_LINT_DESCRIPTORS).is_err());
    repo.write("Cargo.toml", "not = [toml\n")?;
    assert!(validate_workspace_lint_descriptors(&repo.path, WORKSPACE_LINT_DESCRIPTORS).is_err());
    repo.write("Cargo.toml", "[workspace]\nmembers = []\n")?;
    assert!(validate_workspace_lint_descriptors(&repo.path, WORKSPACE_LINT_DESCRIPTORS).is_err());
    repo.write("Cargo.toml", "[workspace.lints.rust]\nunsafe_code = \"forbid\"\n")?;
    assert!(validate_workspace_lint_descriptors(&repo.path, WORKSPACE_LINT_DESCRIPTORS).is_err());

    let one_lint = [ToolRuleDescriptor {
        key: "rust::unsafe_code",
        tool: "rustc",
        stratum: WorkStratum::L3ArchitectureAndBoundaries,
        rule: "No unsafe.",
        distinction: "Memory safety.",
        origin_task: "T-1",
        enforcement_owner: "rustc (active)",
        revisit_when: "never",
    }];
    let two_lints = [one_lint[0], ToolRuleDescriptor { key: "clippy::all", ..one_lint[0] }];
    repo.write(
        "Cargo.toml",
        "[workspace.lints.rust]\nunsafe_code = \"forbid\"\n[workspace.lints.clippy]\nall = \"deny\"\n",
    )?;
    validate_workspace_lint_descriptors(&repo.path, &two_lints)?;
    // Missing descriptor for clippy::all.
    assert!(validate_workspace_lint_descriptors(&repo.path, &one_lint).is_err());
    // Stale descriptor not in Cargo.toml.
    let stale_lints =
        [two_lints[0], two_lints[1], ToolRuleDescriptor { key: "clippy::ghost", ..one_lint[0] }];
    assert!(validate_workspace_lint_descriptors(&repo.path, &stale_lints).is_err());

    // Empty / duplicate descriptor field validation.
    let empty_key = [ToolRuleDescriptor { key: " ", ..one_lint[0] }];
    assert!(validate_workspace_lint_descriptors(&repo.path, &empty_key).is_err());
    let dup_key = [one_lint[0], one_lint[0]];
    assert!(validate_workspace_lint_descriptors(&repo.path, &dup_key).is_err());
    let empty_rule = [ToolRuleDescriptor { rule: " ", ..one_lint[0] }];
    assert!(validate_workspace_lint_descriptors(&repo.path, &empty_rule).is_err());

    // Clippy disallowed-methods missing / invalid / empty / string & table forms / parity.
    assert!(validate_clippy_disallowed_method_descriptors(&repo.path, &empty_key).is_err());
    assert!(
        validate_clippy_disallowed_method_descriptors(
            &repo.path,
            CLIPPY_DISALLOWED_METHOD_DESCRIPTORS
        )
        .is_err()
    );
    repo.write(".cargo/clippy.toml", "bad = [toml\n")?;
    assert!(
        validate_clippy_disallowed_method_descriptors(
            &repo.path,
            CLIPPY_DISALLOWED_METHOD_DESCRIPTORS
        )
        .is_err()
    );
    repo.write(".cargo/clippy.toml", "allow-unwrap-in-tests = true\n")?;
    validate_clippy_disallowed_method_descriptors(&repo.path, &[])?;
    repo.write(
        ".cargo/clippy.toml",
        "disallowed-methods = [\"std::thread::sleep\", { path = \"std::time::Instant::now\", reason = \"use ClockPort\" }, { path = \"  \" }, 123]\n",
    )?;
    let clippy_pair = [
        ToolRuleDescriptor { key: "std::thread::sleep", tool: "clippy", ..one_lint[0] },
        ToolRuleDescriptor { key: "std::time::Instant::now", tool: "clippy", ..one_lint[0] },
    ];
    validate_clippy_disallowed_method_descriptors(&repo.path, &clippy_pair)?;
    assert!(validate_clippy_disallowed_method_descriptors(&repo.path, &clippy_pair[..1]).is_err());
    assert!(
        validate_clippy_disallowed_method_descriptors(
            &repo.path,
            CLIPPY_DISALLOWED_METHOD_DESCRIPTORS
        )
        .is_err()
    );

    // Cargo deny missing / invalid / stale / missing parity / empty-descriptor / partial-table branches.
    assert!(validate_cargo_deny_descriptors(&repo.path, &empty_key).is_err());
    assert!(validate_cargo_deny_descriptors(&repo.path, CARGO_DENY_RULE_DESCRIPTORS).is_err());
    repo.write(".cargo/deny.toml", "bad = [toml\n")?;
    assert!(validate_cargo_deny_descriptors(&repo.path, CARGO_DENY_RULE_DESCRIPTORS).is_err());
    repo.write(".cargo/deny.toml", "[bans]\nwildcards = \"allow\"\ndeny = [{}]\n[sources]\n")?;
    validate_cargo_deny_descriptors(&repo.path, &[])?;
    repo.write(".cargo/deny.toml", "[bans]\n")?;
    validate_cargo_deny_descriptors(&repo.path, &[])?;
    repo.write(
        ".cargo/deny.toml",
        "[licenses]\nallow = [\"MIT\"]\n[bans]\nwildcards = \"deny\"\ndeny = [{ crate = \"anyhow\" }]\n[sources]\nunknown-registry = \"deny\"\nunknown-git = \"deny\"\nrequired-git-spec = \"rev\"\n",
    )?;
    validate_cargo_deny_descriptors(&repo.path, CARGO_DENY_RULE_DESCRIPTORS)?;
    repo.write(".cargo/deny.toml", "[licenses]\nallow = [\"MIT\"]\n")?;
    assert!(validate_cargo_deny_descriptors(&repo.path, CARGO_DENY_RULE_DESCRIPTORS).is_err());
    Ok(())
}

#[test]
fn rejects_malformed_ast_grep_rules_and_residual_preferences() -> Result<(), String> {
    let repo = TempRepo::new("ast-pref")?;

    // Missing / bad YAML / empty / non-mapping / missing fields / invalid stratum.
    assert!(parse_ast_grep_rule_preferences(&repo.path).is_err());
    repo.write("rules/ast-grep/primitive-obsession.yml", ":\n  - [\n")?;
    assert!(parse_ast_grep_rule_preferences(&repo.path).is_err());
    repo.write("rules/ast-grep/primitive-obsession.yml", "")?;
    assert!(parse_ast_grep_rule_preferences(&repo.path).is_err());
    repo.write("rules/ast-grep/primitive-obsession.yml", "- just-a-list\n")?;
    assert!(parse_ast_grep_rule_preferences(&repo.path).is_err());

    let bad_rules = [
        "language: rust\n",
        "id: r1\n",
        "id: r1\nmessage: m\n",
        "id: r1\nmessage: m\nnote: |\n  plain line without colon\n  ignored: x\n  empty_val:\n  origin_task: T-1\n",
        "id: r1\nmessage: m\nnote: |\n  stratum: L9\n  origin_task: T-1\n  distinction: d\n  revisit_when: r\n",
        "id: r1\nmessage: m\nnote: |\n  stratum: L2\n  distinction: d\n  revisit_when: r\n",
        "id: r1\nmessage: m\nnote: |\n  stratum: L2\n  origin_task: T-1\n  revisit_when: r\n",
        "id: r1\nmessage: m\nnote: |\n  stratum: L2\n  origin_task: T-1\n  distinction: d\n",
    ];
    for rule_yaml in bad_rules {
        repo.write("rules/ast-grep/primitive-obsession.yml", rule_yaml)?;
        assert!(
            parse_ast_grep_rule_preferences(&repo.path).is_err(),
            "expected err for:\n{rule_yaml}"
        );
    }

    // Residual preferences parsing: missing file, missing stratum, bad stratum, fenced blocks & multiline continuations.
    assert!(parse_residual_preferences(&repo.path).is_err());
    repo.write(
        "spec/PREFERENCES.md",
        "# Title\n\n## Section\n\n- **Rule A:** Body.\n    - `origin_task`: T-1\n",
    )?;
    assert!(parse_residual_preferences(&repo.path).is_err());
    repo.write(
        "spec/PREFERENCES.md",
        "# Title\n\n## Section\n\n- **Rule A:** Body.\n    - `stratum`: L9\n",
    )?;
    assert!(parse_residual_preferences(&repo.path).is_err());

    repo.write(
        "spec/PREFERENCES.md",
        "# Intro\n\n```yaml\n- not a rule\n```\n\n## Section 1\n\n- Plain title rule\n    ```text\n    fenced inside entry\n    ```\n\n    - `stratum`: `L4 Governance`.\n    - `origin_task`:\n      T-1\n      continued origin.\n    - `enforcement_owner`: rubric\n      continued owner.\n    - `Revisit when:` never\n      continued revisit.\n\n- **Rule B:** Body B.\n    - `stratum`: `L1`.\n    - `origin_task`: T-2.\n    - `enforcement_owner`: rubric (active).\n    - `Revisit when:` later.\n\n## Section 2\n\n* **Rule C:** Body C.\n    - `stratum`: `L2`.\n    - `origin_task`: T-3.\n    - `enforcement_owner`: rubric (active).\n    - `Revisit when:` later.\n\n## Empty Trailing Section\n",
    )?;
    let parsed = parse_residual_preferences(&repo.path)?;
    assert_eq!(parsed.len(), 3);
    assert_eq!(parsed[0].id, "Plain title rule");
    assert!(parsed[0].origin_task.contains("continued origin."));
    assert!(parsed[0].enforcement_owner.contains("continued owner."));
    assert!(parsed[0].revisit_when.contains("continued revisit."));
    assert_eq!(parsed[1].stratum, WorkStratum::L1ConcreteExecutionAndTriage);
    assert_eq!(parsed[2].stratum, WorkStratum::L2ContractsAndDataModels);

    // check_preferences_union_provenance / collect_preferences_union failure propagation at every step.
    assert!(check_preferences_union_provenance(&repo.path).is_err());
    assert!(collect_preferences_union(&repo.path).is_err());
    assert!(super::run(&repo.path, &[]).is_err());

    let live = live_repo_root();
    repo.write(
        "Cargo.toml",
        &fs::read_to_string(live.join("Cargo.toml")).map_err(|e| e.to_string())?,
    )?;
    assert!(check_preferences_union_provenance(&repo.path).is_err());
    assert!(collect_preferences_union(&repo.path).is_err());
    repo.write(
        ".cargo/clippy.toml",
        &fs::read_to_string(live.join(".cargo/clippy.toml")).map_err(|e| e.to_string())?,
    )?;
    assert!(check_preferences_union_provenance(&repo.path).is_err());
    assert!(collect_preferences_union(&repo.path).is_err());
    repo.write(
        ".cargo/deny.toml",
        &fs::read_to_string(live.join(".cargo/deny.toml")).map_err(|e| e.to_string())?,
    )?;
    assert!(check_preferences_union_provenance(&repo.path).is_err());
    assert!(collect_preferences_union(&repo.path).is_err());
    repo.write(
        "rules/ast-grep/primitive-obsession.yml",
        &fs::read_to_string(live.join("rules/ast-grep/primitive-obsession.yml"))
            .map_err(|e| e.to_string())?,
    )?;
    repo.write("spec/PREFERENCES.md", "# Title\n\n## Section\n\n- **Rule A:** Body.\n")?;
    assert!(check_preferences_union_provenance(&repo.path).is_err());
    assert!(collect_preferences_union(&repo.path).is_err());
    Ok(())
}
