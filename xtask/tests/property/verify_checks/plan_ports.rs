use std::fmt::Write as _;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use proptest::prelude::*;

use super::{
    PLAN_PORT_HARD_LIMIT, PLAN_PORT_SOFT_LIMIT, PlanPortCounts, check_plan_yaml_port_budget,
    count_plan_yaml_ports, evaluate_plan_port_budget,
};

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
            let path = base.join(format!("symbiote-prop-plan-ports-{label}-{pid}-{id}"));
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

fn build_fan_in_plan(tag: &str, roots: usize) -> String {
    let mut out = String::from("tasks:\n");
    for i in 0..roots {
        let _ = writeln!(out, "- id: T-{tag}-R{i}\n  status: completed");
    }
    let _ = writeln!(out, "- id: T-{tag}-SINK\n  status: pending\n  depends_on:");
    for i in 0..roots {
        let _ = writeln!(out, "  - T-{tag}-R{i}");
    }
    out
}

fn build_fan_out_plan(tag: &str, leaves: usize) -> String {
    let mut out = format!("tasks:\n- id: T-{tag}-BASE\n  status: completed\n");
    for i in 0..leaves {
        let _ = writeln!(
            out,
            "- id: T-{tag}-L{i}\n  status: completed\n  depends_on:\n  - T-{tag}-BASE"
        );
    }
    out
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(4))]

    #[test]
    fn port_budget_classifies_below_soft_warning_and_above_hard_bounds(
        tag in "[A-Z]{2,5}",
        below_offset in 1usize..=8,
        warn_offset in 0usize..=(PLAN_PORT_HARD_LIMIT - PLAN_PORT_SOFT_LIMIT),
        over_offset in 1usize..=4,
    ) {
        let plan_path = Path::new("plan.yaml");
        let below_count = PLAN_PORT_SOFT_LIMIT - below_offset;
        let warn_count = PLAN_PORT_SOFT_LIMIT + warn_offset;
        let over_count = PLAN_PORT_HARD_LIMIT + over_offset;

        // Below soft limit: exact counts and zero warnings.
        let ok_roots_yaml = build_fan_in_plan(&tag, below_count);
        let ok_counts = count_plan_yaml_ports(plan_path, &ok_roots_yaml).map_err(TestCaseError::fail)?;
        prop_assert_eq!(ok_counts, PlanPortCounts { roots: below_count, leaves: 1 });
        let ok_warnings =
            evaluate_plan_port_budget(plan_path, &ok_roots_yaml).map_err(TestCaseError::fail)?;
        prop_assert!(ok_warnings.is_empty());

        // Within soft warning window [48, 64]: succeeds with clear warning naming count & archive.
        let warn_roots_yaml = build_fan_in_plan(&tag, warn_count);
        let root_warnings =
            evaluate_plan_port_budget(plan_path, &warn_roots_yaml).map_err(TestCaseError::fail)?;
        prop_assert_eq!(root_warnings.len(), 1);
        let expected_root = format!("{warn_count} first tasks (roots)");
        prop_assert!(root_warnings[0].contains(&expected_root));
        prop_assert!(root_warnings[0].contains("docs/plan-archive.yaml"));

        let warn_leaves_yaml = build_fan_out_plan(&tag, warn_count);
        let leaf_warnings =
            evaluate_plan_port_budget(plan_path, &warn_leaves_yaml).map_err(TestCaseError::fail)?;
        prop_assert_eq!(leaf_warnings.len(), 1);
        let expected_leaf = format!("{warn_count} end tasks (leaves)");
        prop_assert!(leaf_warnings[0].contains(&expected_leaf));
        prop_assert!(leaf_warnings[0].contains("docs/plan-archive.yaml"));

        // Above hard limit (> 64): fails closed for both roots and leaves.
        let over_roots_yaml = build_fan_in_plan(&tag, over_count);
        let over_roots_err = evaluate_plan_port_budget(plan_path, &over_roots_yaml);
        prop_assert!(over_roots_err.as_ref().is_err_and(|m| m.contains("PlanFork")));

        let over_leaves_yaml = build_fan_out_plan(&tag, over_count);
        let over_leaves_err = evaluate_plan_port_budget(plan_path, &over_leaves_yaml);
        prop_assert!(over_leaves_err.as_ref().is_err_and(|m| m.contains("PlanJoin")));

        // End-to-end check_plan_yaml_port_budget exercises clean pass, warning pass, and hard fail.
        let dir = PropTempDir::new("budget")?;
        dir.write(
            "plan.yaml",
            &format!("tasks:\n- id: T-{tag}-NULL\n  depends_on: ~\n- id: T-{tag}-EMPTY\n  depends_on: []\n"),
        )?;
        prop_assert_eq!(check_plan_yaml_port_budget(&dir.path), Ok(()));

        dir.write("plan.yaml", &warn_leaves_yaml)?;
        prop_assert_eq!(check_plan_yaml_port_budget(&dir.path), Ok(()));

        dir.write("plan.yaml", &over_leaves_yaml)?;
        prop_assert!(check_plan_yaml_port_budget(&dir.path).is_err());
    }

    #[test]
    fn missing_unreadable_and_malformed_plan_manifests_fail_closed(
        tag in "[A-Z]{2,5}",
    ) {
        let missing = PropTempDir::new("missing")?;
        prop_assert!(check_plan_yaml_port_budget(&missing.path).is_err());

        let utf8 = PropTempDir::new("utf8")?;
        utf8.write_bytes("plan.yaml", &[0xff])?;
        prop_assert!(check_plan_yaml_port_budget(&utf8.path).is_err());

        let plan_path = Path::new("plan.yaml");
        let malformed_cases = [
            "tasks: [unclosed".to_owned(),
            String::new(),
            "- top_level_list\n".to_owned(),
            "other: []\n".to_owned(),
            "tasks: 99\n".to_owned(),
            "tasks:\n- scalar_item\n".to_owned(),
            "tasks:\n- status: pending\n".to_owned(),
            "tasks:\n- id: 42\n".to_owned(),
            "tasks:\n- id: '   '\n".to_owned(),
            format!("tasks:\n- id: T-{tag}-DUP\n- id: T-{tag}-DUP\n"),
            format!("tasks:\n- id: T-{tag}-DEP\n  depends_on:\n  - 7\n"),
        ];
        for bad_yaml in malformed_cases {
            let res = evaluate_plan_port_budget(plan_path, &bad_yaml);
            prop_assert!(res.is_err());
        }
    }
}
