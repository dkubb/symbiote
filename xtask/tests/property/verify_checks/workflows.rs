use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use proptest::prelude::*;

use super::{
    ActionsLockfile, LockedDependency, check_github_workflows_pinned,
    find_workflow_pinning_violation, inspect_workflow_yaml, is_40_char_hex_sha,
    is_explicit_version_tag, is_floating_git_ref, is_valid_lockfile_commit, parse_actions_lockfile,
    parse_external_uses_pin, verify_lockfile_parity,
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
            let path = base.join(format!("symbiote-prop-wf-{label}-{pid}-{id}"));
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
    fn parse_external_uses_pin_normalizes_valid_pins_and_rejects_floating_or_malformed(
        owner in "[A-Za-z][a-z0-9]{1,8}",
        repo in "[A-Za-z][a-z0-9-]{1,8}",
        major in 0u16..20,
        minor in 0u16..20,
        patch in 0u16..20,
        hex_sha in "[0-9a-fA-F]{40}",
        floating in prop_oneof![
            Just("main"),
            Just("master"),
            Just("latest"),
            Just("v1/latest"),
            Just("ubuntu-latest"),
        ],
    ) {
        let tag = format!("v{major}.{minor}.{patch}");
        let tag_uses = format!("{owner}/{repo}/sub@{tag}");
        let expected_nwo = format!("{}/{}", owner.to_ascii_lowercase(), repo.to_ascii_lowercase());
        prop_assert_eq!(
            parse_external_uses_pin(1, &tag_uses),
            Ok(Some(format!("{expected_nwo}@{tag}")))
        );
        prop_assert!(is_explicit_version_tag(&tag));

        let sha_uses = format!("{owner}/{repo}@{hex_sha}");
        prop_assert_eq!(
            parse_external_uses_pin(2, &sha_uses),
            Ok(Some(format!("{expected_nwo}@{}", hex_sha.to_ascii_lowercase())))
        );
        prop_assert!(is_40_char_hex_sha(&hex_sha));

        let commit = format!("sha1-{}", hex_sha.to_ascii_lowercase());
        prop_assert!(is_valid_lockfile_commit(&commit));
        prop_assert!(!is_valid_lockfile_commit("sha1-short"));

        // Local and docker refs return Ok(None).
        prop_assert_eq!(parse_external_uses_pin(3, "./local/action"), Ok(None));
        prop_assert_eq!(parse_external_uses_pin(3, "$/internal/action"), Ok(None));
        prop_assert_eq!(parse_external_uses_pin(3, "docker://alpine:3.20"), Ok(None));

        // Floating refs and malformed values fail closed.
        prop_assert!(is_floating_git_ref(floating));
        let float_uses = format!("{owner}/{repo}@{floating}");
        prop_assert!(parse_external_uses_pin(4, &float_uses).is_err());

        for bad in [
            "",
            "actions/checkout@${{ env.REF }}",
            "actions/checkout",
            "actions/checkout@",
            "actions/checkout@v1 bad",
            "bad-only@v1",
            "actions/checkout@feature-branch",
        ] {
            let res = parse_external_uses_pin(5, bad);
            prop_assert!(res.is_err());
        }
    }

    #[test]
    fn workflow_yaml_inspector_enforces_pinning_latest_tags_anchors_and_exempt_paths(
        ver in 1u8..10,
    ) {
        let valid_wf = format!(
            concat!(
                "---\n",
                "name: CI-latest\n",
                "defaults:\n",
                "  runner: &r ubuntu-24.04\n",
                "jobs:\n",
                "  build:\n",
                "    name: build-latest\n",
                "    runs-on: *r\n",
                "    steps:\n",
                "      - name: step-latest\n",
                "        run: echo ubuntu-latest\n",
                "      - uses: actions/checkout@v{ver}\n",
                "      - uses: ./local-action\n",
                "---\n",
                "runs:\n",
                "  using: composite\n",
                "  steps:\n",
                "    - name: comp-latest\n",
                "      run: echo node:latest\n",
            ),
            ver = ver,
        );
        let parsed = inspect_workflow_yaml(&valid_wf);
        prop_assert!(parsed.is_ok());
        if let Ok(pins) = parsed {
            let expected: BTreeSet<String> =
                [format!("actions/checkout@v{ver}")].into_iter().collect();
            prop_assert_eq!(pins, expected);
        }
        prop_assert_eq!(find_workflow_pinning_violation(&valid_wf), None);

        // Non-exempt -latest/:latest, alias to -latest, bad uses, invalid YAML, violation-before-invalid-YAML,
        // non-exempt nested shapes matching is_exempt_display_or_run_path arm lengths, and non-scalar alias.
        let non_scalar_alias = concat!(
            "base: &m\n",
            "  k: v\n",
            "other: *m\n",
            "top:\n",
            "  nested:\n",
            "    name: ok\n",
            "alt:\n",
            "  steps:\n",
            "    - name: ok\n",
            "runs:\n",
            "  other:\n",
            "    - name: ok\n",
            "extra:\n",
            "  sub:\n",
            "    steps:\n",
            "      - name: ok\n",
            "jobs:\n",
            "  build:\n",
            "    other:\n",
            "      - name: ok\n",
        );
        prop_assert!(inspect_workflow_yaml(non_scalar_alias).is_ok());

        let seq_under_jobs = concat!(
            "jobs:\n",
            "  - name: ok\n",
            "  - sub:\n",
            "      - name: ok\n",
        );
        prop_assert!(inspect_workflow_yaml(seq_under_jobs).is_ok());

        for bad_wf in [
            "jobs:\n  ci:\n    runs-on: ubuntu-latest\n",
            "jobs:\n  ci:\n    container: alpine:latest\n",
            "defaults:\n  r: &bad ubuntu-latest\njobs:\n  ci:\n    runs-on: *bad\n",
            "jobs:\n  ci:\n    steps:\n      - uses: actions/checkout@main\n",
            "jobs:\n  ci:\n    steps:\n      - uses: actions/checkout@main\n  [unclosed\n",
            "jobs:\n  [unclosed\n",
        ] {
            let violation = find_workflow_pinning_violation(bad_wf);
            prop_assert!(violation.is_some());
        }
    }

    #[test]
    fn actions_lockfile_parser_and_parity_verifier_reject_every_malformed_or_drifted_shape(
        hex_a in "[0-9a-f]{40}",
        hex_b in "[0-9a-f]{40}",
        ver in 1u8..9,
    ) {
        let path = Path::new(".github/workflows/actions.lock");
        let pin_a = format!("actions/checkout@v{ver}");
        let pin_b = format!("actions/sub@v{ver}");

        let valid_yaml = format!(
            concat!(
                "version: \"1\"\n",
                "workflows:\n",
                "  .github/workflows/ci.yml:\n",
                "    - {pin_a}\n",
                "  .github/workflows/ci2.yml:\n",
                "    - {pin_a}\n",
                "dependencies:\n",
                "  {pin_a}:\n",
                "    ref: v{ver}\n",
                "    commit: sha1-{hex_a}\n",
                "    owner_id: 10\n",
                "    repo_id: 20\n",
                "    hostname: github.com\n",
                "    uses:\n",
                "      - {pin_b}\n",
                "  {pin_b}:\n",
                "    ref: v{ver}\n",
                "    commit: sha1-{hex_b}\n",
                "    owner_id: 10\n",
                "    repo_id: 21\n",
                "    uses:\n",
                "      - {pin_a}\n",
            ),
            pin_a = pin_a,
            pin_b = pin_b,
            ver = ver,
            hex_a = hex_a,
            hex_b = hex_b,
        );
        let parsed = parse_actions_lockfile(path, &valid_yaml);
        prop_assert!(parsed.is_ok());

        // Minimal valid lockfile without optional `workflows`/`dependencies` sections.
        let minimal = parse_actions_lockfile(path, "version: \"1\"\n");
        prop_assert!(minimal.is_ok());

        // Malformed lockfile variants.
        let bad_lockfiles = [
            "invalid: [yaml\n".to_owned(),
            "---\nversion: \"1\"\n---\nversion: \"1\"\n".to_owned(),
            "- not-a-map\n".to_owned(),
            "workflows: {}\n".to_owned(),
            "version: 1\n".to_owned(),
            "version: \"\"\n".to_owned(),
            "version: \"1\"\nworkflows: []\n".to_owned(),
            "version: \"1\"\nworkflows:\n  123: []\n".to_owned(),
            "version: \"1\"\nworkflows:\n  \"\": []\n".to_owned(),
            "version: \"1\"\nworkflows:\n  /abs.yml: []\n".to_owned(),
            "version: \"1\"\nworkflows:\n  ../esc.yml: []\n".to_owned(),
            "version: \"1\"\nworkflows:\n  ci.yml: not-seq\n".to_owned(),
            "version: \"1\"\nworkflows:\n  ci.yml:\n    - 123\n".to_owned(),
            "version: \"1\"\nworkflows:\n  ci.yml:\n    - no-at-sign\n".to_owned(),
            "version: \"1\"\nworkflows:\n  ci.yml:\n    - a/b/c@v1\n".to_owned(),
            "version: \"1\"\nworkflows:\n  ci.yml:\n    - Upper/Repo@v1\n".to_owned(),
            "version: \"1\"\ndependencies: []\n".to_owned(),
            "version: \"1\"\ndependencies:\n  123: {}\n".to_owned(),
            "version: \"1\"\ndependencies:\n  badpin: {}\n".to_owned(),
            "version: \"1\"\ndependencies:\n  a/b@v1: not-map\n".to_owned(),
            format!("version: \"1\"\ndependencies:\n  {pin_a}:\n    commit: sha1-{hex_a}\n    owner_id: 1\n    repo_id: 1\n"),
            format!("version: \"1\"\ndependencies:\n  {pin_a}:\n    ref: v99\n    commit: sha1-{hex_a}\n    owner_id: 1\n    repo_id: 1\n"),
            format!("version: \"1\"\ndependencies:\n  {pin_a}:\n    ref: v{ver}\n    owner_id: 1\n    repo_id: 1\n"),
            format!("version: \"1\"\ndependencies:\n  {pin_a}:\n    ref: v{ver}\n    commit: bad\n    owner_id: 1\n    repo_id: 1\n"),
            format!("version: \"1\"\ndependencies:\n  {pin_a}:\n    ref: v{ver}\n    commit: sha1-{hex_a}\n    owner_id: 0\n    repo_id: 1\n"),
            format!("version: \"1\"\ndependencies:\n  {pin_a}:\n    ref: v{ver}\n    commit: sha1-{hex_a}\n    owner_id: 1\n    repo_id: 0\n"),
            format!("version: \"1\"\ndependencies:\n  {pin_a}:\n    ref: v{ver}\n    commit: sha1-{hex_a}\n    owner_id: 1\n    repo_id: 1\n    hostname: \"\"\n"),
            format!("version: \"1\"\ndependencies:\n  {pin_a}:\n    ref: v{ver}\n    commit: sha1-{hex_a}\n    owner_id: 1\n    repo_id: 1\n    uses: bad\n"),
            format!("version: \"1\"\ndependencies:\n  {pin_a}:\n    ref: v{ver}\n    commit: sha1-{hex_a}\n    owner_id: 1\n    repo_id: 1\n    uses:\n      - 123\n"),
            format!("version: \"1\"\ndependencies:\n  {pin_a}:\n    ref: v{ver}\n    commit: sha1-{hex_a}\n    owner_id: 1\n    repo_id: 1\n    uses:\n      - badpin\n"),
        ];
        for bad in &bad_lockfiles {
            let res = parse_actions_lockfile(path, bad);
            prop_assert!(res.is_err());
        }

        // Parity checks: valid cycle/diamond, workflow with 0 pins omitted, missing wf,
        // unlocked pin, missing dep, stale pin, stale wf, missing transitive dep, orphaned dep.
        if let Ok(lockfile) = parsed {
            let mut discovered = BTreeMap::new();
            discovered.insert(
                ".github/workflows/ci.yml".to_owned(),
                [pin_a.clone()].into_iter().collect::<BTreeSet<_>>(),
            );
            discovered.insert(
                ".github/workflows/ci2.yml".to_owned(),
                [pin_a.clone()].into_iter().collect::<BTreeSet<_>>(),
            );
            discovered.insert(".github/workflows/empty.yaml".to_owned(), BTreeSet::new());
            prop_assert!(verify_lockfile_parity(path, &discovered, &lockfile).is_ok());

            // Missing workflow in lockfile.
            let mut extra_wf = discovered.clone();
            extra_wf.insert(
                ".github/workflows/new.yml".to_owned(),
                [pin_a.clone()].into_iter().collect(),
            );
            prop_assert!(verify_lockfile_parity(path, &extra_wf, &lockfile).is_err());

            // Unlocked action in existing workflow.
            let mut unlocked = discovered.clone();
            if let Some(set) = unlocked.get_mut(".github/workflows/ci.yml") {
                set.insert("actions/other@v1".to_owned());
            }
            prop_assert!(verify_lockfile_parity(path, &unlocked, &lockfile).is_err());

            // Missing dependency entry for locked workflow pin.
            let missing_dep_lock = ActionsLockfile {
                workflows: lockfile.workflows.clone(),
                dependencies: BTreeMap::new(),
            };
            prop_assert!(verify_lockfile_parity(path, &discovered, &missing_dep_lock).is_err());

            let clone_deps = |src: &BTreeMap<String, LockedDependency>| -> BTreeMap<String, LockedDependency> {
                src.iter()
                    .map(|(k, v)| (k.clone(), LockedDependency { uses: v.uses.clone() }))
                    .collect()
            };

            // Stale pin in workflow lockfile entry.
            let mut stale_wf_map = lockfile.workflows.clone();
            if let Some(set) = stale_wf_map.get_mut(".github/workflows/ci.yml") {
                set.insert(pin_b.clone());
            }
            let stale_pin_lock = ActionsLockfile {
                workflows: stale_wf_map,
                dependencies: clone_deps(&lockfile.dependencies),
            };
            prop_assert!(verify_lockfile_parity(path, &discovered, &stale_pin_lock).is_err());

            // Stale workflow in lockfile absent from disk.
            let mut ghost_wf_map = lockfile.workflows.clone();
            ghost_wf_map.insert(".github/workflows/deleted.yml".to_owned(), BTreeSet::new());
            let stale_wf_lock = ActionsLockfile {
                workflows: ghost_wf_map,
                dependencies: clone_deps(&lockfile.dependencies),
            };
            prop_assert!(verify_lockfile_parity(path, &discovered, &stale_wf_lock).is_err());

            // Missing transitive dependency.
            let mut broken_trans_deps = BTreeMap::new();
            broken_trans_deps.insert(
                pin_a.clone(),
                LockedDependency { uses: [pin_b.clone()].into_iter().collect() },
            );
            let broken_trans_lock = ActionsLockfile {
                workflows: lockfile.workflows.clone(),
                dependencies: broken_trans_deps,
            };
            prop_assert!(verify_lockfile_parity(path, &discovered, &broken_trans_lock).is_err());

            // Orphaned dependency.
            let mut orphan_deps = BTreeMap::new();
            orphan_deps.insert(pin_a.clone(), LockedDependency { uses: BTreeSet::new() });
            orphan_deps.insert(pin_b.clone(), LockedDependency { uses: BTreeSet::new() });
            let orphan_lock = ActionsLockfile {
                workflows: lockfile.workflows.clone(),
                dependencies: orphan_deps,
            };
            prop_assert!(verify_lockfile_parity(path, &discovered, &orphan_lock).is_err());
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(4))]

    #[test]
    fn check_github_workflows_pinned_end_to_end_covers_fs_and_lockfile_gates(
        hex_sha in "[0-9a-f]{40}",
        ver in 1u8..9,
    ) {
        let dir = PropTempDir::new("e2e").map_err(TestCaseError::fail)?;

        // Missing .github/workflows dir fails.
        prop_assert!(check_github_workflows_pinned(&dir.path).is_err());

        // Missing actions.lock fails.
        dir.write(".github/workflows/README.txt", b"ignored\n").map_err(TestCaseError::fail)?;
        prop_assert!(check_github_workflows_pinned(&dir.path).is_err());

        // Unreadable actions.lock fails.
        dir.write(".github/workflows/actions.lock", &[0xff, 0xfe]).map_err(TestCaseError::fail)?;
        prop_assert!(check_github_workflows_pinned(&dir.path).is_err());

        // Invalid actions.lock fails.
        dir.write(".github/workflows/actions.lock", b"version: \"\"\n")
            .map_err(TestCaseError::fail)?;
        prop_assert!(check_github_workflows_pinned(&dir.path).is_err());

        // Valid lockfile but zero .yml/.yaml files fails.
        let pin = format!("actions/checkout@v{ver}");
        let lock = format!(
            concat!(
                "version: \"1\"\n",
                "workflows:\n",
                "  .github/workflows/ci.yml:\n",
                "    - {pin}\n",
                "dependencies:\n",
                "  {pin}:\n",
                "    ref: v{ver}\n",
                "    commit: sha1-{hex_sha}\n",
                "    owner_id: 1\n",
                "    repo_id: 2\n",
            ),
            pin = pin,
            ver = ver,
            hex_sha = hex_sha,
        );
        dir.write(".github/workflows/actions.lock", lock.as_bytes())
            .map_err(TestCaseError::fail)?;
        prop_assert!(check_github_workflows_pinned(&dir.path).is_err());

        // Valid .yml + .yaml workflows pass.
        dir.write(
            ".github/workflows/ci.yml",
            format!("jobs:\n  ci:\n    runs-on: ubuntu-24.04\n    steps:\n      - uses: {pin}\n")
                .as_bytes(),
        )
        .map_err(TestCaseError::fail)?;
        dir.write(
            ".github/workflows/lint.yaml",
            b"jobs:\n  lint:\n    runs-on: ubuntu-24.04\n    steps:\n      - run: echo ok\n",
        )
        .map_err(TestCaseError::fail)?;
        prop_assert!(check_github_workflows_pinned(&dir.path).is_ok());

        // Workflow pinning violation fails.
        dir.write(
            ".github/workflows/lint.yaml",
            b"jobs:\n  lint:\n    runs-on: ubuntu-latest\n",
        )
        .map_err(TestCaseError::fail)?;
        prop_assert!(check_github_workflows_pinned(&dir.path).is_err());

        // Unreadable workflow file fails.
        dir.write(".github/workflows/lint.yaml", &[0xff, 0xfe]).map_err(TestCaseError::fail)?;
        prop_assert!(check_github_workflows_pinned(&dir.path).is_err());
        drop(fs::remove_file(dir.path.join(".github/workflows/lint.yaml")));

        // Unreadable nested subdir under .github/workflows triggers collect_files error.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;

            let sub = dir.path.join(".github/workflows/locked");
            fs::create_dir_all(&sub).map_err(|e| TestCaseError::fail(e.to_string()))?;
            let orig = fs::metadata(&sub)
                .map_err(|e| TestCaseError::fail(e.to_string()))?
                .permissions();
            fs::set_permissions(&sub, fs::Permissions::from_mode(0o000))
                .map_err(|e| TestCaseError::fail(e.to_string()))?;
            let res = check_github_workflows_pinned(&dir.path);
            fs::set_permissions(&sub, orig).map_err(|e| TestCaseError::fail(e.to_string()))?;
            prop_assert!(res.is_err());
        }
    }
}
