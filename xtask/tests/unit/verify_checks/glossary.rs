use std::collections::BTreeMap;

use super::*;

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
| `SignalEvent` | Noun | `babl` | Signal. | `babl_record_raw` |
",
    )?;
    // `dag` is allowed in `symbiote-plan` and `plan.feature`; `prompt` is allowed in `adapter-cli`.
    dir.write("spec/features/plan.feature", "Feature: TaskGraph\n  Rule: Acyclic DAG\n")?;
    dir.write("spec/features/babl.feature", "Feature: BABL\n  Scenario: Clean SignalEvent\n")?;
    dir.write("crates/symbiote-plan/src/lib.rs", "/// Validates an acyclic DAG.\npub struct G;\n")?;
    dir.write("crates/symbiote-babl/src/lib.rs", "/// Clean SignalEvent doc.\npub struct S;\n")?;
    dir.write(
        "crates/symbiote-adapter-cli/src/lib.rs",
        "/// Builds a CLI prompt.\npub struct P;\n",
    )?;
    dir.write("crates/symbiote-petri/src/lib.rs", "/// Clean PetriNet doc.\npub struct N;\n")?;
    assert_eq!(check_glossary_forbidden_synonyms(&dir.path), Ok(()));

    // `babl` synonym rejected in `symbiote-babl`, `symbiote-runtime`, `symbiote-sim`, `apps/symbiote`,
    // and `babl.feature`, while allowed in `symbiote-petri` (`core`) and `symbiote-adapter-llm` (`runtime`).
    dir.write(
        "crates/symbiote-petri/src/lib.rs",
        "/// Mentions babl_record_raw safely in core.\npub struct N;\n",
    )?;
    dir.write(
        "crates/symbiote-adapter-llm/src/lib.rs",
        "/// Mentions babl_record_raw safely in adapter-llm.\npub struct L;\n",
    )?;
    assert_eq!(check_glossary_forbidden_synonyms(&dir.path), Ok(()));
    for babl_scoped in [
        "crates/symbiote-babl/src/lib.rs",
        "crates/symbiote-runtime/src/lib.rs",
        "crates/symbiote-sim/src/lib.rs",
        "apps/symbiote/src/lib.rs",
    ] {
        dir.write(babl_scoped, "/// Uses babl_record_raw.\npub struct Bad;\n")?;
        assert!(
            check_glossary_forbidden_synonyms(&dir.path).is_err(),
            "expected `babl_record_raw` rejection in `{babl_scoped}`"
        );
        dir.write(babl_scoped, "/// Clean doc.\npub struct Ok;\n")?;
    }
    for babl_feature in [
        "spec/features/babl.feature",
        "spec/features/review.feature",
        "spec/features/watch.feature",
    ] {
        dir.write(babl_feature, "Feature: BABL\n  Given a babl_record_raw\n")?;
        assert!(
            check_glossary_forbidden_synonyms(&dir.path).is_err(),
            "expected `babl_record_raw` rejection in `{babl_feature}`"
        );
        dir.write(babl_feature, "Feature: BABL\n  Scenario: Clean SignalEvent\n")?;
    }
    dir.write("crates/symbiote-petri/src/lib.rs", "/// Clean PetriNet doc.\npub struct N;\n")?;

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
fn glossary_format_version_parity_matches_real_repository() -> Result<(), String> {
    let repo_root = crate::resolve_repo_root()?;
    super::super::glossary::check_glossary_format_version_parity(&repo_root)
}

#[test]
fn glossary_format_version_parity_rejects_stale_glossary_and_missing_entries() -> Result<(), String>
{
    let dir = TempDir::new("glossary-format-version-parity")?;
    dir.write(
        "crates/symbiote-runtime/src/domain.rs",
        "\
pub struct FormatVersion(u8);
impl FormatVersion {
    pub const CURRENT: Self = Self::const_new::<3>();
}
",
    )?;
    dir.write(
        "spec/GLOSSARY.md",
        "\
| Term | Role | Scope | Definition (Strict STE) | Forbidden Synonyms |
| --- | --- | --- | --- | --- |
| `FormatVersion` | Noun | `runtime` | A discriminator (`0..=2`: `0`, `1`, `2`). | `schema_ver` |
",
    )?;

    // Stale glossary still documenting `0..=2` fails when `FormatVersion::CURRENT` is bumped to `3`.
    let stale_err = super::super::glossary::check_glossary_format_version_parity(&dir.path)
        .err()
        .ok_or("expected stale FormatVersion glossary error")?;
    assert!(
        stale_err.contains("FormatVersion::CURRENT = 3") && stale_err.contains("0..=3"),
        "unexpected error: {stale_err}"
    );
    // Also fails through top-level `check_glossary_forbidden_synonyms`.
    assert!(check_glossary_forbidden_synonyms(&dir.path).is_err());

    // Updating the glossary to `0..=3` and `3` passes.
    dir.write(
        "spec/GLOSSARY.md",
        "\
| Term | Role | Scope | Definition (Strict STE) | Forbidden Synonyms |
| --- | --- | --- | --- | --- |
| `FormatVersion` | Noun | `runtime` | A discriminator (`0..=3`: `0`, `1`, `2`, `3`). | `schema_ver` |
",
    )?;
    assert_eq!(super::super::glossary::check_glossary_format_version_parity(&dir.path), Ok(()));
    assert_eq!(check_glossary_forbidden_synonyms(&dir.path), Ok(()));

    // Missing `FormatVersion` row fails closed.
    dir.write(
        "spec/GLOSSARY.md",
        "\
| Term | Role | Scope | Definition (Strict STE) | Forbidden Synonyms |
| --- | --- | --- | --- | --- |
| `EventLog` | Noun | `core` | History. | `ledger` |
",
    )?;
    let missing_row_err = super::super::glossary::check_glossary_format_version_parity(&dir.path)
        .err()
        .ok_or("expected missing FormatVersion row error")?;
    assert!(missing_row_err.contains("FormatVersion"), "unexpected error: {missing_row_err}");

    // Missing `FormatVersion::CURRENT` constant fails closed.
    dir.write("crates/symbiote-runtime/src/domain.rs", "pub struct FormatVersion(u8);\n")?;
    let missing_const_err = super::super::glossary::check_glossary_format_version_parity(&dir.path)
        .err()
        .ok_or("expected missing CURRENT const error")?;
    assert!(missing_const_err.contains("CURRENT"), "unexpected error: {missing_const_err}");

    Ok(())
}

#[test]
fn glossary_parser_and_format_version_edge_cases() -> Result<(), String> {
    let dir = TempDir::new("glossary-format-version-edges")?;

    // Positional literal initializer (`Self::new(4)`) is supported, while non-call,
    // non-literal, and overflowing initializers fail closed.
    dir.write(
        "spec/GLOSSARY.md",
        "\
| Term | Role | Scope | Definition (Strict STE) | Forbidden Synonyms |
| --- | --- | --- | --- | --- |
| `FormatVersion` | Noun | `runtime` | A discriminator (`0..=4`: `0`, `4`). | `schema_ver` |
",
    )?;
    dir.write(
        "crates/symbiote-runtime/src/domain.rs",
        "impl FormatVersion { pub const CURRENT: Self = Self::new(4); }\n",
    )?;
    assert_eq!(super::super::glossary::check_glossary_format_version_parity(&dir.path), Ok(()));

    for bad_domain in [
        "impl FormatVersion { pub const CURRENT: Self = OTHER; }\n",
        "impl FormatVersion { pub const CURRENT: Self = Self::new(OTHER); }\n",
        "impl FormatVersion { pub const CURRENT: Self = Self::const_new::<99999>(); }\n",
        "impl FormatVersion { pub const CURRENT: Self = Self::new(99999); }\n",
        "impl FormatVersion { pub const CURRENT: Self = Self::new(1, 2); }\n",
    ] {
        dir.write("crates/symbiote-runtime/src/domain.rs", bad_domain)?;
        assert!(
            super::super::glossary::check_glossary_format_version_parity(&dir.path).is_err(),
            "expected error for `{bad_domain}`"
        );
    }

    // Malformed glossary table (< 5 columns) fails closed in both parity and synonym parsers.
    dir.write(
        "crates/symbiote-runtime/src/domain.rs",
        "impl FormatVersion { pub const CURRENT: Self = Self::const_new::<4>(); }\n",
    )?;
    dir.write(
        "spec/GLOSSARY.md",
        "\
| pre | header |
| Term | Role | Scope | Definition (Strict STE) | Forbidden Synonyms |
| --- | --- | --- | --- | --- |
| `FormatVersion` | Noun | `runtime` |
",
    )?;
    assert!(super::super::glossary::check_glossary_format_version_parity(&dir.path).is_err());

    // Malformed rows in `parse_glossary_forbidden_synonyms` fail closed across all error arms.
    for bad_md in [
        "| `EventLog` | Noun | `core` | History. | `ledger` |\n",
        "| Term | Role | Scope | Definition | Forbidden Synonyms |\n| --- | --- | --- | --- | --- |\n| `Short` | Noun |\n",
        "| Term | Role | Scope | Definition | Forbidden Synonyms |\n| --- | --- | --- | --- | --- |\n| `` | Noun | `core` | Empty term. | `x` |\n",
        "no table at all\n",
    ] {
        assert!(
            parse_glossary_forbidden_synonyms(bad_md).is_err(),
            "expected error for `{bad_md}`"
        );
    }

    // Empty backtick token is skipped cleanly when parsing valid rows.
    let parsed = parse_glossary_forbidden_synonyms(
        "| Term | Role | Scope | Definition | Forbidden Synonyms |\n\
         | --- | --- | --- | --- | --- |\n\
         | `EventLog` | Noun | `core` | History. | ``, `ledger`, `ledger` |\n",
    )?;
    assert_eq!(
        parsed.get(&GlossaryScope::Core).and_then(|m| m.get("ledger")).map(Vec::as_slice),
        Some(&["EventLog".to_owned()][..])
    );

    Ok(())
}

#[test]
fn glossary_covers_all_scopes_word_boundaries_ast_edges_and_io_errors() -> Result<(), String> {
    // 5-column header without `Scope` at column 3 fails closed.
    assert!(
        parse_glossary_forbidden_synonyms(
            "| Term | Role | Category | Definition | Forbidden Synonyms |\n| --- | --- | --- | --- | --- |\n| `X` | Noun | `core` | Def | `bad` |\n"
        )
        .is_err()
    );

    // Synonym matching boundary edges: index 0, end of line, dot-prefixed, path-suffixed, underscore-joined.
    let synonyms = BTreeMap::from([("ledger".to_owned(), vec!["EventLog".to_owned()])]);
    assert_eq!(
        find_glossary_synonym_in_line("ledger", &synonyms),
        Some(("ledger".to_owned(), "EventLog".to_owned()))
    );
    assert_eq!(find_glossary_synonym_in_line("self.ledger", &synonyms), None);
    assert_eq!(find_glossary_synonym_in_line("ledger::Item", &synonyms), None);
    assert_eq!(find_glossary_synonym_in_line("my_ledger", &synonyms), None);

    // Missing glossary fails; glossary with zero synonyms fails.
    let empty = TempDir::new("glossary-missing")?;
    assert!(check_glossary_forbidden_synonyms(&empty.path).is_err());
    assert!(super::super::glossary::check_glossary_format_version_parity(&empty.path).is_err());

    let no_syn = TempDir::new("glossary-no-syn")?;
    no_syn.write(
        "spec/GLOSSARY.md",
        "| Term | Role | Scope | Def | Forbidden Synonyms |\n| --- | --- | --- | --- | --- |\n| `EventLog` | Noun | `core` | History. | (none) |\n",
    )?;
    assert!(check_glossary_forbidden_synonyms(&no_syn.path).is_err());

    // Feature path scopes (atlas, runtime, adapter-cli, app), missing scope map, and non-matching extensions.
    let scoped_dir = TempDir::new("glossary-all-scopes")?;
    scoped_dir.write(
        "spec/GLOSSARY.md",
        "| Term | Role | Scope | Def | Forbidden Synonyms |\n| --- | --- | --- | --- | --- |\n| `EventLog` | Noun | `core` | History. | `ledger` |\n",
    )?;
    scoped_dir.write("spec/features/notes.txt", "ledger\n")?;
    scoped_dir.write("spec/features/atlas.feature", "Feature: Atlas\n")?;
    scoped_dir.write("spec/features/babl.feature", "Feature: Babl\n")?;
    scoped_dir.write("spec/features/review.feature", "Feature: Review\n")?;
    scoped_dir.write("spec/features/watch.feature", "Feature: Watch\n")?;
    scoped_dir.write("spec/features/runtime.feature", "Feature: Runtime\n")?;
    scoped_dir.write("spec/features/adapter-llm.feature", "Feature: Llm\n")?;
    scoped_dir.write("spec/features/adapter-cli.feature", "Feature: Cli\n")?;
    scoped_dir.write("spec/features/app.feature", "Feature: App\n")?;
    scoped_dir.write("crates/symbiote-petri/README.md", "ledger\n")?;
    scoped_dir.write("crates/symbiote-petri/src/lib.rs", "/// Clean.\npub struct N;\n")?;
    assert_eq!(check_glossary_forbidden_synonyms(&scoped_dir.path), Ok(()));

    Ok(())
}

#[test]
fn glossary_format_version_parity_and_io_error_edges() -> Result<(), String> {
    // FormatVersion parity edge cases: missing glossary, missing current token (range present),
    // invalid Rust syntax, trait impl, non-path self_ty, other impl items, duplicate CURRENT,
    // and non-path / non-const / non-int call expressions.
    let fv = TempDir::new("glossary-fv-edges")?;
    fv.write(
        "crates/symbiote-runtime/src/domain.rs",
        concat!(
            "trait Marker {}\n",
            "impl Marker for FormatVersion {}\n",
            "impl (FormatVersion,) {}\n",
            "impl OtherType { const CURRENT: u16 = 1; }\n",
            "impl FormatVersion {\n",
            "    pub fn helper() {}\n",
            "    pub const OTHER: u8 = 0;\n",
            "    pub const CURRENT: Self = Self::const_new::<2>();\n",
            "}\n",
        ),
    )?;
    // Missing glossary file in parity check.
    assert!(super::super::glossary::check_glossary_format_version_parity(&fv.path).is_err());

    // Range `0..=2` present but standalone `2` absent -> fails closed.
    fv.write(
        "spec/GLOSSARY.md",
        "| Term | Role | Scope | Def | Forbidden Synonyms |\n| --- | --- | --- | --- | --- |\n| `FormatVersion` | Noun | `runtime` | Range `0..=2`. | `ver` |\n",
    )?;
    assert!(super::super::glossary::check_glossary_format_version_parity(&fv.path).is_err());

    // Now valid glossary passes against complex impl items.
    fv.write(
        "spec/GLOSSARY.md",
        "| Term | Role | Scope | Def | Forbidden Synonyms |\n| --- | --- | --- | --- | --- |\n| `FormatVersion` | Noun | `runtime` | Range `0..=2` current `2`. | `ver` |\n",
    )?;
    assert_eq!(super::super::glossary::check_glossary_format_version_parity(&fv.path), Ok(()));

    for bad_domain in [
        "impl FormatVersion { invalid syntax !!!",
        "impl FormatVersion { pub const CURRENT: Self = Self::const_new::<1>(); pub const CURRENT: Self = Self::const_new::<2>(); }",
        "impl FormatVersion { pub const CURRENT: Self = (f)(1); }",
        "impl FormatVersion { pub const CURRENT: Self = Self::const_new::<u8>(); }",
        "impl FormatVersion { pub const CURRENT: Self = Self::const_new::<\"bad\">(); }",
        "impl FormatVersion { pub const CURRENT: Self = Self::new(\"bad\"); }",
    ] {
        fv.write("crates/symbiote-runtime/src/domain.rs", bad_domain)?;
        assert!(
            super::super::glossary::check_glossary_format_version_parity(&fv.path).is_err(),
            "expected error for `{bad_domain}`"
        );
    }

    // Non-directory spec/features or crates and invalid UTF-8 files fail closed.
    let bad_feat_dir = TempDir::new("glossary-file-features")?;
    bad_feat_dir.write(
        "spec/GLOSSARY.md",
        "| Term | Role | Scope | Def | Forbidden Synonyms |\n| --- | --- | --- | --- | --- |\n| `EventLog` | Noun | `core` | History. | `ledger` |\n",
    )?;
    bad_feat_dir.write("spec/features", "not a dir")?;
    assert!(check_glossary_forbidden_synonyms(&bad_feat_dir.path).is_err());

    let bad_feat_utf8 = TempDir::new("glossary-utf8-feature")?;
    bad_feat_utf8.write(
        "spec/GLOSSARY.md",
        "| Term | Role | Scope | Def | Forbidden Synonyms |\n| --- | --- | --- | --- | --- |\n| `EventLog` | Noun | `core` | History. | `ledger` |\n",
    )?;
    bad_feat_utf8.write_bytes("spec/features/bad.feature", &[0xff])?;
    assert!(check_glossary_forbidden_synonyms(&bad_feat_utf8.path).is_err());

    let bad_crates_dir = TempDir::new("glossary-file-crates")?;
    bad_crates_dir.write(
        "spec/GLOSSARY.md",
        "| Term | Role | Scope | Def | Forbidden Synonyms |\n| --- | --- | --- | --- | --- |\n| `EventLog` | Noun | `core` | History. | `ledger` |\n",
    )?;
    bad_crates_dir.write("crates", "not a dir")?;
    assert!(check_glossary_forbidden_synonyms(&bad_crates_dir.path).is_err());

    let bad_rs_utf8 = TempDir::new("glossary-utf8-rs")?;
    bad_rs_utf8.write(
        "spec/GLOSSARY.md",
        "| Term | Role | Scope | Def | Forbidden Synonyms |\n| --- | --- | --- | --- | --- |\n| `EventLog` | Noun | `core` | History. | `ledger` |\n",
    )?;
    bad_rs_utf8.write_bytes("crates/symbiote-petri/src/bad.rs", &[0xff])?;
    assert!(check_glossary_forbidden_synonyms(&bad_rs_utf8.path).is_err());

    Ok(())
}
