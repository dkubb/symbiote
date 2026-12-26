use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use proptest::prelude::*;

use crate::domain::WorkStratum;

use super::{
    CARGO_DENY_RULE_DESCRIPTORS, CLIPPY_DISALLOWED_METHOD_DESCRIPTORS, PreferenceUnionEntry,
    ToolRuleDescriptor, WORKSPACE_LINT_DESCRIPTORS, check_preferences_union_provenance,
    collect_preferences_union, format_preferences_union, parse_args,
    parse_ast_grep_rule_preferences, parse_residual_preferences, run,
    validate_cargo_deny_descriptors, validate_clippy_disallowed_method_descriptors,
    validate_tool_descriptor_fields, validate_workspace_lint_descriptors,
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
            let path = base.join(format!("symbiote-prop-prefs-{label}-{pid}-{id}"));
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

fn sample_descriptor(key: &'static str) -> ToolRuleDescriptor {
    ToolRuleDescriptor {
        key,
        tool: "rustc",
        stratum: WorkStratum::L1ConcreteExecutionAndTriage,
        rule: "Keep rule",
        distinction: "Prevents bug",
        origin_task: "T-1",
        enforcement_owner: "tool (active)",
        revisit_when: "never",
    }
}

fn stratum_short(stratum: WorkStratum) -> &'static str {
    match stratum {
        WorkStratum::L4Governance => "L4",
        WorkStratum::L3ArchitectureAndBoundaries => "L3",
        WorkStratum::L2ContractsAndDataModels => "L2",
        WorkStratum::L1ConcreteExecutionAndTriage => "L1",
    }
}

proptest! {
    #[test]
    fn parse_args_and_format_preferences_union_respect_stratum_filtering(
        stratum_idx in 0usize..4,
        bad_flag in "--[a-z]{3,8}",
    ) {
        prop_assume!(bad_flag != "--stratum");
        let stratum = WorkStratum::members()[stratum_idx];
        let code = stratum_short(stratum);

        prop_assert_eq!(parse_args(&[]), Ok(None));
        prop_assert_eq!(parse_args(&["--stratum".to_owned(), code.to_owned()]), Ok(Some(stratum)));
        prop_assert_eq!(parse_args(&[format!("--stratum={code}")]), Ok(Some(stratum)));
        prop_assert!(parse_args(&["--stratum".to_owned(), "L9".to_owned()]).is_err());
        prop_assert!(parse_args(&["--stratum=L9".to_owned()]).is_err());
        prop_assert!(parse_args(std::slice::from_ref(&bad_flag)).is_err());
        prop_assert!(parse_args(&[bad_flag.clone(), code.to_owned()]).is_err());
        prop_assert!(parse_args(&["--stratum".to_owned(), code.to_owned(), bad_flag]).is_err());

        let entries: Vec<PreferenceUnionEntry> = WorkStratum::members()
            .iter()
            .map(|&s| PreferenceUnionEntry {
                id: format!("rule-{}", stratum_short(s)),
                source: "test".to_owned(),
                stratum: s,
                rule: "Rule text".to_owned(),
                distinction: "Distinction".to_owned(),
                origin_task: "T-1".to_owned(),
                enforcement_owner: "owner (active)".to_owned(),
                revisit_when: "never".to_owned(),
            })
            .collect();

        let all_rendered = format_preferences_union(&entries, None);
        prop_assert!(all_rendered.contains("Total entries: 4"));
        let filtered = format_preferences_union(&entries, Some(stratum));
        prop_assert!(filtered.contains("Total entries: 1"));
        prop_assert!(filtered.contains(stratum.as_str()));
    }

    #[test]
    fn validate_tool_descriptor_fields_rejects_empty_and_duplicate_keys(
        empty_field_idx in 0usize..7,
    ) {
        let ok = [sample_descriptor("rust::a"), sample_descriptor("rust::b")];
        prop_assert!(validate_tool_descriptor_fields("TEST", &ok).is_ok());

        let dup = [sample_descriptor("rust::a"), sample_descriptor("rust::a")];
        prop_assert!(validate_tool_descriptor_fields("TEST", &dup).is_err());

        let mut bad = sample_descriptor("rust::a");
        match empty_field_idx {
            0 => bad.key = "   ",
            1 => bad.tool = "",
            2 => bad.rule = "",
            3 => bad.distinction = "",
            4 => bad.origin_task = "",
            5 => bad.enforcement_owner = "",
            _ => bad.revisit_when = "",
        }
        prop_assert!(validate_tool_descriptor_fields("TEST", &[bad]).is_err());
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(4))]

    #[test]
    fn workspace_lint_and_cargo_deny_validators_enforce_exact_key_parity(
        lint_name in "lint_[a-z]{3,6}",
        crate_name in "ban_[a-z]{3,6}",
    ) {
        let dir = PropTempDir::new("parity").map_err(TestCaseError::fail)?;

        // Invalid descriptor propagates immediately.
        let mut empty_desc = sample_descriptor("rust::a");
        empty_desc.key = "";
        prop_assert!(validate_workspace_lint_descriptors(&dir.path, &[empty_desc]).is_err());
        prop_assert!(
            validate_clippy_disallowed_method_descriptors(&dir.path, &[empty_desc]).is_err()
        );
        prop_assert!(validate_cargo_deny_descriptors(&dir.path, &[empty_desc]).is_err());

        // Missing Cargo.toml / clippy.toml / deny.toml fail.
        let lint_descs = [sample_descriptor("rust::warnings"), sample_descriptor("clippy::all")];
        prop_assert!(validate_workspace_lint_descriptors(&dir.path, &lint_descs).is_err());
        let clippy_descs = [
            sample_descriptor("std::thread::sleep"),
            sample_descriptor("std::time::Instant::now"),
        ];
        prop_assert!(
            validate_clippy_disallowed_method_descriptors(&dir.path, &clippy_descs).is_err()
        );
        let deny_descs = [
            sample_descriptor("licenses.allow"),
            sample_descriptor("bans.wildcards"),
            sample_descriptor("bans.deny.anyhow"),
            sample_descriptor("sources.unknown-registry"),
            sample_descriptor("sources.unknown-git"),
            sample_descriptor("sources.required-git-spec"),
        ];
        prop_assert!(validate_cargo_deny_descriptors(&dir.path, &deny_descs).is_err());

        // Invalid TOML, missing [workspace.lints], missing rust/clippy tables fail.
        for bad_cargo in [
            "broken = [toml\n",
            "[workspace]\n",
            "[workspace.lints.rust]\nwarnings = \"deny\"\n",
            "[workspace.lints.clippy]\nall = \"deny\"\n",
        ] {
            dir.write("Cargo.toml", bad_cargo.as_bytes()).map_err(TestCaseError::fail)?;
            prop_assert!(validate_workspace_lint_descriptors(&dir.path, &lint_descs).is_err());
        }

        // Exact match passes; extra configured lint fails (missing descriptor); extra descriptor fails (stale).
        dir.write(
            "Cargo.toml",
            b"[workspace.lints.rust]\nwarnings = \"deny\"\n[workspace.lints.clippy]\nall = \"deny\"\n",
        )
        .map_err(TestCaseError::fail)?;
        prop_assert!(validate_workspace_lint_descriptors(&dir.path, &lint_descs).is_ok());

        dir.write(
            "Cargo.toml",
            format!(
                "[workspace.lints.rust]\nwarnings = \"deny\"\n{lint_name} = \"deny\"\n[workspace.lints.clippy]\nall = \"deny\"\n"
            )
            .as_bytes(),
        )
        .map_err(TestCaseError::fail)?;
        prop_assert!(validate_workspace_lint_descriptors(&dir.path, &lint_descs).is_err());

        dir.write(
            "Cargo.toml",
            b"[workspace.lints.rust]\n[workspace.lints.clippy]\nall = \"deny\"\n",
        )
        .map_err(TestCaseError::fail)?;
        prop_assert!(validate_workspace_lint_descriptors(&dir.path, &lint_descs).is_err());

        // clippy.toml disallowed-methods: invalid TOML, empty, string + inline table entries, parity.
        dir.write(".cargo/clippy.toml", b"bad = [toml\n").map_err(TestCaseError::fail)?;
        prop_assert!(
            validate_clippy_disallowed_method_descriptors(&dir.path, &clippy_descs).is_err()
        );

        dir.write(".cargo/clippy.toml", b"allow-unwrap-in-tests = true\n")
            .map_err(TestCaseError::fail)?;
        prop_assert!(validate_clippy_disallowed_method_descriptors(&dir.path, &[]).is_ok());

        let clippy_cfg = concat!(
            "disallowed-methods = [\n",
            "    \"std::thread::sleep\",\n",
            "    { path = \"std::time::Instant::now\", reason = \"inject ClockPort\" },\n",
            "    { path = \" \" },\n",
            "    42,\n",
            "]\n",
        );
        dir.write(".cargo/clippy.toml", clippy_cfg.as_bytes()).map_err(TestCaseError::fail)?;
        prop_assert!(
            validate_clippy_disallowed_method_descriptors(&dir.path, &clippy_descs).is_ok()
        );
        prop_assert!(
            validate_clippy_disallowed_method_descriptors(&dir.path, &clippy_descs[..1]).is_err()
        );

        // cargo-deny: invalid TOML, completely empty, bans without deny list, wildcards != deny, exact match.
        dir.write(".cargo/deny.toml", b"bad = [toml\n").map_err(TestCaseError::fail)?;
        prop_assert!(validate_cargo_deny_descriptors(&dir.path, &deny_descs).is_err());

        dir.write(".cargo/deny.toml", b"").map_err(TestCaseError::fail)?;
        prop_assert!(validate_cargo_deny_descriptors(&dir.path, &[]).is_ok());

        dir.write(".cargo/deny.toml", b"[bans]\nwildcards = \"deny\"\n")
            .map_err(TestCaseError::fail)?;
        prop_assert!(
            validate_cargo_deny_descriptors(&dir.path, &[sample_descriptor("bans.wildcards")])
                .is_ok()
        );

        dir.write(
            ".cargo/deny.toml",
            b"[bans]\nwildcards = \"allow\"\ndeny = [{ name = \"ignored\" }]\n[sources]\n",
        )
        .map_err(TestCaseError::fail)?;
        prop_assert!(validate_cargo_deny_descriptors(&dir.path, &[]).is_ok());

        let full_deny = concat!(
            "[licenses]\nallow = [\"MIT\"]\n",
            "[bans]\nwildcards = \"deny\"\ndeny = [{ crate = \"anyhow\" }, { other = \"x\" }]\n",
            "[sources]\nunknown-registry = \"deny\"\nunknown-git = \"deny\"\nrequired-git-spec = \"rev\"\n",
        );
        dir.write(".cargo/deny.toml", full_deny.as_bytes()).map_err(TestCaseError::fail)?;
        prop_assert!(validate_cargo_deny_descriptors(&dir.path, &deny_descs).is_ok());

        // Adding another denied crate triggers missing-descriptor error.
        let extra_deny = format!(
            "[licenses]\nallow = [\"MIT\"]\n[bans]\nwildcards = \"deny\"\ndeny = [{{ crate = \"anyhow\" }}, {{ crate = \"{crate_name}\" }}]\n[sources]\nunknown-registry = \"deny\"\nunknown-git = \"deny\"\nrequired-git-spec = \"rev\"\n"
        );
        dir.write(".cargo/deny.toml", extra_deny.as_bytes()).map_err(TestCaseError::fail)?;
        prop_assert!(validate_cargo_deny_descriptors(&dir.path, &deny_descs).is_err());
    }

    #[test]
    fn ast_grep_and_residual_preference_parsers_validate_metadata_and_fences(
        rule_id in "[a-z]{3,8}-rule",
        stratum_idx in 0usize..4,
    ) {
        let stratum = WorkStratum::members()[stratum_idx];
        let dir = PropTempDir::new("parsers").map_err(TestCaseError::fail)?;

        // Missing files fail.
        prop_assert!(parse_ast_grep_rule_preferences(&dir.path).is_err());
        prop_assert!(parse_residual_preferences(&dir.path).is_err());

        // ast-grep malformed variants.
        for bad_yml in [
            "invalid: [yaml\n",
            "",
            "- not-a-map\n",
            "id: \"\"\nmessage: m\nnote: n\n",
            "id: r\nmessage: \"\"\nnote: n\n",
            "id: r\nmessage: m\nnote: \"\"\n",
            "id: r\nmessage: m\nnote: |\n  no_colon_line\n  empty_val:\n  other: x\n",
            "id: r\nmessage: m\nnote: |\n  stratum: INVALID\n  origin_task: T-1\n  distinction: d\n  revisit_when: r\n",
            "id: r\nmessage: m\nnote: |\n  stratum: L2\n  distinction: d\n  revisit_when: r\n",
            "id: r\nmessage: m\nnote: |\n  stratum: L2\n  origin_task: T-1\n  revisit_when: r\n",
            "id: r\nmessage: m\nnote: |\n  stratum: L2\n  origin_task: T-1\n  distinction: d\n",
        ] {
            dir.write("rules/ast-grep/primitive-obsession.yml", bad_yml.as_bytes())
                .map_err(TestCaseError::fail)?;
            prop_assert!(parse_ast_grep_rule_preferences(&dir.path).is_err());
        }

        // Valid ast-grep rule with extra note lines.
        let valid_ast = format!(
            concat!(
                "id: {rule_id}\n",
                "message: Avoid raw primitives\n",
                "note: |\n",
                "  plain prose line\n",
                "  empty_key:\n",
                "  ignored: val\n",
                "  stratum: {code}\n",
                "  origin_task: T-1\n",
                "  distinction: Type safety\n",
                "  revisit_when: never\n",
            ),
            rule_id = rule_id,
            code = stratum_short(stratum),
        );
        dir.write("rules/ast-grep/primitive-obsession.yml", valid_ast.as_bytes())
            .map_err(TestCaseError::fail)?;
        let parsed_ast = parse_ast_grep_rule_preferences(&dir.path).map_err(TestCaseError::fail)?;
        prop_assert_eq!(parsed_ast.len(), 1);
        prop_assert_eq!(parsed_ast[0].stratum, stratum);

        // Residual preferences: fence before section, fence inside entry, `- ` and `* ` bullets,
        // bold and non-bold titles, wrapped metadata continuations (both initially empty and non-empty),
        // plain prose continuation, multiple `## ` sections.
        let valid_prefs = format!(
            concat!(
                "# Preferences\n",
                "Preamble before section.\n",
                "```text\n",
                "- ignored inside preamble fence\n",
                "```\n",
                "## 1. First Section\n",
                "- **Bold Rule:** Primary prose.\n",
                "  Continuation prose.\n",
                "  ```rust\n",
                "  // fence inside entry\n",
                "  ```\n",
                "  - `stratum`: `{code}`\n",
                "  - `origin_task`: T-1\n",
                "    continued origin\n",
                "  - `enforcement_owner`:\n",
                "    wrapped owner\n",
                "  - `Revisit when:` initial\n",
                "    wrapped revisit\n",
                "\n",
                "* Plain non-bold rule\n",
                "  - `stratum`: `{code}`\n",
                "  - `origin_task`: T-2\n",
                "  - `enforcement_owner`: review\n",
                "  - `Revisit when:` later\n",
                "## 2. Second Section\n",
                "- **Last Rule:** Flushed at EOF.\n",
                "  - `stratum`: `{code}`\n",
            ),
            code = stratum_short(stratum),
        );
        dir.write("spec/PREFERENCES.md", valid_prefs.as_bytes()).map_err(TestCaseError::fail)?;
        let parsed_res = parse_residual_preferences(&dir.path).map_err(TestCaseError::fail)?;
        prop_assert_eq!(parsed_res.len(), 3);
        prop_assert_eq!(parsed_res[0].id.as_str(), "Bold Rule");
        prop_assert!(parsed_res[0].origin_task.contains("continued origin"));
        prop_assert_eq!(parsed_res[0].enforcement_owner.as_str(), "wrapped owner");
        prop_assert!(parsed_res[0].revisit_when.contains("wrapped revisit"));

        // Empty section with no bullets returns empty Vec cleanly.
        dir.write("spec/PREFERENCES.md", b"## 1. Empty\n").map_err(TestCaseError::fail)?;
        let empty_res = parse_residual_preferences(&dir.path).map_err(TestCaseError::fail)?;
        prop_assert!(empty_res.is_empty());

        // Residual preference errors: invalid stratum and missing stratum.
        dir.write(
            "spec/PREFERENCES.md",
            b"## 1. S\n- **Bad:** text\n  - `stratum`: INVALID\n",
        )
        .map_err(TestCaseError::fail)?;
        prop_assert!(parse_residual_preferences(&dir.path).is_err());

        dir.write("spec/PREFERENCES.md", b"## 1. S\n- **Missing:** text\n")
            .map_err(TestCaseError::fail)?;
        prop_assert!(parse_residual_preferences(&dir.path).is_err());
    }

    #[test]
    fn check_and_collect_preferences_union_and_run_succeed_on_live_repo_and_fail_closed_on_incomplete(
        stratum_idx in 0usize..4,
    ) {
        let stratum = WorkStratum::members()[stratum_idx];
        let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
        let Some(repo_root) = manifest_dir.parent() else {
            return Err(TestCaseError::fail("missing repo root"));
        };

        prop_assert!(check_preferences_union_provenance(repo_root).is_ok());
        let union = collect_preferences_union(repo_root).map_err(TestCaseError::fail)?;
        let min_expected = WORKSPACE_LINT_DESCRIPTORS.len()
            + CLIPPY_DISALLOWED_METHOD_DESCRIPTORS.len()
            + CARGO_DENY_RULE_DESCRIPTORS.len();
        prop_assert!(union.len() >= min_expected);

        // `run` succeeds with valid stratum filter and fails on invalid args or empty repo.
        let stratum_arg = format!("--stratum={}", stratum_short(stratum));
        let run_ok = run(repo_root, &[stratum_arg]);
        prop_assert!(run_ok.is_ok());
        prop_assert!(run(repo_root, &["--bad".to_owned()]).is_err());

        // Stepwise failure propagation in `check_preferences_union_provenance` and `collect_preferences_union`.
        let tmp = PropTempDir::new("union-err").map_err(TestCaseError::fail)?;
        prop_assert!(run(&tmp.path, &[]).is_err());
        prop_assert!(check_preferences_union_provenance(&tmp.path).is_err());
        prop_assert!(collect_preferences_union(&tmp.path).is_err());

        let real_cargo = fs::read(repo_root.join("Cargo.toml"))
            .map_err(|e| TestCaseError::fail(e.to_string()))?;
        tmp.write("Cargo.toml", &real_cargo).map_err(TestCaseError::fail)?;
        prop_assert!(check_preferences_union_provenance(&tmp.path).is_err());
        prop_assert!(collect_preferences_union(&tmp.path).is_err());

        let real_clippy = fs::read(repo_root.join(".cargo/clippy.toml"))
            .map_err(|e| TestCaseError::fail(e.to_string()))?;
        tmp.write(".cargo/clippy.toml", &real_clippy).map_err(TestCaseError::fail)?;
        prop_assert!(check_preferences_union_provenance(&tmp.path).is_err());
        prop_assert!(collect_preferences_union(&tmp.path).is_err());

        let real_deny = fs::read(repo_root.join(".cargo/deny.toml"))
            .map_err(|e| TestCaseError::fail(e.to_string()))?;
        tmp.write(".cargo/deny.toml", &real_deny).map_err(TestCaseError::fail)?;
        prop_assert!(check_preferences_union_provenance(&tmp.path).is_err());
        prop_assert!(collect_preferences_union(&tmp.path).is_err());

        let real_ast = fs::read(repo_root.join("rules/ast-grep/primitive-obsession.yml"))
            .map_err(|e| TestCaseError::fail(e.to_string()))?;
        tmp.write("rules/ast-grep/primitive-obsession.yml", &real_ast)
            .map_err(TestCaseError::fail)?;
        prop_assert!(check_preferences_union_provenance(&tmp.path).is_err());
        prop_assert!(collect_preferences_union(&tmp.path).is_err());
    }
}
