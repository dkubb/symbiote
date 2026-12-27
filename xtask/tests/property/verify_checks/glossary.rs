use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use proptest::prelude::*;

use super::{
    CONTEXT_SENSITIVE_SYNONYMS, GlossaryScope, check_glossary_forbidden_synonyms,
    check_glossary_format_version_parity, extract_backtick_tokens,
    extract_format_version_current_from_source, extract_glossary_term_definition,
    extract_rust_doc_comment_line, find_glossary_synonym_in_line, is_word_or_hyphen_char,
    parse_glossary_forbidden_synonyms, parse_glossary_scope_cell, scopes_for_feature_path,
    scopes_for_source_path,
};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

struct PropTempDir {
    path: PathBuf,
}

impl PropTempDir {
    fn new(label: &str) -> Result<Self, String> {
        let base = std::env::temp_dir();
        let pid = std::process::id();
        for _ in 0..64 {
            let id = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = base.join(format!("symbiote-prop-glossary-{label}-{pid}-{id}"));
            match fs::create_dir(&path) {
                Ok(()) => return Ok(Self { path }),
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                Err(err) => return Err(format!("create_dir failed: {err}")),
            }
        }
        Err("exhausted temp dir attempts".to_owned())
    }

    fn write(&self, rel: &str, bytes: &[u8]) -> Result<(), String> {
        let target = self.path.join(rel);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).map_err(|err| format!("create_dir_all failed: {err}"))?;
        }
        fs::write(&target, bytes).map_err(|err| format!("write failed: {err}"))
    }
}

impl Drop for PropTempDir {
    fn drop(&mut self) {
        drop(fs::remove_dir_all(&self.path));
    }
}

proptest! {
    #[test]
    fn glossary_parser_handles_valid_scopes_duplicates_and_malformed_tables(
        term_a in "[A-Z][a-z]{3,8}",
        term_b in "[A-Z][a-z]{3,8}",
        syn in "[a-z]{4,9}",
        scope_idx in 0usize..6,
    ) {
        prop_assume!(term_a != term_b);
        let scope = GlossaryScope::members()[scope_idx];
        let scope_cell = format!("`{}`", scope.as_str());
        prop_assert_eq!(parse_glossary_scope_cell(&scope_cell), Ok(scope));
        prop_assert!(parse_glossary_scope_cell("`unknown-scope`").is_err());

        let md = format!(
            "# Glossary\n\
             | Term | Role | Scope | Definition | Forbidden Synonyms |\n\
             | --- | --- | --- | --- | --- |\n\
             | `{term_a}` | Noun | `{}` | Def A | `{syn}`, `{syn}` |\n\
             | `{term_b}` | Noun | `{}` | Def B | `{syn}` |\n",
            scope.as_str(),
            scope.as_str(),
        );
        let parsed = parse_glossary_forbidden_synonyms(&md);
        prop_assert!(parsed.is_ok());
        if let Ok(map) = parsed {
            let entry = map.get(&scope).and_then(|m| m.get(&syn));
            prop_assert_eq!(entry, Some(&vec![term_a.clone(), term_b.clone()]));
        }

        // Duplicate canonical term fails.
        let dup_md = format!(
            "| Term | Role | Scope | Definition | Forbidden Synonyms |\n\
             | --- | --- | --- | --- | --- |\n\
             | `{term_a}` | Noun | `core` | A | `{syn}` |\n\
             | `{term_a}` | Noun | `core` | B | `{syn}` |\n"
        );
        prop_assert!(parse_glossary_forbidden_synonyms(&dup_md).is_err());

        // Missing Scope header, short header, row before header, short row, empty term, invalid scope, missing header.
        prop_assert!(parse_glossary_forbidden_synonyms("| Term | Role | Wrong | Def | Syn |\n").is_err());
        prop_assert!(parse_glossary_forbidden_synonyms("| Term | Role | Scope |\n").is_err());
        prop_assert!(parse_glossary_forbidden_synonyms("| `A` | Noun | `core` | Def | `x` |\n").is_err());
        prop_assert!(
            parse_glossary_forbidden_synonyms(
                "| Term | Role | Scope | Definition | Forbidden Synonyms |\n| `A` | Noun | `core` |\n"
            )
            .is_err()
        );
        prop_assert!(
            parse_glossary_forbidden_synonyms(
                "| Term | Role | Scope | Definition | Forbidden Synonyms |\n| `` | Noun | `core` | D | `x` |\n"
            )
            .is_err()
        );
        prop_assert!(
            parse_glossary_forbidden_synonyms(
                "| Term | Role | Scope | Definition | Forbidden Synonyms |\n| `A` | Noun | `bad` | D | `x` |\n"
            )
            .is_err()
        );
        prop_assert!(parse_glossary_forbidden_synonyms("# No table here\n").is_err());
    }

    #[test]
    fn find_glossary_synonym_respects_word_boundaries_paths_and_context_sensitive_list(
        syn in "z[a-z]{4,8}",
        canon in "[A-Z][a-z]{3,8}",
        ctx_idx in 0usize..CONTEXT_SENSITIVE_SYNONYMS.len(),
    ) {
        let mut map = BTreeMap::new();
        map.insert(syn.clone(), vec![canon.clone()]);
        map.insert(CONTEXT_SENSITIVE_SYNONYMS[ctx_idx].to_owned(), vec!["Canonical".to_owned()]);

        // Direct occurrence matches case-insensitively.
        let upper = syn.to_ascii_uppercase();
        prop_assert_eq!(
            find_glossary_synonym_in_line(&format!("use {upper} here"), &map),
            Some((syn.clone(), canon.clone()))
        );
        prop_assert_eq!(find_glossary_synonym_in_line(&syn, &map), Some((syn.clone(), canon)));

        // Embedded in identifier or hyphenated word is skipped.
        prop_assert_eq!(find_glossary_synonym_in_line(&format!("pre{syn}post"), &map), None);
        prop_assert_eq!(find_glossary_synonym_in_line(&format!("{syn}-extra"), &map), None);
        prop_assert_eq!(find_glossary_synonym_in_line(&format!("pre-{syn}"), &map), None);

        // Rust path / field access is skipped.
        prop_assert_eq!(find_glossary_synonym_in_line(&format!("mod::{syn}"), &map), None);
        prop_assert_eq!(find_glossary_synonym_in_line(&format!("val.{syn}"), &map), None);
        prop_assert_eq!(find_glossary_synonym_in_line(&format!("{syn}::Item"), &map), None);

        // Context-sensitive synonym is skipped.
        prop_assert_eq!(
            find_glossary_synonym_in_line(CONTEXT_SENSITIVE_SYNONYMS[ctx_idx], &map),
            None
        );

        prop_assert!(is_word_or_hyphen_char(b'a'));
        prop_assert!(is_word_or_hyphen_char(b'_'));
        prop_assert!(is_word_or_hyphen_char(b'-'));
        prop_assert!(!is_word_or_hyphen_char(b' '));
    }

    #[test]
    fn extract_doc_comments_tokens_scopes_and_format_version_ast_work_deterministically(
        ver in 0u16..500,
        body in "[a-zA-Z0-9 ]{1,16}",
    ) {
        // Doc comment extraction.
        let outer_doc = format!("  ///{body}");
        let inner_doc = format!("//!{body}");
        prop_assert_eq!(extract_rust_doc_comment_line(&outer_doc), Some(body.as_str()));
        prop_assert_eq!(extract_rust_doc_comment_line("///"), Some(""));
        prop_assert_eq!(extract_rust_doc_comment_line(&inner_doc), Some(body.as_str()));
        prop_assert_eq!(extract_rust_doc_comment_line("//// four slashes"), None);
        prop_assert_eq!(extract_rust_doc_comment_line("// normal comment"), None);
        prop_assert_eq!(extract_rust_doc_comment_line("let x = 1;"), None);

        // Backtick tokens skip empty spans.
        let tok_line = format!("`a` `` `  ` `{ver}`");
        let ver_str = ver.to_string();
        prop_assert_eq!(extract_backtick_tokens(&tok_line), vec!["a", ver_str.as_str()]);

        // Feature and source scope routing.
        prop_assert_eq!(scopes_for_feature_path(Path::new("spec/features/atlas.feature")), &[GlossaryScope::Atlas]);
        prop_assert_eq!(scopes_for_feature_path(Path::new("spec/features/babl.feature")), &[GlossaryScope::Babl]);
        prop_assert_eq!(scopes_for_feature_path(Path::new("spec/features/plan.feature")), &[GlossaryScope::Plan]);
        prop_assert_eq!(
            scopes_for_feature_path(Path::new("spec/features/runtime.feature")),
            &[GlossaryScope::Runtime, GlossaryScope::Babl]
        );
        prop_assert_eq!(
            scopes_for_feature_path(Path::new("spec/features/sim.feature")),
            &[GlossaryScope::Runtime, GlossaryScope::Babl]
        );
        prop_assert_eq!(
            scopes_for_feature_path(Path::new("spec/features/review.feature")),
            &[GlossaryScope::Runtime, GlossaryScope::Babl]
        );
        prop_assert_eq!(
            scopes_for_feature_path(Path::new("spec/features/watch.feature")),
            &[GlossaryScope::Runtime, GlossaryScope::Babl]
        );
        prop_assert_eq!(scopes_for_feature_path(Path::new("spec/features/adapter-llm.feature")), &[GlossaryScope::Runtime]);
        prop_assert_eq!(
            scopes_for_feature_path(Path::new("spec/features/adapter-cli.feature")),
            &[GlossaryScope::AdapterCli, GlossaryScope::Runtime]
        );
        prop_assert_eq!(
            scopes_for_feature_path(Path::new("spec/features/app.feature")),
            &[GlossaryScope::Runtime, GlossaryScope::Plan, GlossaryScope::Babl]
        );
        prop_assert_eq!(scopes_for_feature_path(Path::new("spec/features/petri.feature")), &[GlossaryScope::Core]);

        prop_assert_eq!(scopes_for_source_path(Path::new("crates/symbiote-atlas/src/lib.rs")), &[GlossaryScope::Atlas]);
        prop_assert_eq!(scopes_for_source_path(Path::new("crates/symbiote-babl/src/lib.rs")), &[GlossaryScope::Babl]);
        prop_assert_eq!(scopes_for_source_path(Path::new("crates/symbiote-plan/src/lib.rs")), &[GlossaryScope::Plan]);
        prop_assert_eq!(
            scopes_for_source_path(Path::new("crates/symbiote-babl-runner/src/lib.rs")),
            &[GlossaryScope::Runtime, GlossaryScope::Babl]
        );
        prop_assert_eq!(
            scopes_for_source_path(Path::new("crates/symbiote-runtime/src/lib.rs")),
            &[GlossaryScope::Runtime, GlossaryScope::Babl]
        );
        prop_assert_eq!(
            scopes_for_source_path(Path::new("crates/symbiote-sim/src/lib.rs")),
            &[GlossaryScope::Runtime, GlossaryScope::Babl]
        );
        prop_assert_eq!(scopes_for_source_path(Path::new("crates/symbiote-adapter-llm/src/lib.rs")), &[GlossaryScope::Runtime]);
        prop_assert_eq!(scopes_for_source_path(Path::new("crates/symbiote-provider-contract/src/lib.rs")), &[GlossaryScope::Runtime]);
        prop_assert_eq!(
            scopes_for_source_path(Path::new("crates/symbiote-adapter-cli/src/lib.rs")),
            &[GlossaryScope::AdapterCli, GlossaryScope::Runtime]
        );
        prop_assert_eq!(
            scopes_for_source_path(Path::new("apps/symbiote/src/main.rs")),
            &[GlossaryScope::Runtime, GlossaryScope::Plan, GlossaryScope::Babl]
        );
        prop_assert_eq!(scopes_for_source_path(Path::new("crates/symbiote-petri/src/lib.rs")), &[GlossaryScope::Core]);

        // FormatVersion::CURRENT AST extraction (const generic and single-arg forms).
        let const_generic_src = format!(
            "struct Foo;\n\
             impl Trait for FormatVersion {{}}\n\
             impl (u8,) {{}}\n\
             impl Other {{ const CURRENT: u16 = 1; }}\n\
             impl FormatVersion {{\n\
                 fn helper() {{}}\n\
                 const OTHER: u16 = 0;\n\
                 pub const CURRENT: Self = Self::from_const::<{ver}>();\n\
             }}\n"
        );
        prop_assert_eq!(extract_format_version_current_from_source(&const_generic_src), Ok(ver));

        let single_arg_src = format!(
            "impl FormatVersion {{ pub const CURRENT: Self = Self::new({ver}); }}"
        );
        prop_assert_eq!(extract_format_version_current_from_source(&single_arg_src), Ok(ver));

        // Error paths in FormatVersion::CURRENT extraction.
        for bad_src in [
            "not valid rust {{{",
            "impl FormatVersion {}",
            "impl FormatVersion { const CURRENT: u16 = 1; }",
            "impl FormatVersion { const CURRENT: Self = (make_ver)(1, 2); }",
            "impl FormatVersion { const CURRENT: Self = Self::from_const::<u16, { 1 + 1 }>(); }",
            "impl FormatVersion { const CURRENT: Self = Self::from_const::<\"x\">(); }",
            "impl FormatVersion { const CURRENT: Self = Self::from_const::<99999>(); }",
            "impl FormatVersion { const CURRENT: Self = Self::new(1, 2); }",
            "impl FormatVersion { const CURRENT: Self = Self::new(foo); }",
            "impl FormatVersion { const CURRENT: Self = Self::new(99999); }",
            "impl FormatVersion { const CURRENT: Self = Self::new(\"bad\"); }",
            "impl FormatVersion { const CURRENT: Self = Self::new(1); const CURRENT: Self = Self::new(2); }",
        ] {
            let err_res = extract_format_version_current_from_source(bad_src);
            prop_assert!(err_res.is_err());
        }

        // extract_glossary_term_definition paths.
        let glossary_with_fv = format!(
            "Intro\n| before | header |\n\
             | Term | Role | Scope | Definition | Forbidden Synonyms |\n\
             | --- | --- | --- | --- | --- |\n\
             | `Other` | Noun | `core` | Other def | `foo` |\n\
             | `FormatVersion` | Type | `runtime` | Supported `0..={ver}`, current `{ver}`. | `ver` |\n"
        );
        let def = extract_glossary_term_definition(&glossary_with_fv, "FormatVersion");
        prop_assert!(def.is_ok());
        prop_assert!(extract_glossary_term_definition(&glossary_with_fv, "Missing").is_err());
        prop_assert!(
            extract_glossary_term_definition(
                "| Term | Role | Scope | Definition | Forbidden Synonyms |\n| `Short` | A |\n",
                "Short"
            )
            .is_err()
        );
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(4))]

    #[test]
    fn check_glossary_forbidden_synonyms_and_format_version_parity_end_to_end(
        ver in 1u16..20,
        syn in "z[a-z]{4,7}",
    ) {
        let dir = PropTempDir::new("e2e").map_err(TestCaseError::fail)?;

        // Missing glossary fails.
        prop_assert!(check_glossary_forbidden_synonyms(&dir.path).is_err());

        // Invalid glossary fails.
        dir.write("spec/GLOSSARY.md", b"# Empty\n").map_err(TestCaseError::fail)?;
        prop_assert!(check_glossary_forbidden_synonyms(&dir.path).is_err());

        // Glossary with zero forbidden synonyms fails.
        dir.write(
            "spec/GLOSSARY.md",
            b"| Term | Role | Scope | Definition | Forbidden Synonyms |\n| --- | --- | --- | --- | --- |\n| `EventLog` | Noun | `core` | History | none |\n",
        )
        .map_err(TestCaseError::fail)?;
        prop_assert!(check_glossary_forbidden_synonyms(&dir.path).is_err());

        // Valid glossary + clean feature + clean crate + non-feature/non-rs ignored files.
        let valid_glossary = format!(
            "| Term | Role | Scope | Definition | Forbidden Synonyms |\n\
             | --- | --- | --- | --- | --- |\n\
             | `EventLog` | Noun | `core` | History | `{syn}` |\n\
             | `FormatVersion` | Type | `runtime` | Range `0..={ver}` current `{ver}` | `verbad` |\n"
        );
        dir.write("spec/GLOSSARY.md", valid_glossary.as_bytes()).map_err(TestCaseError::fail)?;
        dir.write("spec/features/petri.feature", b"Feature: Petri\n  Scenario: Clean\n")
            .map_err(TestCaseError::fail)?;
        dir.write("spec/features/notes.txt", syn.as_bytes()).map_err(TestCaseError::fail)?;
        dir.write("crates/symbiote-petri/src/lib.rs", b"/// Clean doc.\npub fn ok() {}\n")
            .map_err(TestCaseError::fail)?;
        dir.write("crates/symbiote-petri/README.md", syn.as_bytes()).map_err(TestCaseError::fail)?;
        dir.write("apps/symbiote/src/main.rs", format!("/// Core synonym {syn} allowed in runtime+plan.\nfn main() {{}}\n").as_bytes())
            .map_err(TestCaseError::fail)?;

        // Without symbiote-runtime/src/domain.rs: passes.
        prop_assert!(check_glossary_forbidden_synonyms(&dir.path).is_ok());

        // With matching symbiote-runtime/src/domain.rs: passes.
        dir.write(
            "crates/symbiote-runtime/src/domain.rs",
            format!("impl FormatVersion {{ pub const CURRENT: Self = Self::from_const::<{ver}>(); }}\n").as_bytes(),
        )
        .map_err(TestCaseError::fail)?;
        prop_assert!(check_glossary_forbidden_synonyms(&dir.path).is_ok());

        // Out-of-sync FormatVersion fails both directly and via check_glossary_forbidden_synonyms.
        let wrong_ver = ver + 1;
        dir.write(
            "crates/symbiote-runtime/src/domain.rs",
            format!("impl FormatVersion {{ pub const CURRENT: Self = Self::from_const::<{wrong_ver}>(); }}\n").as_bytes(),
        )
        .map_err(TestCaseError::fail)?;
        prop_assert!(check_glossary_format_version_parity(&dir.path).is_err());
        prop_assert!(check_glossary_forbidden_synonyms(&dir.path).is_err());

        // Range present (`0..={ver}`) but standalone `{ver}` missing also fails parity.
        dir.write(
            "crates/symbiote-runtime/src/domain.rs",
            format!("impl FormatVersion {{ pub const CURRENT: Self = Self::from_const::<{ver}>(); }}\n").as_bytes(),
        )
        .map_err(TestCaseError::fail)?;
        let missing_current_glossary = format!(
            "| Term | Role | Scope | Definition | Forbidden Synonyms |\n\
             | --- | --- | --- | --- | --- |\n\
             | `EventLog` | Noun | `core` | History | `{syn}` |\n\
             | `FormatVersion` | Type | `runtime` | Range `0..={ver}` only | `verbad` |\n"
        );
        dir.write("spec/GLOSSARY.md", missing_current_glossary.as_bytes())
            .map_err(TestCaseError::fail)?;
        prop_assert!(check_glossary_format_version_parity(&dir.path).is_err());
        dir.write("spec/GLOSSARY.md", valid_glossary.as_bytes()).map_err(TestCaseError::fail)?;

        // Unparseable domain.rs fails.
        dir.write("crates/symbiote-runtime/src/domain.rs", b"impl FormatVersion {}\n")
            .map_err(TestCaseError::fail)?;
        prop_assert!(check_glossary_format_version_parity(&dir.path).is_err());

        // Restore valid domain.rs, test missing FormatVersion row and unreadable files.
        dir.write(
            "crates/symbiote-runtime/src/domain.rs",
            format!("impl FormatVersion {{ pub const CURRENT: Self = Self::from_const::<{ver}>(); }}\n").as_bytes(),
        )
        .map_err(TestCaseError::fail)?;

        // Forbidden synonym in matching feature fails.
        dir.write("spec/features/petri.feature", format!("Scenario: Uses {syn}\n").as_bytes())
            .map_err(TestCaseError::fail)?;
        prop_assert!(check_glossary_forbidden_synonyms(&dir.path).is_err());

        // Unreadable feature fails.
        dir.write("spec/features/petri.feature", &[0xff, 0xfe]).map_err(TestCaseError::fail)?;
        prop_assert!(check_glossary_forbidden_synonyms(&dir.path).is_err());

        // Restore clean feature; forbidden synonym in matching Rust doc comment fails.
        dir.write("spec/features/petri.feature", b"Feature: Clean\n")
            .map_err(TestCaseError::fail)?;
        dir.write("crates/symbiote-petri/src/lib.rs", format!("/// Bad {syn}\npub fn ok() {{}}\n").as_bytes())
            .map_err(TestCaseError::fail)?;
        prop_assert!(check_glossary_forbidden_synonyms(&dir.path).is_err());

        // Unreadable Rust file fails.
        dir.write("crates/symbiote-petri/src/lib.rs", &[0xff, 0xfe]).map_err(TestCaseError::fail)?;
        prop_assert!(check_glossary_forbidden_synonyms(&dir.path).is_err());

        // Non-directory `crates` and `spec/features` trigger collect_files errors cleanly.
        drop(fs::remove_dir_all(dir.path.join("crates")));
        dir.write("crates", b"not a dir").map_err(TestCaseError::fail)?;
        prop_assert!(check_glossary_forbidden_synonyms(&dir.path).is_err());
        drop(fs::remove_dir_all(dir.path.join("spec/features")));
        dir.write("spec/features", b"not a dir").map_err(TestCaseError::fail)?;
        prop_assert!(check_glossary_forbidden_synonyms(&dir.path).is_err());

        // FormatVersion parity errors: unreadable domain.rs, unreadable GLOSSARY.md, missing row.
        let fv_dir = PropTempDir::new("fv-err").map_err(TestCaseError::fail)?;
        prop_assert!(check_glossary_format_version_parity(&fv_dir.path).is_err());
        fv_dir
            .write(
                "crates/symbiote-runtime/src/domain.rs",
                format!("impl FormatVersion {{ pub const CURRENT: Self = Self::new({ver}); }}\n").as_bytes(),
            )
            .map_err(TestCaseError::fail)?;
        prop_assert!(check_glossary_format_version_parity(&fv_dir.path).is_err());
        fv_dir
            .write(
                "spec/GLOSSARY.md",
                b"| Term | Role | Scope | Definition | Forbidden Synonyms |\n| --- | --- | --- | --- | --- |\n",
            )
            .map_err(TestCaseError::fail)?;
        prop_assert!(check_glossary_format_version_parity(&fv_dir.path).is_err());
    }
}
