use std::fs;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use proptest::prelude::*;

use super::{
    AllowlistProvenanceDescriptor, VerifyCheckDescriptor, check_constraint_provenance,
    check_constraint_provenance_with,
};
use crate::domain::WorkStratum;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

struct PropTempDir {
    path: PathBuf,
}

impl PropTempDir {
    fn new(label: &str) -> Result<Self, TestCaseError> {
        let pid = std::process::id();
        let base = std::env::temp_dir();
        for _ in 0..64 {
            let id = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = base.join(format!("symbiote-prop-prov-{label}-{pid}-{id}"));
            match fs::create_dir(&path) {
                Ok(()) => return Ok(Self { path }),
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                Err(err) => {
                    return Err(TestCaseError::fail(format!(
                        "failed to create temp dir `{}`: {err}",
                        path.display()
                    )));
                }
            }
        }
        Err(TestCaseError::fail("exhausted temp dir attempts"))
    }

    fn write(&self, rel: &str, content: &str) -> Result<(), TestCaseError> {
        self.write_bytes(rel, content.as_bytes())
    }

    fn write_bytes(&self, rel: &str, content: &[u8]) -> Result<(), TestCaseError> {
        let target = self.path.join(rel);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).map_err(|err| TestCaseError::fail(err.to_string()))?;
        }
        fs::write(&target, content).map_err(|err| TestCaseError::fail(err.to_string()))
    }
}

impl Drop for PropTempDir {
    fn drop(&mut self) {
        drop(fs::remove_dir_all(&self.path));
    }
}

const SAMPLE_VERIFY: &[VerifyCheckDescriptor] = &[
    VerifyCheckDescriptor {
        name: "check_alpha",
        stratum: WorkStratum::L2ContractsAndDataModels,
        rule: "Enforce alpha invariant.",
        distinction: "Prevents alpha violations.",
        origin_task: "T-EXAMPLE-1",
        enforcement_owner: "xtask verify (active)",
        revisit_when: "compiler enforces alpha",
    },
    VerifyCheckDescriptor {
        name: "check_beta",
        stratum: WorkStratum::L3ArchitectureAndBoundaries,
        rule: "Enforce beta invariant.",
        distinction: "Prevents beta violations.",
        origin_task: "T-EXAMPLE-2",
        enforcement_owner: "xtask verify (active)",
        revisit_when: "compiler enforces beta",
    },
];

const SAMPLE_TOP: &[VerifyCheckDescriptor] = &[VerifyCheckDescriptor {
    name: "check_top",
    stratum: WorkStratum::L3ArchitectureAndBoundaries,
    rule: "Enforce top invariant.",
    distinction: "Prevents top violations.",
    origin_task: "T-EXAMPLE-0",
    enforcement_owner: "xtask verify (active)",
    revisit_when: "compiler enforces top",
}];

const SAMPLE_ALLOWLIST: &[AllowlistProvenanceDescriptor] = &[AllowlistProvenanceDescriptor {
    name: "DEMO_ALLOWLIST",
    source_file: "xtask/src/verify_checks.rs",
    origin_task: "T-EXAMPLE-1",
    enforcement_owner: "xtask verify (active)",
    revisit_when: "demo debt reaches zero",
}];

const SAMPLE_PRIMITIVE: &[AllowlistProvenanceDescriptor] = &[AllowlistProvenanceDescriptor {
    name: "demo-exemption",
    source_file: "rules/ast-grep/primitive-obsession.yml",
    origin_task: "T-EXAMPLE-1",
    enforcement_owner: "cargo xtask primitive-audit (active)",
    revisit_when: "wire DTOs move to generated types",
}];

fn write_valid_fixture(dir: &PropTempDir) -> Result<(), TestCaseError> {
    dir.write(
        "plan.yaml",
        concat!(
            "tasks:\n",
            "  - id: T-EXAMPLE-1\n",
            "    status: completed\n",
            "  - id: T-EXAMPLE-2\n",
            "    status: pending\n",
        ),
    )?;
    dir.write(
        "spec/PREFERENCES.md",
        concat!(
            "# Preferences\n\n",
            "Intro paragraph.\n\n",
            "## 1. Rules\n\n",
            "- **Active rule:** Keep invariants tight.\n",
            "    - `origin_task`: `T-EXAMPLE-1`.\n",
            "    - `enforcement_owner`: `xtask verify` (`check_alpha`, `check_top`) (`active`).\n",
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
            "    (noop)(repo_root);\n",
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
    dir.write("xtask/src/README.md", "ignored non-rs\n")?;
    dir.write("rules/ast-grep/primitive-obsession.yml", "id: demo\n")?;
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(4))]

    #[test]
    fn preferences_provenance_accepts_rich_markdown_and_rejects_omissions(
        rule_title in "[A-Za-z][A-Za-z0-9 ]{2,14}",
        bullet in prop_oneof![Just("-"), Just("*")],
    ) {
        let dir = PropTempDir::new("prefs")?;
        write_valid_fixture(&dir)?;

        let rich_md = format!(
            concat!(
                "# Preferences\n\n",
                "```text\n",
                "## Fake heading inside intro fence\n",
                "```\n\n",
                "## 1. Rules\n\n",
                "{bullet} Plain unbold {title} mentioning unplanned, planned-work, xcheck_alpha\n",
                "\t- tab-indented note without colon\n",
                "    - plain note without colon\n",
                "    - unknown_key: ignored prose\n",
                "    * `origin_task`:\n",
                "      `T-EXAMPLE-1`\n",
                "    - `enforcement_owner`: `xtask verify` (`active`, `unplanned`, `planned-work`, `xcheck_alpha`, `check_alpha-x`)\n",
                "      continued owner line\n",
                "    - `Revisit when:` compiler enforces it\n",
                "    same-indent prose resets active key\n",
                "    ```text\n",
                "    planned (T-EXAMPLE-1) inside fence is ignored\n",
                "    ```\n",
                "    1. ordered sub-item resets active key\n",
                "    trailing prose at indent 4\n",
                "- **Bold `{title}`:** planned (`T-EXAMPLE-2`) and trailing planned\n",
                "    - **origin_task**: `T-EXAMPLE-1`\n",
                "    - enforcement_owner: planned (T-EXAMPLE-2) active check_alpha\n",
                "    - `Revisit when:` later\n",
            ),
            bullet = bullet,
            title = rule_title,
        );
        dir.write("spec/PREFERENCES.md", &rich_md)?;
        let ok_res = check_constraint_provenance_with(
            &dir.path,
            SAMPLE_VERIFY,
            SAMPLE_TOP,
            SAMPLE_ALLOWLIST,
            SAMPLE_PRIMITIVE,
        );
        prop_assert_eq!(ok_res, Ok(()));

        for (bad_prefs, expected_fragment) in [
            ("# Preferences\n\nNo rules yet.\n", "no preference rule entries"),
            (
                "## 1. Rules\n\n- **Rule:** Body.\n    - `enforcement_owner`: `xtask verify` (`active`).\n    - `Revisit when:` later.\n",
                "missing `origin_task`",
            ),
            (
                "## 1. Rules\n\n- **Rule:** Body.\n    - `origin_task`: TBD\n    - `enforcement_owner`: `xtask verify` (`active`).\n    - `Revisit when:` later.\n",
                "empty or placeholder `origin_task`",
            ),
            (
                "## 1. Rules\n\n- **Rule:** Body.\n    - `origin_task`: `T-1`.\n    - `Revisit when:` later.\n",
                "missing `enforcement_owner`",
            ),
            (
                "## 1. Rules\n\n- **Rule:** Body.\n    - `origin_task`: `T-1`.\n    - `enforcement_owner`: `xtask verify` (`inactive`).\n    - `Revisit when:` later.\n",
                "explicit `active` or `planned (<TASK-ID>)` status",
            ),
            (
                "## 1. Rules\n\n- **Rule:** Body.\n    - `origin_task`: `T-1`.\n    - `enforcement_owner`: `clippy` (`planned ()`).\n    - `Revisit when:` later.\n",
                "without a non-empty `(<TASK-ID>)`",
            ),
            (
                "## 1. Rules\n\n- **Rule:** Body.\n    - `origin_task`: `T-1`.\n    - `enforcement_owner`: `clippy` (`planned`).\n    - `Revisit when:` later.\n",
                "without a non-empty `(<TASK-ID>)`",
            ),
            (
                "## 1. Rules\n\n- **Rule:** Body.\n    - `origin_task`: `T-1`.\n    - `enforcement_owner`: `xtask verify` (`active`).\n",
                "missing `Revisit when:`",
            ),
            (
                "## 1. Rules\n\n- **Rule:** Body.\n    - `origin_task`: `T-1`.\n    - `enforcement_owner`: `xtask verify` (`active`).\n    - `Revisit when:`   \n",
                "empty or placeholder `Revisit when:`",
            ),
            (
                "## 1. Rules\n\n- **Rule:** Body.\n    - `origin_task`: `T-1`.\n    - `origin_task`: `T-2`.\n    - `enforcement_owner`: `xtask verify` (`active`).\n    - `Revisit when:` later.\n",
                "duplicate `origin_task`",
            ),
            (
                "## 1. Rules\n\n- **Rule:** Body.\n    - `origin_task`: `T-EXAMPLE-1`.\n    - `enforcement_owner`: `xtask verify` (`planned (T-EXAMPLE-1)`).\n    - `Revisit when:` later.\n",
                "has `status: completed` in `plan.yaml`",
            ),
            (
                "## 1. Rules\n\n- **Rule:** Body.\n    - `origin_task`: `T-MISSING`.\n    - `enforcement_owner`: `xtask verify` (`planned (T-MISSING)`).\n    - `Revisit when:` later.\n",
                "does not exist in `plan.yaml`",
            ),
            (
                "## 1. Rules\n\n- **Rule — planned (`T-EXAMPLE-1`):** Body.\n    - `origin_task`: `T-EXAMPLE-1`.\n    - `enforcement_owner`: `xtask verify` (`active`).\n    - `Revisit when:` later.\n",
                "has `status: completed` in `plan.yaml`",
            ),
            (
                "## 1. Rules\n\n- **Rule:** Body.\n    - `origin_task`: `T-EXAMPLE-1`.\n    - `enforcement_owner`: `xtask verify` (`check_does_not_exist`) (`active`).\n    - `Revisit when:` later.\n",
                "unknown verify check `check_does_not_exist`",
            ),
        ] {
            dir.write("spec/PREFERENCES.md", bad_prefs)?;
            let res = check_constraint_provenance_with(
                &dir.path,
                SAMPLE_VERIFY,
                SAMPLE_TOP,
                SAMPLE_ALLOWLIST,
                SAMPLE_PRIMITIVE,
            );
            let matched = res.as_ref().is_err_and(|m| m.contains(expected_fragment));
            prop_assert!(matched);
        }
    }

    #[test]
    fn verify_and_allowlist_descriptor_parity_enforces_exact_one_to_one_mapping(
        split_tree in any::<bool>(),
    ) {
        let dir = PropTempDir::new("descs")?;
        write_valid_fixture(&dir)?;

        // Verify check descriptors: missing, stale, duplicate, and each empty field fail.
        let mut stale_verify = SAMPLE_VERIFY.to_vec();
        stale_verify.push(VerifyCheckDescriptor {
            name: "check_ghost",
            stratum: WorkStratum::L4Governance,
            rule: "Ghost.",
            distinction: "None.",
            origin_task: "T-GHOST",
            enforcement_owner: "xtask verify (active)",
            revisit_when: "never",
        });
        let dup_verify = [SAMPLE_VERIFY[0], SAMPLE_VERIFY[0]];
        let empty_name = [
            SAMPLE_VERIFY[0],
            SAMPLE_VERIFY[1],
            VerifyCheckDescriptor { name: "  ", ..SAMPLE_VERIFY[0] },
        ];
        let empty_rule = [VerifyCheckDescriptor { rule: " ", ..SAMPLE_VERIFY[0] }, SAMPLE_VERIFY[1]];
        let empty_dist = [
            VerifyCheckDescriptor { distinction: " ", ..SAMPLE_VERIFY[0] },
            SAMPLE_VERIFY[1],
        ];
        let empty_origin = [
            VerifyCheckDescriptor { origin_task: " ", ..SAMPLE_VERIFY[0] },
            SAMPLE_VERIFY[1],
        ];
        let empty_owner = [
            VerifyCheckDescriptor { enforcement_owner: " ", ..SAMPLE_VERIFY[0] },
            SAMPLE_VERIFY[1],
        ];
        let empty_revisit = [
            VerifyCheckDescriptor { revisit_when: " ", ..SAMPLE_VERIFY[0] },
            SAMPLE_VERIFY[1],
        ];

        for bad_verify in [
            &SAMPLE_VERIFY[..1],
            stale_verify.as_slice(),
            &dup_verify,
            &empty_name,
            &empty_rule,
            &empty_dist,
            &empty_origin,
            &empty_owner,
            &empty_revisit,
        ] {
            let res = check_constraint_provenance_with(
                &dir.path,
                bad_verify,
                SAMPLE_TOP,
                SAMPLE_ALLOWLIST,
                SAMPLE_PRIMITIVE,
            );
            prop_assert!(res.is_err());
        }

        // Top-level stale descriptor fails.
        let bad_top = [
            SAMPLE_TOP[0],
            VerifyCheckDescriptor { name: "check_unused_top", ..SAMPLE_TOP[0] },
        ];
        let top_res = check_constraint_provenance_with(
            &dir.path,
            SAMPLE_VERIFY,
            &bad_top,
            SAMPLE_ALLOWLIST,
            SAMPLE_PRIMITIVE,
        );
        prop_assert!(top_res.is_err());

        // Allowlist descriptors: missing, stale, duplicate, empty fields, missing file, empty primitive.
        let mut stale_allow = SAMPLE_ALLOWLIST.to_vec();
        stale_allow.push(AllowlistProvenanceDescriptor {
            name: "GHOST_ALLOWLIST",
            ..SAMPLE_ALLOWLIST[0]
        });
        let dup_allow = [SAMPLE_ALLOWLIST[0], SAMPLE_ALLOWLIST[0]];
        let empty_a_name = [AllowlistProvenanceDescriptor { name: " ", ..SAMPLE_ALLOWLIST[0] }];
        let empty_a_src =
            [AllowlistProvenanceDescriptor { source_file: " ", ..SAMPLE_ALLOWLIST[0] }];
        let empty_a_orig =
            [AllowlistProvenanceDescriptor { origin_task: " ", ..SAMPLE_ALLOWLIST[0] }];
        let empty_a_owner =
            [AllowlistProvenanceDescriptor { enforcement_owner: " ", ..SAMPLE_ALLOWLIST[0] }];
        let empty_a_rev =
            [AllowlistProvenanceDescriptor { revisit_when: " ", ..SAMPLE_ALLOWLIST[0] }];
        let missing_a_src = [AllowlistProvenanceDescriptor {
            source_file: "xtask/src/does_not_exist.rs",
            ..SAMPLE_ALLOWLIST[0]
        }];
        let completed_revisit = [AllowlistProvenanceDescriptor {
            revisit_when: "after T-EXAMPLE-1 finishes",
            ..SAMPLE_ALLOWLIST[0]
        }];

        // Pending task ID and non-boundary tokens in `revisit_when` pass cleanly.
        let pending_revisit = [AllowlistProvenanceDescriptor {
            revisit_when: "after T-EXAMPLE-2 finishes (ignoring X-T-EXAMPLE-1 and T-EXAMPLE-1_X)",
            ..SAMPLE_ALLOWLIST[0]
        }];
        let ok_pending = check_constraint_provenance_with(
            &dir.path,
            SAMPLE_VERIFY,
            SAMPLE_TOP,
            &pending_revisit,
            SAMPLE_PRIMITIVE,
        );
        prop_assert_eq!(ok_pending, Ok(()));

        for bad_allow in [
            &[][..],
            stale_allow.as_slice(),
            &dup_allow,
            &empty_a_name,
            &empty_a_src,
            &empty_a_orig,
            &empty_a_owner,
            &empty_a_rev,
            &missing_a_src,
            &completed_revisit,
        ] {
            let res = check_constraint_provenance_with(
                &dir.path,
                SAMPLE_VERIFY,
                SAMPLE_TOP,
                bad_allow,
                SAMPLE_PRIMITIVE,
            );
            prop_assert!(res.is_err());
        }

        let empty_prim = check_constraint_provenance_with(
            &dir.path,
            SAMPLE_VERIFY,
            SAMPLE_TOP,
            SAMPLE_ALLOWLIST,
            &[],
        );
        prop_assert!(empty_prim.is_err());

        let missing_prim_file = [AllowlistProvenanceDescriptor {
            source_file: "rules/ast-grep/does-not-exist.yml",
            ..SAMPLE_PRIMITIVE[0]
        }];
        let bad_prim_res = check_constraint_provenance_with(
            &dir.path,
            SAMPLE_VERIFY,
            SAMPLE_TOP,
            SAMPLE_ALLOWLIST,
            &missing_prim_file,
        );
        prop_assert!(bad_prim_res.is_err());

        // Split directory tree (`xtask/src/verify_checks/mod.rs`) parity & wrong source_file rejection.
        if split_tree {
            let split = PropTempDir::new("split")?;
            split.write("plan.yaml", "tasks:\n  - id: T-EXAMPLE-1\n    status: completed\n")?;
            split.write(
                "spec/PREFERENCES.md",
                concat!(
                    "## 1. Rules\n\n",
                    "- **Rule:** Body.\n",
                    "    - `origin_task`: `T-EXAMPLE-1`.\n",
                    "    - `enforcement_owner`: `xtask verify` (`active`).\n",
                    "    - `Revisit when:` later.\n",
                ),
            )?;
            split.write(
                "xtask/src/verify_checks/mod.rs",
                "pub(crate) fn run_all(r: &std::path::Path) -> Result<(), String> { check_alpha(r)?; check_beta(r)?; Ok(()) }\n",
            )?;
            split.write(
                "xtask/src/verify_checks/sub.rs",
                "const CONTEXT_SENSITIVE_SYNONYMS: &[&str] = &[];\n",
            )?;
            split.write(
                "xtask/src/main.rs",
                "fn run_verify(r: &std::path::Path) -> Result<(), String> { check_top(r)?; Ok(()) }\n",
            )?;
            split.write("rules/ast-grep/primitive-obsession.yml", "id: demo\n")?;
            let valid_split_allow = [AllowlistProvenanceDescriptor {
                name: "CONTEXT_SENSITIVE_SYNONYMS",
                source_file: "xtask/src/verify_checks/sub.rs",
                origin_task: "T-EXAMPLE-1",
                enforcement_owner: "xtask verify (active)",
                revisit_when: "later",
            }];
            let ok_split = check_constraint_provenance_with(
                &split.path,
                SAMPLE_VERIFY,
                SAMPLE_TOP,
                &valid_split_allow,
                SAMPLE_PRIMITIVE,
            );
            prop_assert_eq!(ok_split, Ok(()));

            let wrong_src_allow = [AllowlistProvenanceDescriptor {
                source_file: "xtask/src/verify_checks/mod.rs",
                ..valid_split_allow[0]
            }];
            let wrong_res = check_constraint_provenance_with(
                &split.path,
                SAMPLE_VERIFY,
                SAMPLE_TOP,
                &wrong_src_allow,
                SAMPLE_PRIMITIVE,
            );
            prop_assert!(wrong_res.is_err());
        }
    }

    #[test]
    fn malformed_plan_missing_files_and_syntax_errors_fail_closed(
        plan_err_idx in 0usize..5,
    ) {
        // Real repository end-to-end check passes.
        let repo_root = crate::resolve_repo_root().map_err(TestCaseError::fail)?;
        let real_res = check_constraint_provenance(&repo_root);
        prop_assert_eq!(real_res, Ok(()));

        // Missing / non-UTF-8 / malformed plan.yaml fail closed.
        let plan_dir = PropTempDir::new("plan-err")?;
        let missing_plan = check_constraint_provenance_with(
            &plan_dir.path,
            SAMPLE_VERIFY,
            SAMPLE_TOP,
            SAMPLE_ALLOWLIST,
            SAMPLE_PRIMITIVE,
        );
        prop_assert!(missing_plan.is_err());

        plan_dir.write_bytes("plan.yaml", &[0xff])?;
        let bad_utf8_plan = check_constraint_provenance_with(
            &plan_dir.path,
            SAMPLE_VERIFY,
            SAMPLE_TOP,
            SAMPLE_ALLOWLIST,
            SAMPLE_PRIMITIVE,
        );
        prop_assert!(bad_utf8_plan.is_err());

        let bad_plans = [
            "tasks: [unclosed",
            "- top_list\n",
            "other: []\n",
            "tasks:\n- not_a_map\n",
            "tasks:\n- status: pending\n",
        ];
        for offset in 0..bad_plans.len() {
            let idx = (plan_err_idx + offset) % bad_plans.len();
            plan_dir.write("plan.yaml", bad_plans[idx])?;
            let res = check_constraint_provenance_with(
                &plan_dir.path,
                SAMPLE_VERIFY,
                SAMPLE_TOP,
                SAMPLE_ALLOWLIST,
                SAMPLE_PRIMITIVE,
            );
            prop_assert!(res.is_err());
        }

        // Source file errors: missing PREFERENCES.md, empty/missing/broken/non-UTF-8 verify_checks/main/extra.
        let dir = PropTempDir::new("src-err")?;
        write_valid_fixture(&dir)?;
        fs::remove_file(dir.path.join("spec/PREFERENCES.md"))
            .map_err(|err| TestCaseError::fail(err.to_string()))?;
        let no_prefs = check_constraint_provenance_with(
            &dir.path,
            SAMPLE_VERIFY,
            SAMPLE_TOP,
            SAMPLE_ALLOWLIST,
            SAMPLE_PRIMITIVE,
        );
        prop_assert!(no_prefs.is_err());

        write_valid_fixture(&dir)?;
        for bad_vc in ["pub fn run_all() {}\n", "pub fn other() {}\n", "fn broken(\n"] {
            dir.write("xtask/src/verify_checks.rs", bad_vc)?;
            let res = check_constraint_provenance_with(
                &dir.path,
                SAMPLE_VERIFY,
                SAMPLE_TOP,
                SAMPLE_ALLOWLIST,
                SAMPLE_PRIMITIVE,
            );
            prop_assert!(res.is_err());
        }
        dir.write_bytes("xtask/src/verify_checks.rs", &[0xff])?;
        let bad_vc_bytes = check_constraint_provenance_with(
            &dir.path,
            SAMPLE_VERIFY,
            SAMPLE_TOP,
            SAMPLE_ALLOWLIST,
            SAMPLE_PRIMITIVE,
        );
        prop_assert!(bad_vc_bytes.is_err());

        write_valid_fixture(&dir)?;
        dir.write("xtask/src/main.rs", "fn broken(\n")?;
        let bad_main_syn = check_constraint_provenance_with(
            &dir.path,
            SAMPLE_VERIFY,
            SAMPLE_TOP,
            SAMPLE_ALLOWLIST,
            SAMPLE_PRIMITIVE,
        );
        prop_assert!(bad_main_syn.is_err());
        dir.write_bytes("xtask/src/main.rs", &[0xff])?;
        let bad_main_bytes = check_constraint_provenance_with(
            &dir.path,
            SAMPLE_VERIFY,
            SAMPLE_TOP,
            SAMPLE_ALLOWLIST,
            SAMPLE_PRIMITIVE,
        );
        prop_assert!(bad_main_bytes.is_err());

        write_valid_fixture(&dir)?;
        dir.write("xtask/src/extra.rs", "fn broken(\n")?;
        let bad_extra_syn = check_constraint_provenance_with(
            &dir.path,
            SAMPLE_VERIFY,
            SAMPLE_TOP,
            SAMPLE_ALLOWLIST,
            SAMPLE_PRIMITIVE,
        );
        prop_assert!(bad_extra_syn.is_err());
        dir.write_bytes("xtask/src/extra.rs", &[0xff])?;
        let bad_extra_bytes = check_constraint_provenance_with(
            &dir.path,
            SAMPLE_VERIFY,
            SAMPLE_TOP,
            SAMPLE_ALLOWLIST,
            SAMPLE_PRIMITIVE,
        );
        prop_assert!(bad_extra_bytes.is_err());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;

            let locked = PropTempDir::new("locked")?;
            write_valid_fixture(&locked)?;
            let sub = locked.path.join("xtask/src/locked");
            fs::create_dir_all(&sub).map_err(|err| TestCaseError::fail(err.to_string()))?;
            fs::set_permissions(&sub, fs::Permissions::from_mode(0o000))
                .map_err(|err| TestCaseError::fail(err.to_string()))?;
            let res = check_constraint_provenance_with(
                &locked.path,
                SAMPLE_VERIFY,
                SAMPLE_TOP,
                SAMPLE_ALLOWLIST,
                SAMPLE_PRIMITIVE,
            );
            fs::set_permissions(&sub, fs::Permissions::from_mode(0o755))
                .map_err(|err| TestCaseError::fail(err.to_string()))?;
            prop_assert!(res.is_err());
        }
    }
}
