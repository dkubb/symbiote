use super::*;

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

#[test]
fn workflow_pinning_ratchet_enforces_ascii_only_pin_keys_and_uses_segments() -> Result<(), String> {
    for (label, bad_uses) in [
        ("non-ASCII owner", "\u{00c4}ctions/checkout@v7.0.1"),
        ("NBSP in owner", "actions\u{00a0}/checkout@v7.0.1"),
        ("emoji in repo", "actions/check\u{1f680}out@v7.0.1"),
        ("dot-dot subpath", "actions/checkout/../evil@v7.0.1"),
        ("dot subpath", "actions/checkout/./sub@v7.0.1"),
        ("dot repo", "actions/.@v7.0.1"),
        ("dot-dot repo", "actions/..@v7.0.1"),
        ("empty subpath segment", "actions/checkout//sub@v7.0.1"),
    ] {
        let yaml = format!(
            "jobs:\n  ci:\n    runs-on: ubuntu-24.04\n    steps:\n      - uses: \"{bad_uses}\"\n"
        );
        let violation = super::find_workflow_pinning_violation(&yaml);
        assert!(
            violation.as_ref().is_some_and(|msg| msg.contains("valid `owner/repo[/path]@<ref>`")),
            "case `{label}` expected invalid uses pin error, got: {violation:?}"
        );
    }

    // Valid multi-segment subpath with leading dot (e.g. `.github/actions/helper`) passes.
    let valid_dot_subpath = "\
jobs:
  ci:
    runs-on: ubuntu-24.04
    steps:
      - uses: actions/checkout/.github/helper@v7.0.1
";
    assert_eq!(super::find_workflow_pinning_violation(valid_dot_subpath), None);

    // Lockfile pin keys must reject non-ASCII characters (Ä, NBSP, emoji) and uppercase ASCII.
    for (label, bad_key) in [
        ("non-ASCII Ä in owner", "\u{00c4}ctions/checkout@v7.0.1"),
        ("NBSP in repo", "actions/check\u{00a0}out@v7.0.1"),
        ("emoji in repo", "actions/check\u{1f680}out@v7.0.1"),
        ("uppercase owner", "Actions/checkout@v7.0.1"),
        ("dot owner", "./checkout@v7.0.1"),
    ] {
        let lock_yaml = format!(
            "version: 'v0.0.3'\nworkflows:\n  '.github/workflows/ci.yml':\n    - '{bad_key}'\ndependencies: {{}}\n"
        );
        let dir = TempDir::new("workflow-lock-ascii")?;
        dir.write(".github/workflows/ci.yml", SAMPLE_WORKFLOW_YAML)?;
        dir.write(".github/workflows/actions.lock", &lock_yaml)?;
        let res = super::check_github_workflows_pinned(&dir.path);
        assert!(
            res.as_ref().is_err_and(|msg| msg.contains("lowercase `owner/repo@ref`")),
            "case `{label}` expected lockfile ASCII pin key rejection, got: {res:?}"
        );
    }

    Ok(())
}

#[test]
fn workflow_pinning_covers_all_lockfile_schema_parity_yaml_and_io_edges() -> Result<(), String> {
    // 1. Empty workflows dir (no .yml/.yaml), unreadable workflow/lockfile, and unreadable subdir.
    let no_wf = TempDir::new("wf-none")?;
    no_wf.write(".github/workflows/actions.lock", "version: 'v0.0.3'\n")?;
    assert!(check_github_workflows_pinned(&no_wf.path).is_err());

    let bad_lock_utf8 = TempDir::new("wf-utf8-lock")?;
    bad_lock_utf8.write(".github/workflows/ci.yml", SAMPLE_WORKFLOW_YAML)?;
    bad_lock_utf8.write_bytes(".github/workflows/actions.lock", &[0xff])?;
    assert!(check_github_workflows_pinned(&bad_lock_utf8.path).is_err());

    let bad_wf_utf8 = TempDir::new("wf-utf8-yml")?;
    bad_wf_utf8.write(".github/workflows/actions.lock", SAMPLE_ACTIONS_LOCK)?;
    bad_wf_utf8.write_bytes(".github/workflows/ci.yml", &[0xff])?;
    assert!(check_github_workflows_pinned(&bad_wf_utf8.path).is_err());

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;

        let locked_wf = TempDir::new("wf-locked-sub")?;
        locked_wf.write(".github/workflows/actions.lock", SAMPLE_ACTIONS_LOCK)?;
        let sub = locked_wf.path.join(".github/workflows/locked");
        fs::create_dir_all(&sub).map_err(|e| e.to_string())?;
        fs::set_permissions(&sub, fs::Permissions::from_mode(0o000)).map_err(|e| e.to_string())?;
        let res = check_github_workflows_pinned(&locked_wf.path);
        fs::set_permissions(&sub, fs::Permissions::from_mode(0o755)).map_err(|e| e.to_string())?;
        assert!(res.is_err());
    }

    // 2. Lockfile schema rejection matrix covering every structural error path.
    for (label, bad_lock) in [
        ("empty doc", ""),
        ("multi doc", "---\nversion: 'v1'\n---\nversion: 'v2'\n"),
        ("non-mapping root", "- list\n"),
        ("non-string version", "version: 123\n"),
        ("empty version", "version: '   '\n"),
        ("non-mapping workflows", "version: 'v1'\nworkflows: []\n"),
        ("non-string workflow key", "version: 'v1'\nworkflows:\n  123: []\n"),
        ("empty workflow path", "version: 'v1'\nworkflows:\n  '': []\n"),
        ("abs workflow path", "version: 'v1'\nworkflows:\n  '/abs.yml': []\n"),
        ("dotdot workflow path", "version: 'v1'\nworkflows:\n  '../evil.yml': []\n"),
        ("non-seq workflow pins", "version: 'v1'\nworkflows:\n  '.github/workflows/ci.yml': {}\n"),
        (
            "non-string workflow pin",
            "version: 'v1'\nworkflows:\n  '.github/workflows/ci.yml': [123]\n",
        ),
        (
            "pin missing @",
            "version: 'v1'\nworkflows:\n  '.github/workflows/ci.yml': ['actions/checkout']\n",
        ),
        (
            "pin bad owner/repo format",
            "version: 'v1'\nworkflows:\n  '.github/workflows/ci.yml': ['a/b/c@v1']\n",
        ),
        ("non-mapping dependencies", "version: 'v1'\nworkflows: {}\ndependencies: []\n"),
        ("non-string dep key", "version: 'v1'\nworkflows: {}\ndependencies:\n  123: {}\n"),
        ("bad dep key", "version: 'v1'\nworkflows: {}\ndependencies:\n  'badkey': {}\n"),
        (
            "non-mapping dep entry",
            "version: 'v1'\nworkflows: {}\ndependencies:\n  'actions/checkout@v7.0.1': []\n",
        ),
        (
            "missing ref",
            "version: 'v1'\nworkflows: {}\ndependencies:\n  'actions/checkout@v7.0.1':\n    commit: 'sha1-3d3c42e5aac5ba805825da76410c181273ba90b1'\n    owner_id: 1\n    repo_id: 1\n",
        ),
        (
            "missing commit",
            "version: 'v1'\nworkflows: {}\ndependencies:\n  'actions/checkout@v7.0.1':\n    ref: 'v7.0.1'\n    owner_id: 1\n    repo_id: 1\n",
        ),
        (
            "empty hostname",
            "version: 'v1'\nworkflows: {}\ndependencies:\n  'actions/checkout@v7.0.1':\n    ref: 'v7.0.1'\n    commit: 'sha1-3d3c42e5aac5ba805825da76410c181273ba90b1'\n    owner_id: 1\n    repo_id: 1\n    hostname: '  '\n",
        ),
        (
            "non-seq dep uses",
            "version: 'v1'\nworkflows: {}\ndependencies:\n  'actions/checkout@v7.0.1':\n    ref: 'v7.0.1'\n    commit: 'sha1-3d3c42e5aac5ba805825da76410c181273ba90b1'\n    owner_id: 1\n    repo_id: 1\n    uses: 'not-a-list'\n",
        ),
        (
            "non-string dep uses entry",
            "version: 'v1'\nworkflows: {}\ndependencies:\n  'actions/checkout@v7.0.1':\n    ref: 'v7.0.1'\n    commit: 'sha1-3d3c42e5aac5ba805825da76410c181273ba90b1'\n    owner_id: 1\n    repo_id: 1\n    uses: [123]\n",
        ),
        (
            "invalid child pin in dep uses",
            "version: 'v1'\nworkflows: {}\ndependencies:\n  'actions/checkout@v7.0.1':\n    ref: 'v7.0.1'\n    commit: 'sha1-3d3c42e5aac5ba805825da76410c181273ba90b1'\n    owner_id: 1\n    repo_id: 1\n    uses: ['badpin']\n",
        ),
        ("missing workflow entry in lockfile", "version: 'v1'\n"),
        (
            "workflow pin missing from dependencies",
            "version: 'v1'\nworkflows:\n  '.github/workflows/ci.yml': ['actions/checkout@v7.0.1']\n",
        ),
    ] {
        let dir = TempDir::new("wf-schema-edge")?;
        dir.write(".github/workflows/ci.yml", SAMPLE_WORKFLOW_YAML)?;
        dir.write(".github/workflows/actions.lock", bad_lock)?;
        assert!(
            check_github_workflows_pinned(&dir.path).is_err(),
            "expected lockfile schema failure for `{label}`"
        );
    }

    Ok(())
}

#[test]
fn workflow_pinning_covers_diamond_deps_and_yaml_visitor_edges() -> Result<(), String> {
    // Valid lockfile with valid `hostname`, shared pin across two workflows, and diamond
    //    transitive dependency (hits duplicate reachable inserts).
    let diamond = TempDir::new("wf-diamond")?;
    diamond.write(".github/workflows/a.yml", SAMPLE_WORKFLOW_YAML)?;
    diamond.write(
        ".github/workflows/b.yml",
        "jobs:\n  b:\n    runs-on: ubuntu-24.04\n    steps:\n      - uses: actions/checkout@v7.0.1\n      - uses: actions/other@v1.0.0\n",
    )?;
    diamond.write(
        ".github/workflows/actions.lock",
        concat!(
            "version: 'v0.0.3'\n",
            "workflows:\n",
            "  '.github/workflows/a.yml': ['actions/checkout@v7.0.1']\n",
            "  '.github/workflows/b.yml': ['actions/checkout@v7.0.1', 'actions/other@v1.0.0']\n",
            "dependencies:\n",
            "  'actions/checkout@v7.0.1':\n",
            "    ref: 'v7.0.1'\n",
            "    commit: 'sha1-3d3c42e5aac5ba805825da76410c181273ba90b1'\n",
            "    owner_id: 1\n",
            "    repo_id: 2\n",
            "    hostname: 'github.com'\n",
            "    uses: ['actions/shared@v1.0.0']\n",
            "  'actions/other@v1.0.0':\n",
            "    ref: 'v1.0.0'\n",
            "    commit: 'sha1-1111111111111111111111111111111111111111'\n",
            "    owner_id: 1\n",
            "    repo_id: 3\n",
            "    uses: ['actions/shared@v1.0.0']\n",
            "  'actions/shared@v1.0.0':\n",
            "    ref: 'v1.0.0'\n",
            "    commit: 'sha1-2222222222222222222222222222222222222222'\n",
            "    owner_id: 1\n",
            "    repo_id: 4\n",
        ),
    )?;
    assert_eq!(check_github_workflows_pinned(&diamond.path), Ok(()));

    // 4. Additional YAML uses & visitor edges: empty uses, empty/whitespace ref, `/latest` and
    //    `-latest` refs, mapping anchor alias (non-scalar alias), and extra non-exempt paths.
    for (label, bad_yaml) in [
        ("empty uses", "jobs:\n  ci:\n    steps:\n      - uses: '   '\n"),
        ("empty ref", "jobs:\n  ci:\n    steps:\n      - uses: 'actions/checkout@'\n"),
        ("whitespace ref", "jobs:\n  ci:\n    steps:\n      - uses: 'actions/checkout@v1 extra'\n"),
        (
            "slash latest ref",
            "jobs:\n  ci:\n    steps:\n      - uses: 'actions/checkout@foo/latest'\n",
        ),
        (
            "dash latest ref",
            "jobs:\n  ci:\n    steps:\n      - uses: 'actions/checkout@foo-latest'\n",
        ),
        (
            "bad yaml after violation",
            "jobs:\n  ci:\n    runs-on: ubuntu-latest\n    bad: [unclosed\n",
        ),
    ] {
        assert!(
            find_workflow_pinning_violation(bad_yaml).is_some(),
            "expected violation for `{label}`"
        );
    }

    // Valid YAML with mapping alias (non-scalar alias -> value = None) and non-exempt paths
    // exercising is_exempt_display_or_run_path false branches cleanly.
    let valid_misc = concat!(
        "other:\n  a:\n    b: value\n  steps:\n    - name: ok\n  ci:\n    steps:\n      - name: ok\n",
        "runs:\n  other:\n    - name: ok\n",
        "  steps:\n    - id: s1\n",
        "jobs:\n  ci:\n    defaults: &def\n      shell: bash\n",
        "    alias_map: *def\n",
        "    other_list:\n      - id: x\n",
        "    steps:\n      - id: s2\n",
    );
    assert_eq!(find_workflow_pinning_violation(valid_misc), None);
    let seq_under_jobs = "jobs:\n  - name: ok\n  - steps:\n      - name: ok\n";
    assert_eq!(find_workflow_pinning_violation(seq_under_jobs), None);

    Ok(())
}
