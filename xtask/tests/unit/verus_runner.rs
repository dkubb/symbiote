use std::fs;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use super::{
    VerusPackage, checkout_verus_dir, extract_ci_verus_pin, find_verus_dir_with,
    parse_verus_cli_version, plan_verus_feature_sets, read_local_verus_version,
};

static VERUS_TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);
const MAX_TEMP_ATTEMPTS: usize = 64;

struct VerusTempDir {
    path: PathBuf,
}

impl VerusTempDir {
    fn new(label: &str) -> Result<Self, String> {
        let base = std::env::temp_dir();
        let pid = std::process::id();
        for _ in 0..MAX_TEMP_ATTEMPTS {
            let id = VERUS_TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = base.join(format!("symbiote-xtask-verus-{label}-{pid}-{id}"));
            match fs::create_dir(&path) {
                Ok(()) => return Ok(Self { path }),
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                Err(err) => {
                    return Err(format!("failed to create temp dir `{}`: {err}", path.display()));
                }
            }
        }
        Err(format!("failed to create exclusive temp dir under `{}`", base.display()))
    }

    fn write(&self, rel: &str, content: &str) -> Result<PathBuf, String> {
        let target = self.path.join(rel);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)
                .map_err(|err| format!("failed to create parent `{}`: {err}", parent.display()))?;
        }
        fs::write(&target, content)
            .map_err(|err| format!("failed to write `{}`: {err}", target.display()))?;
        Ok(target)
    }
}

impl Drop for VerusTempDir {
    fn drop(&mut self) {
        drop(fs::remove_dir_all(&self.path));
    }
}

fn sample_ci_yml(ver: &str) -> String {
    format!(
        "jobs:\n  ci:\n    steps:\n      - run: |\n          curl \"https://github.com/verus-lang/verus/releases/download/release/{ver}/verus-{ver}-x86-linux.zip\"\n"
    )
}

#[test]
fn extracts_ci_verus_pin_and_rejects_missing_or_mismatched_pins() {
    let valid = sample_ci_yml("0.2026.12.06.d8ac11a");
    assert_eq!(extract_ci_verus_pin(&valid), Ok("0.2026.12.06.d8ac11a".to_owned()));

    // Two identical pinned URLs (e.g. Linux + macOS jobs) agree cleanly.
    let duplicate_same = format!("{valid}\n{valid}");
    assert_eq!(extract_ci_verus_pin(&duplicate_same), Ok("0.2026.12.06.d8ac11a".to_owned()));

    let missing = "jobs:\n  ci:\n    steps:\n      - run: echo ok\n";
    let missing_err = extract_ci_verus_pin(missing).err().unwrap_or_default();
    assert!(missing_err.contains("missing pinned Verus release"), "got: {missing_err}");

    let mismatched_url = "https://github.com/verus-lang/verus/releases/download/release/0.2026.12.06.d8ac11a/verus-0.2026.12.07.beef123-x86-linux.zip";
    let mismatch_err = extract_ci_verus_pin(mismatched_url).err().unwrap_or_default();
    assert!(mismatch_err.contains("does not match archive version"), "got: {mismatch_err}");

    let conflicting = format!(
        "{}\n{}",
        sample_ci_yml("0.2026.12.06.d8ac11a"),
        sample_ci_yml("0.2026.12.07.beef123")
    );
    let conflict_err = extract_ci_verus_pin(&conflicting).err().unwrap_or_default();
    assert!(conflict_err.contains("conflicting Verus pins"), "got: {conflict_err}");
}

#[test]
fn parses_verus_cli_version_output_lines() {
    let stdout = "\
Verus
  Version: 0.2026.12.06.d8ac11a
  Profile: release
  Platform: macos_aarch64
";
    assert_eq!(parse_verus_cli_version(stdout).as_deref(), Some("0.2026.12.06.d8ac11a"));
    assert_eq!(parse_verus_cli_version("Verus\n  Profile: release\n"), None);
    assert_eq!(parse_verus_cli_version("  Version: 0.2026.\u{0661}\n"), None);
}

#[test]
fn find_verus_dir_accepts_matching_local_and_sibling_versions() -> Result<(), String> {
    let workspace = VerusTempDir::new("matching")?;
    let repo_root = workspace.path.join("symbiote");
    fs::create_dir_all(&repo_root).map_err(|err| format!("failed to create repo root: {err}"))?;
    workspace.write("symbiote/.github/workflows/ci.yml", &sample_ci_yml("0.2026.12.06.d8ac11a"))?;

    // No local Verus dir -> Ok(None) (falls back to PATH)
    assert_eq!(find_verus_dir_with(&repo_root, None)?, None);

    // Sibling vs-next fallback with matching version.json -> Ok(Some(sibling_dir))
    workspace.write("vs-next/.tools/verus-arm64-macos/cargo-verus", "#!/bin/sh\n")?;
    workspace.write(
        "vs-next/.tools/verus-arm64-macos/version.json",
        r#"{"verus":{"version":"0.2026.12.06.d8ac11a"}}"#,
    )?;
    let found_sibling = find_verus_dir_with(&repo_root, None)?;
    let expected_sibling =
        fs::canonicalize(workspace.path.join("vs-next/.tools/verus-arm64-macos"))
            .map_err(|err| format!("canonicalize failed: {err}"))?;
    assert_eq!(found_sibling, Some(expected_sibling));

    // Repo-local .tools takes precedence over sibling
    workspace.write("symbiote/.tools/verus-arm64-macos/cargo-verus", "#!/bin/sh\n")?;
    workspace.write(
        "symbiote/.tools/verus-arm64-macos/version.json",
        r#"{"verus":{"version":"0.2026.12.06.d8ac11a"}}"#,
    )?;
    let found_local = find_verus_dir_with(&repo_root, None)?;
    let expected_local = fs::canonicalize(repo_root.join(".tools/verus-arm64-macos"))
        .map_err(|err| format!("canonicalize failed: {err}"))?;
    assert_eq!(found_local, Some(expected_local));
    Ok(())
}

/// A linked worktree uses the tools of its main checkout, before a sibling.
pub(super) fn check_linked_worktree(version: &str) -> Result<(), String> {
    let workspace = VerusTempDir::new("linked")?;
    workspace.write("linked/.github/workflows/ci.yml", &sample_ci_yml(version))?;
    let linked = workspace.path.join("linked");
    // Git writes either form. A separate Git directory names no checkout.
    let main = workspace.path.join("main");
    for (link, found) in [
        (format!("gitdir: {}/.git/worktrees/linked\n", main.display()), true),
        ("gitdir: ../main/.git/worktrees/linked\n".to_owned(), true),
        (format!("gitdir: {}/project.git/worktrees/linked\n", main.display()), false),
        (format!("{}/.git/worktrees/linked\n", main.display()), false),
    ] {
        workspace.write("linked/.git", &link)?;
        workspace.write("main/.tools/verus-x86-linux/cargo-verus", "")?;
        let tools = main.join(".tools/verus-x86-linux").canonicalize().ok().filter(|_| found);
        assert_eq!(checkout_verus_dir(&linked), tools, "{link}");
        fs::remove_dir_all(&main).map_err(|err| err.to_string())?;
        assert_eq!(checkout_verus_dir(&linked), None);
    }
    workspace.write("linked/.git", "gitdir: ../main/.git/worktrees/linked\n")?;
    let json = format!(r#"{{"verus":{{"version":"{version}"}}}}"#);
    for root in ["vs-next", "main", "linked"] {
        workspace.write(&format!("{root}/.tools/verus-x86-linux/cargo-verus"), "")?;
        workspace.write(&format!("{root}/.tools/verus-x86-linux/version.json"), &json)?;
        let tools = workspace.path.join(root).join(".tools/verus-x86-linux").canonicalize();
        assert_eq!(find_verus_dir_with(&linked, None)?, tools.ok());
    }
    // An explicit choice comes before all of them.
    let chosen = workspace.path.join("vs-next/.tools/verus-x86-linux");
    assert_eq!(find_verus_dir_with(&linked, Some(&chosen))?, chosen.canonicalize().ok());
    Ok(())
}

#[test]
fn find_verus_dir_uses_the_main_checkout_from_a_linked_worktree() -> Result<(), String> {
    check_linked_worktree("0.2026.12.06.d8ac11a")
}

#[test]
fn find_verus_dir_rejects_mismatched_sibling_and_override_versions() -> Result<(), String> {
    let workspace = VerusTempDir::new("mismatch")?;
    let repo_root = workspace.path.join("symbiote");
    fs::create_dir_all(&repo_root).map_err(|err| format!("failed to create repo root: {err}"))?;
    workspace.write("symbiote/.github/workflows/ci.yml", &sample_ci_yml("0.2026.12.06.d8ac11a"))?;

    // Sibling fallback with stale version must fail loudly
    workspace.write("vs-next/.tools/verus-arm64-macos/cargo-verus", "#!/bin/sh\n")?;
    workspace.write(
        "vs-next/.tools/verus-arm64-macos/version.json",
        r#"{"verus":{"version":"0.2026.11.01.old0000"}}"#,
    )?;
    let sibling_err = find_verus_dir_with(&repo_root, None).err().unwrap_or_default();
    assert!(
        sibling_err.contains("local Verus version mismatch")
            && sibling_err.contains("0.2026.11.01.old0000")
            && sibling_err.contains("0.2026.12.06.d8ac11a"),
        "unexpected sibling mismatch error: {sibling_err}"
    );

    // Explicit VERUS_BIN_DIR missing cargo-verus fails loudly
    let empty_override = workspace.path.join("empty-bin");
    fs::create_dir_all(&empty_override)
        .map_err(|err| format!("failed to create override dir: {err}"))?;
    let missing_bin_err =
        find_verus_dir_with(&repo_root, Some(&empty_override)).err().unwrap_or_default();
    assert!(missing_bin_err.contains("does not contain `cargo-verus`"), "got: {missing_bin_err}");

    // Explicit VERUS_BIN_DIR with mismatched version fails loudly
    workspace.write("custom-verus/cargo-verus", "#!/bin/sh\n")?;
    workspace
        .write("custom-verus/version.json", r#"{"verus":{"version":"0.2026.10.01.bad0000"}}"#)?;
    let custom_dir = workspace.path.join("custom-verus");
    let custom_err = find_verus_dir_with(&repo_root, Some(&custom_dir)).err().unwrap_or_default();
    assert!(
        custom_err.contains("local Verus version mismatch")
            && custom_err.contains("0.2026.10.01.bad0000"),
        "got: {custom_err}"
    );
    Ok(())
}

#[test]
fn find_verus_dir_fails_when_ci_manifest_lacks_verus_pin() -> Result<(), String> {
    let workspace = VerusTempDir::new("missing-ci-pin")?;
    let repo_root = workspace.path.join("symbiote");
    fs::create_dir_all(&repo_root).map_err(|err| format!("failed to create repo root: {err}"))?;

    let missing_file_err = find_verus_dir_with(&repo_root, None).err().unwrap_or_default();
    assert!(
        missing_file_err.contains("failed to read CI Verus pin manifest"),
        "got: {missing_file_err}"
    );

    workspace.write("symbiote/.github/workflows/ci.yml", "name: CI\njobs: {}\n")?;
    let missing_pin_err = find_verus_dir_with(&repo_root, None).err().unwrap_or_default();
    assert!(missing_pin_err.contains("missing pinned Verus release"), "got: {missing_pin_err}");
    Ok(())
}

#[test]
fn read_local_verus_version_falls_back_to_verus_cli_and_fails_closed_when_absent()
-> Result<(), String> {
    let dir = VerusTempDir::new("cli-fallback")?;
    let missing_err = read_local_verus_version(&dir.path).err().unwrap_or_default();
    assert!(
        missing_err.contains("neither `version.json` nor `verus` binary found"),
        "got: {missing_err}"
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;

        let verus_script = dir.write(
            "verus",
            "#!/bin/sh\nprintf 'Verus\\n  Version: 0.2026.12.06.d8ac11a\\n  Profile: release\\n'\n",
        )?;
        let mut perms = fs::metadata(&verus_script)
            .map_err(|err| format!("metadata failed: {err}"))?
            .permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&verus_script, perms).map_err(|err| format!("chmod failed: {err}"))?;

        assert_eq!(read_local_verus_version(&dir.path)?, "0.2026.12.06.d8ac11a".to_owned());

        dir.write("verus", "#!/bin/sh\nprintf 'no version line\\n'\n")?;
        assert!(
            read_local_verus_version(&dir.path)
                .as_ref()
                .is_err_and(|m| m.contains("could not parse `Version:`"))
        );

        dir.write("verus", "#!/bin/sh\nexit 1\n")?;
        assert!(
            read_local_verus_version(&dir.path)
                .as_ref()
                .is_err_and(|m| m.contains("--version` exited with"))
        );

        // Non-executable `verus` binary triggers spawn error.
        let mut non_exec = fs::metadata(&verus_script)
            .map_err(|err| format!("metadata failed: {err}"))?
            .permissions();
        non_exec.set_mode(0o644);
        fs::set_permissions(&verus_script, non_exec)
            .map_err(|err| format!("chmod failed: {err}"))?;
        assert!(
            read_local_verus_version(&dir.path)
                .as_ref()
                .is_err_and(|m| m.contains("failed to run"))
        );
    }

    let version_json = dir.write("version.json", "{}")?;
    assert!(
        read_local_verus_version(&dir.path)
            .as_ref()
            .is_err_and(|m| m.contains("missing non-empty `verus.version`"))
    );
    dir.write("version.json", ":::invalid:::\n  [")?;
    assert!(
        read_local_verus_version(&dir.path).as_ref().is_err_and(|m| m.contains("failed to parse"))
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(&version_json, fs::Permissions::from_mode(0o000))
            .map_err(|err| format!("chmod failed: {err}"))?;
        let read_err = read_local_verus_version(&dir.path);
        fs::set_permissions(&version_json, fs::Permissions::from_mode(0o644))
            .map_err(|err| format!("chmod restore failed: {err}"))?;
        assert!(read_err.as_ref().is_err_and(|m| m.contains("failed to read")));
    }

    Ok(())
}

#[test]
fn plans_largest_verus_feature_set_for_every_feature_combination() {
    let base = VerusPackage {
        name: "demo".to_owned(),
        has_serde: false,
        has_schemars: false,
        has_routing: false,
    };
    assert_eq!(plan_verus_feature_sets(&base), vec!["verus"]);
    assert_eq!(
        plan_verus_feature_sets(&VerusPackage { has_serde: true, ..base.clone() }),
        vec!["verus,serde"]
    );
    assert_eq!(
        plan_verus_feature_sets(&VerusPackage { has_schemars: true, ..base.clone() }),
        vec!["verus,schemars"]
    );
    assert_eq!(
        plan_verus_feature_sets(&VerusPackage {
            has_serde: true,
            has_schemars: true,
            ..base.clone()
        }),
        vec!["verus,serde,schemars"]
    );
    assert_eq!(
        plan_verus_feature_sets(&VerusPackage { has_routing: true, ..base.clone() }),
        vec!["verus,routing"]
    );
    assert_eq!(
        plan_verus_feature_sets(&VerusPackage {
            has_serde: true,
            has_routing: true,
            ..base.clone()
        }),
        vec!["verus,serde,routing"]
    );
    assert_eq!(
        plan_verus_feature_sets(&VerusPackage {
            has_schemars: true,
            has_routing: true,
            ..base.clone()
        }),
        vec!["verus,schemars,routing"]
    );
    assert_eq!(
        plan_verus_feature_sets(&VerusPackage {
            has_serde: true,
            has_schemars: true,
            has_routing: true,
            ..base
        }),
        vec!["verus,serde,schemars,routing"]
    );
}

#[test]
fn enforces_per_package_verus_obligation_floors_and_rejects_regressions_or_missing_output() {
    // Exact floor and above-floor counts pass (minimum floor allows parallel additions).
    assert_eq!(
        super::check_verus_obligation_floor(
            "symbiote-petri",
            "verus",
            "verification results:: 215 verified, 0 errors\n"
        ),
        Ok((215, 215))
    );
    assert_eq!(
        super::check_verus_obligation_floor(
            "symbiote-petri",
            "verus,serde",
            "verification results:: 222 verified, 0 errors\n"
        ),
        Ok((222, 215))
    );
    // Multi-target package (`apps/symbiote`: lib + thin bins) sums verified counts.
    assert_eq!(
        super::check_verus_obligation_floor(
            "symbiote",
            "verus",
            "verification results:: 660 verified, 0 errors\nverification results:: 0 verified, 0 errors\nverification results:: 0 verified, 0 errors\n"
        ),
        Ok((660, 660))
    );
    assert_eq!(
        super::check_verus_obligation_floor(
            "symbiote-babl-runner",
            "verus",
            "verification results:: 902 verified, 0 errors\n"
        ),
        Ok((902, 902))
    );
    // Feature-sensitive floor (`symbiote-atlas` with `routing` requires >= 267).
    assert_eq!(
        super::check_verus_obligation_floor(
            "symbiote-atlas",
            "verus",
            "verification results:: 76 verified, 0 errors\n"
        ),
        Ok((76, 76))
    );
    assert_eq!(
        super::check_verus_obligation_floor(
            "symbiote-atlas",
            "verus,serde,routing",
            "verification results:: 267 verified, 0 errors\n"
        ),
        Ok((267, 267))
    );
    assert_eq!(super::required_verus_obligation_floor("symbiote-petri", "verus,routing"), Ok(215));

    // Dropping below the floor fails closed.
    assert!(
        super::check_verus_obligation_floor(
            "symbiote-petri",
            "verus",
            "verification results:: 214 verified, 0 errors\n",
        )
        .as_ref()
        .is_err_and(
            |m| m.contains("verified-obligation regression") && m.contains("214 < floor 215")
        )
    );
    assert!(
        super::check_verus_obligation_floor(
            "symbiote-atlas",
            "verus,routing",
            "verification results:: 76 verified, 0 errors\n",
        )
        .as_ref()
        .is_err_and(|m| m.contains("76 < floor 267"))
    );

    // Missing Verus summary output fails closed.
    assert!(
        super::check_verus_obligation_floor(
            "symbiote-petri",
            "verus",
            "    Finished `dev` profile target(s) in 0.10s\n",
        )
        .as_ref()
        .is_err_and(|m| m.contains("missing Verus `verification results::"))
    );

    // Non-zero Verus errors fail closed even if verified count meets floor.
    assert!(
        super::check_verus_obligation_floor(
            "symbiote-petri",
            "verus",
            "verification results:: 135 verified, 1 errors\n",
        )
        .as_ref()
        .is_err_and(|m| m.contains("reported 1 verification error"))
    );

    // Unknown package fails closed.
    assert!(
        super::check_verus_obligation_floor(
            "symbiote-unknown",
            "verus",
            "verification results:: 10 verified, 0 errors\n",
        )
        .as_ref()
        .is_err_and(|m| m.contains("no checked-in Verus verified-obligation floor"))
    );
}

#[test]
fn enforces_symbiote_kernel_verus_obligation_floor_at_764() {
    assert_eq!(
        super::check_verus_obligation_floor(
            "symbiote-kernel",
            "verus",
            "verification results:: 764 verified, 0 errors\n",
        ),
        Ok((764, 764))
    );
    assert!(
        super::check_verus_obligation_floor(
            "symbiote-kernel",
            "verus",
            "verification results:: 763 verified, 0 errors\n",
        )
        .as_ref()
        .is_err_and(|m| m.contains("763 < floor 764"))
    );
}

#[test]
fn enforces_symbiote_plan_verus_obligation_floor_at_369() {
    assert_eq!(
        super::check_verus_obligation_floor(
            "symbiote-plan",
            "verus,serde",
            "verification results:: 369 verified, 0 errors\n",
        ),
        Ok((369, 369))
    );
    assert!(
        super::check_verus_obligation_floor(
            "symbiote-plan",
            "verus,serde",
            "verification results:: 368 verified, 0 errors\n",
        )
        .as_ref()
        .is_err_and(|m| m.contains("368 < floor 369"))
    );
}

#[test]
fn enforces_symbiote_provider_contract_verus_obligation_floor_at_55() {
    assert_eq!(
        super::check_verus_obligation_floor(
            "symbiote-provider-contract",
            "verus",
            "verification results:: 55 verified, 0 errors\n",
        ),
        Ok((55, 55))
    );
    assert!(
        super::check_verus_obligation_floor(
            "symbiote-provider-contract",
            "verus",
            "verification results:: 54 verified, 0 errors\n",
        )
        .as_ref()
        .is_err_and(|m| m.contains("54 < floor 55"))
    );
}

#[test]
fn enforces_symbiote_adapter_cli_verus_obligation_floor_at_859() {
    assert_eq!(
        super::check_verus_obligation_floor(
            "symbiote-adapter-cli",
            "verus",
            "verification results:: 859 verified, 0 errors\n",
        ),
        Ok((859, 859))
    );
    assert!(
        super::check_verus_obligation_floor(
            "symbiote-adapter-cli",
            "verus",
            "verification results:: 858 verified, 0 errors\n",
        )
        .as_ref()
        .is_err_and(|m| m.contains("858 < floor 859"))
    );
}

#[test]
fn enforces_symbiote_adapter_llm_verus_obligation_floor_at_391() {
    assert_eq!(
        super::check_verus_obligation_floor(
            "symbiote-adapter-llm",
            "verus",
            "verification results:: 391 verified, 0 errors\n",
        ),
        Ok((391, 391))
    );
    assert!(
        super::check_verus_obligation_floor(
            "symbiote-adapter-llm",
            "verus",
            "verification results:: 390 verified, 0 errors\n",
        )
        .as_ref()
        .is_err_and(|m| m.contains("390 < floor 391"))
    );
}

#[test]
fn enforces_xtask_verus_obligation_floor() {
    assert_eq!(
        super::check_verus_obligation_floor(
            "xtask",
            "verus",
            "verification results:: 1293 verified, 0 errors\n",
        ),
        Ok((1293, 1293))
    );
    assert!(
        super::check_verus_obligation_floor(
            "xtask",
            "verus",
            "verification results:: 1292 verified, 0 errors\n",
        )
        .as_ref()
        .is_err_and(|m| m.contains("1292 < floor 1293"))
    );
}

fn repo_root_dir() -> Result<PathBuf, String> {
    crate::resolve_repo_root()
}

#[test]
fn verus_obligation_floors_cover_every_discovered_workspace_package_and_xtask() -> Result<(), String>
{
    let repo_root = repo_root_dir()?;

    let mut expected_pkgs: Vec<String> =
        super::discover_verus_packages(&repo_root)?.into_iter().map(|p| p.name).collect();
    if super::discover_xtask_verus_enabled(&repo_root)? {
        expected_pkgs.push("xtask".to_owned());
    }
    expected_pkgs.sort();

    let mut floor_pkgs: Vec<String> =
        super::VERUS_OBLIGATION_FLOORS.iter().map(|entry| entry.package.to_owned()).collect();
    floor_pkgs.sort();

    assert_eq!(floor_pkgs, expected_pkgs);
    assert!(super::VERUS_OBLIGATION_FLOORS.iter().all(|entry| entry.min_verified > 0));
    Ok(())
}

#[test]
fn core_helper_ensures_snapshot_lists_every_exported_helper() -> Result<(), String> {
    crate::verify_checks::check_ensures_clauses(&repo_root_dir()?)
}

#[test]
fn ensures_snapshot_reports_all_source_changes() -> Result<(), String> {
    use crate::verify_checks::check_ensures_clauses;

    let dir = VerusTempDir::new("ensures-changes")?;
    let path = "crates/symbiote-petri/src/proofs.rs";
    let nested = "crates/symbiote-context/src/target/method.rs";
    let snapshot = "xtask/ensures-snapshot.txt";
    let write = ["--write-ensures".to_owned()];
    let check = ["--check".to_owned(), "check_ensures_clauses".to_owned()];
    let guidance = "Run `cargo xtask verify --write-ensures` and review the diff. A weaker or removed clause removes a guarantee.";

    dir.write(
        path,
        concat!(
            "macro_rules! other { () => {}; }\n",
            "other!();\n",
            "verin::verus! {\n",
            "    pub struct Ignored;\n",
            "    pub(crate) const IGNORED_CONST: u8 = 1;\n",
            "    pub open spec fn ignored_spec(x: int) -> bool { x >= 0 }\n",
            "    pub fn no_ident_guard() -> (out: bool)\n",
            "        ensures\n",
            "            if out { true } else { false },\n",
            "            match out { true => true, false => false },\n",
            "        decreases 0int,\n",
            "        opens_invariants none,\n",
            "    { true }\n",
            "    pub(crate) const fn bounded(x: u8) -> (out: u8)\n",
            "        ensures out == x, out <= 10,\n",
            "    { x }\n",
            "    pub fn hidden() -> (out: bool) ensures out { true }\n",
            "    pub fn removed() -> (out: bool) ensures out { true }\n",
            "    pub fn returning() -> bool returns true { true }\n",
            "    pub fn extra_helper() -> bool { true }\n",
            "    pub fn trailing_bodiless_decl() -> bool;\n",
            "}\n",
        ),
    )?;
    let method = r#"verin::verus! {
        impl<T> Holder<T> {
            pub fn size(&self) -> (out: u8) ensures out <= 10, { 1 }
            pub fn label(&self) ensures r"a
b" == r"a
b" {}
        }
    }"#;
    dir.write("crates/symbiote-petri/src/notes.txt", "not Rust")?;
    dir.write("xtask/Cargo.toml", "untouched")?;
    let missing = crate::run_verify(&dir.path, &check).expect_err("snapshot is missing");
    assert!(missing.contains("verify check `check_ensures_clauses` failed:"));
    assert!(missing.contains(snapshot));
    assert!(missing.contains(guidance));

    let baseline = format!(
        "{path} bounded\n  ensures out == x , out <= 10\n{path} hidden\n  ensures out\n{path} no_ident_guard\n  ensures if out {{ true }} else {{ false }} , match out {{ true => true , false => false }}\n{path} removed\n  ensures out\n{path} returning\n  returns true\n"
    );
    crate::run_verify(&dir.path, &write)?;
    let snapshot_file = dir.path.join(snapshot);
    assert_eq!(fs::read_to_string(&snapshot_file).unwrap(), baseline);
    assert_eq!(crate::run_verify(&dir.path, &check), Ok(()));

    dir.write(nested, method)?;
    #[cfg(unix)]
    std::os::unix::fs::symlink(".", dir.path.join("crates/symbiote-context/src/cycle"))
        .map_err(|err| err.to_string())?;
    dir.write(
        path,
        "verus! {
            pub(crate) const fn bounded(x: u8) -> (out: u8) ensures out <= 10 { x }
            fn hidden() -> (out: bool) ensures out { true }
            pub fn no_ident_guard() -> bool { true }
            pub fn new_helper() -> (out: bool) ensures out { true }
            pub fn returning() -> bool ensures true { true }
        }",
    )?;
    let error = check_ensures_clauses(&dir.path).expect_err("changed source");
    assert_eq!(
        error,
        format!(
            "`{snapshot}` differs from source:\n\
             changed postconditions for `bounded` in `{path}`:\n  expected: ensures out == x , out <= 10\n  actual:   ensures out <= 10\n\
             removed postconditions for `hidden` in `{path}`\n\
             removed postconditions for `no_ident_guard` in `{path}`\n\
             removed postconditions for `removed` in `{path}`\n\
             changed postconditions for `returning` in `{path}`:\n  expected: returns true\n  actual:   ensures true\n\
             new postconditions for `Holder::label` in `{nested}`\n\
             new postconditions for `Holder::size` in `{nested}`\n\
             new postconditions for `new_helper` in `{path}`\n{guidance}"
        )
    );
    assert_eq!(super::run_verus(&dir.path), Err(error));

    crate::run_verify(&dir.path, &write)?;
    let generated = fs::read_to_string(&snapshot_file).unwrap();
    assert_eq!(
        generated,
        format!(
            "{nested} Holder::label\n  {}\n{nested} Holder::size\n  ensures out <= 10\n{path} bounded\n  ensures out <= 10\n{path} new_helper\n  ensures out\n{path} returning\n  ensures true\n",
            r#"\"ensures r\"a\nb\" == r\"a\nb\"""#,
        )
    );
    crate::run_verify(&dir.path, &write)?;
    assert_eq!(fs::read_to_string(&snapshot_file).unwrap(), generated);
    assert_eq!(fs::read_to_string(dir.path.join("xtask/Cargo.toml")).unwrap(), "untouched");
    assert_eq!(crate::run_verify(&dir.path, &check), Ok(()));

    Ok(())
}

#[test]
fn ensures_snapshot_rejects_damaged_or_duplicate_entries_and_write_failures() -> Result<(), String>
{
    use crate::verify_checks::{check_ensures_clauses, write_ensures_snapshot};

    let dir = VerusTempDir::new("ensures-damaged")?;
    let snapshot = "xtask/ensures-snapshot.txt";
    let path = "crates/symbiote-kernel/src/proofs.rs";
    let key = format!("{path} helper");
    let entry = format!("{key}\n  ensures true\n");
    assert!(write_ensures_snapshot(&dir.path).is_err_and(|err| err.contains("failed to write")));
    dir.write(path, "verus! { pub fn helper() ensures true {} }")?;

    for (text, want) in [
        ("stray line\n".to_owned(), "invalid entry"),
        ("invalid header\n  ensures true\n".to_owned(), "invalid entry"),
        ("file.txt helper\n  ensures true\n".to_owned(), "invalid entry"),
        (format!("{path} \n  ensures true\n"), "invalid entry"),
        (format!("{key}\nno indent\n"), "invalid entry"),
        (format!("{key}\n  \n"), "invalid entry"),
        (format!("{entry}stray line\n"), "invalid entry at line 3 of"),
        (
            format!("{entry}{entry}"),
            "duplicate entry for `helper` in `crates/symbiote-kernel/src/proofs.rs` at line 3 of",
        ),
        (entry.trim_end().to_owned(), "generated order or format"),
    ] {
        dir.write(snapshot, &text)?;
        let error = check_ensures_clauses(&dir.path).expect_err("damaged snapshot");
        assert!(error.contains(want), "{error}");
        assert!(error.contains(snapshot), "{error}");
        assert!(error.contains("cargo xtask verify --write-ensures"), "{error}");
    }

    dir.write(snapshot, &entry)?;
    dir.write(path, "fn broken( {")?;
    assert!(
        check_ensures_clauses(&dir.path)
            .is_err_and(|err| err.contains("failed to parse Rust source") && err.contains(path))
    );
    dir.write(path, "mod inner { verus_! { pub fn () {} } }")?;
    let parse_error =
        format!("in `{path}`: failed to parse `verus_!` at line 1: expected identifier");
    assert_eq!(check_ensures_clauses(&dir.path), Err(parse_error.clone()));
    assert_eq!(write_ensures_snapshot(&dir.path), Err(parse_error));
    assert_eq!(fs::read_to_string(dir.path.join(snapshot)).unwrap(), entry);
    fs::write(dir.path.join(path), [0xff]).map_err(|err| err.to_string())?;
    assert!(
        check_ensures_clauses(&dir.path)
            .is_err_and(|err| err.contains("failed to read") && err.contains(path))
    );
    fs::remove_file(dir.path.join(path)).map_err(|err| err.to_string())?;
    let missing_source = check_ensures_clauses(&dir.path).expect_err("removed source file");
    assert!(missing_source.contains(&format!("removed postconditions for `helper` in `{path}`")));
    dir.write("crates/symbiote-context/src", "not a directory")?;
    assert!(
        check_ensures_clauses(&dir.path).is_err_and(|err| err.contains("failed to read directory"))
    );
    assert!(
        write_ensures_snapshot(&dir.path)
            .is_err_and(|err| err.contains("failed to read directory"))
    );
    assert_eq!(fs::read_to_string(dir.path.join(snapshot)).unwrap(), entry);
    Ok(())
}

#[test]
fn cleans_verus_partial_package_skips_absent_and_cleans_existing_dir() -> Result<(), String> {
    let dir = VerusTempDir::new("verus-cmd-clean")?;

    // Non-existent verus-partial directory skips clean cleanly for workspace and manifest roots.
    assert_eq!(super::clean_verus_partial_package(&dir.path, None, "demo"), Ok(()));
    assert_eq!(
        super::clean_verus_partial_package(&dir.path, Some("xtask/Cargo.toml"), "xtask"),
        Ok(())
    );

    // Existing verus-partial directory invokes `cargo clean` and propagates errors cleanly.
    dir.write(
        "target/verus-partial/CACHEDIR.TAG",
        "Signature: 8a477f597d28d172789f06886806bc55\n",
    )?;
    assert!(
        super::clean_verus_partial_package(&dir.path, None, "demo")
            .as_ref()
            .is_err_and(|m| m.contains("`cargo clean -p demo` failed"))
    );

    dir.write(
        "Cargo.toml",
        "[package]\nname = \"demo\"\nversion = \"0.0.0\"\nedition = \"2024\"\n",
    )?;
    dir.write("src/lib.rs", "")?;
    assert_eq!(super::clean_verus_partial_package(&dir.path, None, "demo"), Ok(()));
    assert_eq!(super::clean_verus_partial_package(&dir.path, Some("Cargo.toml"), "demo"), Ok(()));

    // Empty workspace discovery handles missing crates/apps and non-manifest entries.
    assert_eq!(super::discover_verus_packages(&dir.path), Ok(Vec::new()));
    dir.write("crates/non-crate/README.md", "ignored\n")?;
    assert_eq!(super::discover_verus_packages(&dir.path), Ok(Vec::new()));
    dir.write("crates/unnamed/Cargo.toml", "[package.metadata.verus]\nverify = true\n")?;
    assert!(
        super::discover_verus_packages(&dir.path)
            .as_ref()
            .is_err_and(|m| m.contains("missing package name"))
    );
    // `validate_verus_dir_version` handles nonexistent dir (canonicalize fallback + missing version).
    assert!(
        super::validate_verus_dir_version(
            std::path::Path::new("/nonexistent/symbiote-verus-dir"),
            "0.2026.12.06.d8ac11a"
        )
        .is_err()
    );

    // `parse_verus_bin_dir_override`, `verus_partial_target_dir_with`, `discover_xtask_verus_enabled`,
    // and cargo clean spawn error.
    assert_eq!(super::parse_verus_bin_dir_override(None), None);
    assert_eq!(super::parse_verus_bin_dir_override(Some("   ".to_owned())), None);
    assert_eq!(
        super::parse_verus_bin_dir_override(Some("/opt/verus".to_owned())),
        Some(PathBuf::from("/opt/verus"))
    );

    assert_eq!(
        super::verus_partial_target_dir_with(
            &dir.path,
            None,
            Some(std::ffi::OsStr::new("/tmp/custom-target"))
        ),
        PathBuf::from("/tmp/custom-target/verus-partial")
    );
    assert_eq!(super::discover_xtask_verus_enabled(&dir.path), Ok(false));
    let xtask_manifest = dir.write("xtask/Cargo.toml", "[bad")?;
    assert!(super::discover_xtask_verus_enabled(&dir.path).is_err());

    let spawn_clean_err = super::clean_verus_partial_package_with(
        &dir.path,
        None,
        "demo",
        std::ffi::OsStr::new("/nonexistent/symbiote-missing-cargo"),
        None,
    );
    assert!(spawn_clean_err.as_ref().is_err_and(|m| m.contains("failed to run `cargo clean")));

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;

        fs::set_permissions(&xtask_manifest, fs::Permissions::from_mode(0o000))
            .map_err(|e| e.to_string())?;
        let xtask_read_err = super::discover_xtask_verus_enabled(&dir.path);
        fs::set_permissions(&xtask_manifest, fs::Permissions::from_mode(0o644))
            .map_err(|e| e.to_string())?;
        assert!(xtask_read_err.as_ref().is_err_and(|m| m.contains("failed to read")));

        let perm_dir = VerusTempDir::new("verus-perm-err")?;
        let bad_toml = perm_dir.write("crates/demo/Cargo.toml", "[package]\nname = \"demo\"\n")?;
        fs::set_permissions(&bad_toml, fs::Permissions::from_mode(0o000))
            .map_err(|e| e.to_string())?;
        let manifest_read_err = super::discover_verus_packages(&perm_dir.path);
        fs::set_permissions(&bad_toml, fs::Permissions::from_mode(0o644))
            .map_err(|e| e.to_string())?;
        assert!(manifest_read_err.as_ref().is_err_and(|m| m.contains("failed to read")));

        let crates_dir = perm_dir.path.join("crates");
        fs::set_permissions(&crates_dir, fs::Permissions::from_mode(0o000))
            .map_err(|e| e.to_string())?;
        let dir_read_err = super::discover_verus_packages(&perm_dir.path);
        fs::set_permissions(&crates_dir, fs::Permissions::from_mode(0o755))
            .map_err(|e| e.to_string())?;
        assert!(dir_read_err.as_ref().is_err_and(|m| m.contains("failed to read")));
    }

    Ok(())
}

#[cfg(unix)]
fn write_verus_script(path: &std::path::Path, body: &str) -> Result<(), String> {
    use std::io::Write as _;
    use std::process::{Command, Stdio};

    let mut child = Command::new("/bin/sh")
        .args(["-c", "cat > \"$1\" && chmod 0755 \"$1\"", "_"])
        .arg(path)
        .stdin(Stdio::piped())
        .spawn()
        .map_err(|err| format!("failed to spawn script writer: {err}"))?;
    {
        let mut stdin = child.stdin.take().ok_or("missing stdin")?;
        stdin.write_all(body.as_bytes()).map_err(|err| err.to_string())?;
    }
    let status = child.wait().map_err(|err| err.to_string())?;
    if !status.success() {
        return Err(format!("script writer exited with {status}"));
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn run_verus_with_executes_packages_xtask_and_handles_all_failure_modes() -> Result<(), String> {
    use std::ffi::OsStr;

    let empty = VerusTempDir::new("run-verus-empty")?;
    // Public `run_verus` fails immediately on a missing ensures snapshot without spawning Verus.
    assert!(super::run_verus(&empty.path).is_err());

    empty.write("xtask/ensures-snapshot.txt", "")?;
    // Empty workspace with no Verus packages prints notice and returns Ok.
    assert_eq!(
        super::run_verus_with(&empty.path, None, "cargo-verus", OsStr::new("cargo"), None),
        Ok(())
    );

    // Populated workspace with `symbiote-petri` + `xtask`, verified via fake `cargo-verus` in override dir.
    let dir = VerusTempDir::new("run-verus-ok")?;
    dir.write("xtask/ensures-snapshot.txt", "")?;
    dir.write(".github/workflows/ci.yml", &sample_ci_yml("0.2026.12.06.d8ac11a"))?;
    dir.write(
        "crates/symbiote-petri/Cargo.toml",
        "[package]\nname = \"symbiote-petri\"\n[package.metadata.verus]\nverify = true\n",
    )?;
    dir.write(
        "xtask/Cargo.toml",
        "[package]\nname = \"xtask\"\n[package.metadata.verus]\nverify = true\n",
    )?;

    let verus_dir = dir.path.join("fake-verus");
    fs::create_dir_all(&verus_dir).map_err(|e| e.to_string())?;
    dir.write("fake-verus/version.json", r#"{"verus":{"version":"0.2026.12.06.d8ac11a"}}"#)?;
    let fake_cargo_verus = verus_dir.join("cargo-verus");
    write_verus_script(
        &fake_cargo_verus,
        "#!/bin/sh\nprintf 'verification results:: 2000 verified, 0 errors\\n'\nexit 0\n",
    )?;

    // Override dir path (sets PATH and VERUS_Z3_PATH).
    assert_eq!(
        super::run_verus_with(
            &dir.path,
            Some(&verus_dir),
            "cargo-verus",
            OsStr::new("cargo"),
            None,
        ),
        Ok(())
    );

    // Fallback PATH program branch (no override, no .tools).
    let fallback_str = fake_cargo_verus.to_str().ok_or("utf8")?;
    assert_eq!(
        super::run_verus_with(&dir.path, None, fallback_str, OsStr::new("cargo"), None),
        Ok(())
    );

    // Non-xtask-only path (xtask disabled).
    dir.write("xtask/Cargo.toml", "[package]\nname = \"xtask\"\n")?;
    assert_eq!(
        super::run_verus_with(&dir.path, None, fallback_str, OsStr::new("cargo"), None),
        Ok(())
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn run_verus_with_propagates_command_trigger_floor_clean_and_discovery_errors() -> Result<(), String>
{
    use std::ffi::OsStr;

    let dir = VerusTempDir::new("run-verus-errs")?;
    dir.write("xtask/ensures-snapshot.txt", "")?;
    dir.write(".github/workflows/ci.yml", &sample_ci_yml("0.2026.12.06.d8ac11a"))?;
    dir.write(
        "crates/symbiote-petri/Cargo.toml",
        "[package]\nname = \"symbiote-petri\"\n[package.metadata.verus]\nverify = true\n",
    )?;
    dir.write("xtask/Cargo.toml", "[package]\nname = \"xtask\"\n")?;

    // Error paths inside `run_verus_command`: spawn failure, non-zero exit, auto-chosen triggers
    // (stdout & stderr), and floor regression.
    let spawn_err = super::run_verus_with(
        &dir.path,
        None,
        "/nonexistent/symbiote-missing-cargo-verus",
        OsStr::new("cargo"),
        None,
    );
    assert!(spawn_err.as_ref().is_err_and(|m| m.contains("failed to run")));

    let fail_exit = dir.path.join("cv-exit");
    write_verus_script(&fail_exit, "#!/bin/sh\nexit 1\n")?;
    assert!(
        super::run_verus_with(
            &dir.path,
            None,
            fail_exit.to_str().ok_or("utf8")?,
            OsStr::new("cargo"),
            None,
        )
        .as_ref()
        .is_err_and(|m| m.contains("cargo-verus failed"))
    );

    let trigger_stdout = dir.path.join("cv-trig-out");
    write_verus_script(
        &trigger_stdout,
        "#!/bin/sh\nprintf 'note: automatically chose triggers\\nverification results:: 2000 verified, 0 errors\\n'\n",
    )?;
    assert!(
        super::run_verus_with(
            &dir.path,
            None,
            trigger_stdout.to_str().ok_or("utf8")?,
            OsStr::new("cargo"),
            None,
        )
        .as_ref()
        .is_err_and(|m| m.contains("auto-chosen trigger"))
    );

    let trigger_stderr = dir.path.join("cv-trig-err");
    write_verus_script(
        &trigger_stderr,
        "#!/bin/sh\nprintf 'automatically chose triggers\\n' >&2\nprintf 'verification results:: 2000 verified, 0 errors\\n'\n",
    )?;
    assert!(
        super::run_verus_with(
            &dir.path,
            None,
            trigger_stderr.to_str().ok_or("utf8")?,
            OsStr::new("cargo"),
            None,
        )
        .as_ref()
        .is_err_and(|m| m.contains("auto-chosen trigger"))
    );

    let low_floor = dir.path.join("cv-low");
    write_verus_script(
        &low_floor,
        "#!/bin/sh\nprintf 'verification results:: 1 verified, 0 errors\\n'\n",
    )?;
    assert!(
        super::run_verus_with(
            &dir.path,
            None,
            low_floor.to_str().ok_or("utf8")?,
            OsStr::new("cargo"),
            None,
        )
        .as_ref()
        .is_err_and(|m| m.contains("verified-obligation regression"))
    );

    // Discovery, find_verus_dir, and clean_verus_partial error propagations inside `run_verus_with`.
    Ok(())
}

#[cfg(unix)]
#[test]
fn run_verus_with_propagates_clean_find_and_discovery_errors() -> Result<(), String> {
    use std::ffi::OsStr;

    let empty = VerusTempDir::new("run-verus-err2-empty")?;
    let dir = VerusTempDir::new("run-verus-err2")?;
    dir.write("xtask/ensures-snapshot.txt", "")?;
    dir.write(".github/workflows/ci.yml", &sample_ci_yml("0.2026.12.06.d8ac11a"))?;
    dir.write(
        "crates/symbiote-petri/Cargo.toml",
        "[package]\nname = \"symbiote-petri\"\n[package.metadata.verus]\nverify = true\n",
    )?;
    dir.write("xtask/Cargo.toml", "[package]\nname = \"xtask\"\n")?;

    let ok_bin = dir.path.join("cv-ok");
    write_verus_script(
        &ok_bin,
        "#!/bin/sh\nprintf 'verification results:: 2000 verified, 0 errors\\n'\nexit 0\n",
    )?;
    let fallback_str = ok_bin.to_str().ok_or("utf8")?;
    let fail_exit = dir.path.join("cv-exit");
    write_verus_script(&fail_exit, "#!/bin/sh\nexit 1\n")?;

    dir.write("target/verus-partial/marker", "x")?;
    assert!(
        super::run_verus_with(
            &dir.path,
            None,
            fallback_str,
            OsStr::new("/nonexistent/symbiote-missing-cargo"),
            None,
        )
        .is_err()
    );
    fs::remove_dir_all(dir.path.join("target")).map_err(|e| e.to_string())?;

    // Xtask clean failure and xtask verus failure.
    dir.write(
        "xtask/Cargo.toml",
        "[package]\nname = \"xtask\"\n[package.metadata.verus]\nverify = true\n",
    )?;
    dir.write("xtask/target/verus-partial/marker", "x")?;
    assert!(
        super::run_verus_with(
            &dir.path,
            None,
            fallback_str,
            OsStr::new("/nonexistent/symbiote-missing-cargo"),
            None,
        )
        .is_err()
    );
    fs::remove_dir_all(dir.path.join("xtask/target")).map_err(|e| e.to_string())?;

    // Missing cargo-verus in override dir propagates find_verus_dir_with error.
    assert!(
        super::run_verus_with(
            &dir.path,
            Some(&empty.path),
            fallback_str,
            OsStr::new("cargo"),
            None,
        )
        .is_err()
    );

    // Bad xtask manifest propagates discover_xtask_verus_enabled error.
    dir.write("xtask/Cargo.toml", "[bad")?;
    assert!(
        super::run_verus_with(&dir.path, None, fallback_str, OsStr::new("cargo"), None).is_err()
    );

    // Bad crate manifest propagates discover_verus_packages error.
    dir.write("crates/symbiote-petri/Cargo.toml", "[bad")?;
    assert!(
        super::run_verus_with(&dir.path, None, fallback_str, OsStr::new("cargo"), None).is_err()
    );

    // Xtask-only (no workspace verus packages) triggers xtask run failure propagation.
    let xtask_only = VerusTempDir::new("run-verus-xtask-only")?;
    xtask_only.write("xtask/ensures-snapshot.txt", "")?;
    xtask_only.write(".github/workflows/ci.yml", &sample_ci_yml("0.2026.12.06.d8ac11a"))?;
    xtask_only.write(
        "xtask/Cargo.toml",
        "[package]\nname = \"xtask\"\n[package.metadata.verus]\nverify = true\n",
    )?;
    assert!(
        super::run_verus_with(
            &xtask_only.path,
            None,
            fail_exit.to_str().ok_or("utf8")?,
            OsStr::new("cargo"),
            None,
        )
        .is_err()
    );

    Ok(())
}

#[test]
fn extracts_qualified_inherent_methods_after_impl_header_braces() {
    let source = r#"
        verin::verus! {
            impl<R: Fn()> paths::PathText<R, { 4096 }> {
                pub fn as_str(&self) -> (out: &str)
                    ensures out@ == self@,
                { self.raw.as_str() }
            }
            impl Other {
                pub(crate) fn as_str(&self) -> (out: &str)
                    ensures out@.len() == 1,
                { "a" }
            }
            impl<R> Display for PathText<R, { 4096 }> {
                fn fmt(&self) -> (out: bool)
                    ensures out,
                { true }
            }
            impl [u8] {
                pub fn ignored(&self) {}
            }
            pub fn as_str() -> (out: &str)
                ensures out@.len() == 0,
            { "" }
        }
    "#;
    assert_eq!(
        super::extract_exported_helper_ensures(source),
        Ok(std::collections::BTreeMap::from([
            ("PathText::as_str".to_owned(), "ensures out @ == self @".to_owned()),
            ("Other::as_str".to_owned(), "ensures out @ . len () == 1".to_owned()),
            ("<PathText:Display>::fmt".to_owned(), "ensures out".to_owned()),
            ("as_str".to_owned(), "ensures out @ . len () == 0".to_owned()),
        ])),
    );
}

#[test]
fn rejects_duplicate_postconditions_at_the_second_declaration() {
    for (source, name, line) in [
        (
            "verus! { impl P<A, 1> { pub fn f() ensures true {} }\nimpl P<B, 2> { pub fn f() ensures true {} } }",
            "P::f",
            2,
        ),
        ("verus! { pub fn f() ensures true {}\npub fn f() ensures true {} }", "f", 2),
        (
            "verus! { pub trait T { fn f() ensures true;\nfn f() default_ensures true; } }",
            "T::f",
            2,
        ),
        ("verus! { pub fn f() ensures true {} }\nverus_! { pub fn f() ensures true {} }", "f", 2),
        (
            "#!/usr/bin/env rust-script\nverus! { mod nested { pub fn f() ensures true {} } }\nmod nested { verus! { pub fn f() ensures true {} } }",
            "nested::f",
            3,
        ),
    ] {
        assert_eq!(
            super::extract_exported_helper_ensures(source),
            Err(format!(
                "duplicate postconditions for `{name}` at line {line}: the snapshot needs one entry per name"
            )),
        );
    }
}

#[test]
fn skips_functions_without_postconditions_even_when_names_repeat() {
    let source = r"
        #[cfg(unix)]
        pub fn twin() {}
        #[cfg(not(unix))]
        pub fn twin() {}
        impl Clone for P<A> { fn clone(&self) -> Self { todo!() } }
        impl Clone for P<B> { fn clone(&self) -> Self { todo!() } }
        verus! {
            pub fn checked() requires true {}
            pub fn checked() ensures true {}
            pub fn checked() atomically (update) { requires true, } {}
            pub trait T { fn f(); fn f(); }
        }
    ";
    assert_eq!(
        super::extract_exported_helper_ensures(source),
        Ok(std::collections::BTreeMap::from([("checked".into(), "ensures true".into())])),
    );
}

#[test]
fn returns_each_kind_of_postcondition_with_its_keyword() {
    let source = r"
        verus! {
            pub trait T {
                fn defaulted() -> (out: bool) default_ensures out;
                fn atomic() -> (out: bool) atomically (update) { ensures out, };
                fn complete() -> (out: bool)
                    atomically (update) { requires true, ensures #![auto] out, },
                    ensures out,
                    default_ensures out,
                    returns out;
            }
        }
    ";
    assert_eq!(
        super::extract_exported_helper_ensures(source),
        Ok(std::collections::BTreeMap::from([
            ("T::defaulted".into(), "default_ensures out".into()),
            ("T::atomic".into(), "atomically { ensures out }".into()),
            (
                "T::complete".into(),
                "atomically { ensures # ! [auto] out } ensures out default_ensures out returns out"
                    .into(),
            ),
        ])),
    );
}

#[test]
fn returns_complete_clauses_under_qualified_names() {
    let source = r"
        mod external;
        mod outer {
            other! { pub fn ignored() ensures true {} }
            verin::verus_! {
                mod inner {
                    pub proof fn lemma() ensures #![auto] true {}
                    pub open spec fn one() -> int ensures true { 1 }
                    pub(super) async fn declared() -> Foo<{ N }> returns 1;
                    pub(in crate::outer) fn complete() -> (out: Foo<{ N }>)
                        requires { let n = N; n > 0 },
                        ensures
                            { let n = N; n > 0 },
                            forall|size: int| size > 0 ==> {
                                let bytes = size;
                                match out { Some(n) => n == bytes, None => false }
                            },
                            f.ensures(out),
                            if N > 0 { true } else { false },
                        returns make_foo(),
                    {}
                    fn private() ensures false {}
                }
                pub trait Contract {
                    type Output;
                    proof fn lemma() ensures true;
                }
                impl Contract for (u8, u8) {
                    type Output = u8;
                    proof fn lemma() ensures true {}
                }
                impl Holder {
                    const X: u8 = 0;
                    fn private() ensures false {}
                }
            }
        }
    ";

    let clauses = super::extract_exported_helper_ensures(source);

    assert_eq!(
        clauses,
        Ok(std::collections::BTreeMap::from([
            ("outer::inner::lemma".into(), "ensures # ! [auto] true".into()),
            ("outer::inner::one".into(), "ensures true".into()),
            ("outer::inner::declared".into(), "returns 1".into()),
            (
                "outer::inner::complete".into(),
                concat!(
                    "ensures { let n = N ; n > 0 } , forall | size : int | size > 0 ==> ",
                    "{ let bytes = size ; match out { Some (n) => n == bytes , None => false } } , ",
                    "f . ensures (out) , if N > 0 { true } else { false } returns make_foo ()",
                )
                .into(),
            ),
            ("outer::Contract::lemma".into(), "ensures true".into()),
            ("outer::<(u8,u8):Contract>::lemma".into(), "ensures true".into()),
        ])),
    );
}

#[test]
fn rejects_unreadable_verus_blocks() {
    for (source, name, line, diagnostic) in [
        ("verus! { pub {} }", "verus", 1, "expected"),
        ("verus! { pub fn (); }", "verus", 1, "expected identifier"),
        ("verus! { impl Missing; }", "verus", 1, "expected"),
        ("verus! { impl MissingAtEnd }", "verus", 1, "expected"),
        (
            "mod before;\n\nverin::verus! {\n    impl MissingAtEnd\n}",
            "verus",
            3,
            "unexpected end of input",
        ),
        (
            "#!/usr/bin/env rust-script\nmod before;\n\nverin::verus_! {\n    pub fn ();\n}",
            "verus_",
            5,
            "expected identifier",
        ),
    ] {
        let error = super::extract_exported_helper_ensures(source).unwrap_err();
        assert!(error.contains(&format!("failed to parse `{name}!` at line {line}:")), "{error}");
        assert!(error.contains(diagnostic), "{error}");
    }
}
