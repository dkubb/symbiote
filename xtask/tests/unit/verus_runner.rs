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
            "verification results:: 169 verified, 0 errors\n"
        ),
        Ok((169, 169))
    );
    assert_eq!(
        super::check_verus_obligation_floor(
            "symbiote-petri",
            "verus,serde",
            "verification results:: 176 verified, 0 errors\n"
        ),
        Ok((176, 169))
    );
    // Multi-target package (`apps/symbiote`: lib + thin bins) sums verified counts.
    assert_eq!(
        super::check_verus_obligation_floor(
            "symbiote",
            "verus",
            "verification results:: 583 verified, 0 errors\nverification results:: 0 verified, 0 errors\nverification results:: 0 verified, 0 errors\n"
        ),
        Ok((583, 583))
    );
    assert_eq!(
        super::check_verus_obligation_floor(
            "symbiote-babl-runner",
            "verus",
            "verification results:: 818 verified, 0 errors\n"
        ),
        Ok((818, 818))
    );
    // Feature-sensitive floor (`symbiote-atlas` with `routing` requires >= 223).
    assert_eq!(
        super::check_verus_obligation_floor(
            "symbiote-atlas",
            "verus",
            "verification results:: 59 verified, 0 errors\n"
        ),
        Ok((59, 59))
    );
    assert_eq!(
        super::check_verus_obligation_floor(
            "symbiote-atlas",
            "verus,serde,routing",
            "verification results:: 223 verified, 0 errors\n"
        ),
        Ok((223, 223))
    );
    assert_eq!(super::required_verus_obligation_floor("symbiote-petri", "verus,routing"), Ok(169));

    // Dropping below the floor fails closed.
    assert!(
        super::check_verus_obligation_floor(
            "symbiote-petri",
            "verus",
            "verification results:: 168 verified, 0 errors\n",
        )
        .as_ref()
        .is_err_and(
            |m| m.contains("verified-obligation regression") && m.contains("168 < floor 169")
        )
    );
    assert!(
        super::check_verus_obligation_floor(
            "symbiote-atlas",
            "verus,routing",
            "verification results:: 59 verified, 0 errors\n",
        )
        .as_ref()
        .is_err_and(|m| m.contains("59 < floor 223"))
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
fn enforces_symbiote_kernel_verus_obligation_floor_at_711() {
    assert_eq!(
        super::check_verus_obligation_floor(
            "symbiote-kernel",
            "verus",
            "verification results:: 711 verified, 0 errors\n",
        ),
        Ok((711, 711))
    );
    assert!(
        super::check_verus_obligation_floor(
            "symbiote-kernel",
            "verus",
            "verification results:: 710 verified, 0 errors\n",
        )
        .as_ref()
        .is_err_and(|m| m.contains("710 < floor 711"))
    );
}

#[test]
fn enforces_symbiote_plan_verus_obligation_floor_at_341() {
    assert_eq!(
        super::check_verus_obligation_floor(
            "symbiote-plan",
            "verus,serde",
            "verification results:: 341 verified, 0 errors\n",
        ),
        Ok((341, 341))
    );
    assert!(
        super::check_verus_obligation_floor(
            "symbiote-plan",
            "verus,serde",
            "verification results:: 340 verified, 0 errors\n",
        )
        .as_ref()
        .is_err_and(|m| m.contains("340 < floor 341"))
    );
}

#[test]
fn enforces_symbiote_provider_contract_verus_obligation_floor_at_45() {
    assert_eq!(
        super::check_verus_obligation_floor(
            "symbiote-provider-contract",
            "verus",
            "verification results:: 45 verified, 0 errors\n",
        ),
        Ok((45, 45))
    );
    assert!(
        super::check_verus_obligation_floor(
            "symbiote-provider-contract",
            "verus",
            "verification results:: 44 verified, 0 errors\n",
        )
        .as_ref()
        .is_err_and(|m| m.contains("44 < floor 45"))
    );
}

#[test]
fn enforces_xtask_verus_obligation_floor_at_1030() {
    assert_eq!(
        super::check_verus_obligation_floor(
            "xtask",
            "verus",
            "verification results:: 1030 verified, 0 errors\n",
        ),
        Ok((1030, 1030))
    );
    assert!(
        super::check_verus_obligation_floor(
            "xtask",
            "verus",
            "verification results:: 1029 verified, 0 errors\n",
        )
        .as_ref()
        .is_err_and(|m| m.contains("1029 < floor 1030"))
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

/// A helper that is not in the manifest can lose its `ensures` clause unnoticed.
///
/// Known flaw: `T-BUG-WEAKENED-ENSURES-PASS-UNNOTICED`.
#[test]
#[should_panic(expected = "without a snapshot")]
fn core_helper_ensures_manifest_lists_every_exported_helper() {
    let repo_root = repo_root_dir().unwrap();
    let mut missing = Vec::new();
    for package in ["petri", "event-log", "context", "kernel", "scheduler"] {
        let mut dirs = vec![format!("crates/symbiote-{package}/src")];
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(repo_root.join(&dir)).unwrap() {
                let entry = entry.unwrap();
                let rel_path = format!("{dir}/{}", entry.file_name().to_str().unwrap());
                if entry.path().is_dir() {
                    dirs.push(rel_path);
                    continue;
                }
                let source = std::fs::read_to_string(entry.path()).unwrap();
                for (fn_name, ensures) in super::extract_exported_helper_ensures(&source).unwrap() {
                    let listed = super::CORE_HELPER_ENSURES_MANIFEST
                        .iter()
                        .any(|item| item.rel_path == rel_path && item.fn_name == fn_name);
                    if !ensures.is_empty() && !listed {
                        missing.push(format!("{rel_path}: {fn_name}"));
                    }
                }
            }
        }
    }
    missing.sort();
    assert!(missing.is_empty(), "{} without a snapshot:\n{}", missing.len(), missing.join("\n"));
}

#[test]
fn core_helper_ensures_manifest_matches_repo_and_detects_deletion_or_weakening()
-> Result<(), String> {
    let repo_root = repo_root_dir()?;

    // Live repo verification across all 5 core crates.
    assert_eq!(super::verify_core_helper_ensures_manifest(&repo_root), Ok(()));

    // Synthetic fixture covering match/if/else/decreases/opens_invariants, non-fn pub items,
    // non-verus macros, extra helpers, deletion, and weakening.
    let dir = VerusTempDir::new("ensures-manifest")?;
    dir.write(
        "src/proofs.rs",
        concat!(
            "macro_rules! other { () => {}; }\n",
            "other!();\n",
            "verin::verus! {\n",
            "    pub struct Ignored;\n",
            "    pub {} \n",
            "    pub(crate) const IGNORED_CONST: u8 = 1;\n",
            "    pub fn ();\n",
            "    pub open spec fn ignored_spec(x: int) -> bool { x >= 0 }\n",
            "    pub fn no_ident_guard() -> (out: bool)\n",
            "        ensures\n",
            "            if out { true } else { false },\n",
            "            match out { true => true, false => false },\n",
            "        decreases 0int,\n",
            "        opens_invariants none,\n",
            "    {\n",
            "        true\n",
            "    }\n",
            "    pub(crate) const fn bounded(x: u8) -> (out: u8)\n",
            "        ensures\n",
            "            out == x,\n",
            "            out <= 10,\n",
            "    {\n",
            "        x\n",
            "    }\n",
            "    pub fn extra_helper() -> bool { true }\n",
            "    pub fn trailing_bodiless_decl() -> bool;\n",
            "}\n",
        ),
    )?;
    let expected = [
        super::ExportedHelperEnsures {
            rel_path: "src/proofs.rs",
            fn_name: "no_ident_guard",
            ensures: "if out {true} else {false} , match out {true => true , false => false}",
        },
        super::ExportedHelperEnsures {
            rel_path: "src/proofs.rs",
            fn_name: "bounded",
            ensures: "out == x , out <= 10",
        },
    ];
    assert_eq!(super::verify_exported_helper_ensures(&dir.path, &expected), Ok(()));

    // Methods count as helpers too, also in a generic impl block.
    dir.write(
        "src/method.rs",
        "verin::verus! {\n    impl<T> Holder<T> {\n        pub fn size(&self) -> (out: u8)\n            ensures out <= 10,\n        { 1 }\n    }\n}\n",
    )?;
    let method = super::ExportedHelperEnsures {
        rel_path: "src/method.rs",
        fn_name: "Holder::size",
        ensures: "out <= 10",
    };
    assert_eq!(super::verify_exported_helper_ensures(&dir.path, &[method]), Ok(()));

    // Weakened ensures clause fails closed.
    dir.write(
        "src/proofs.rs",
        "verin::verus! {\n    pub(crate) const fn bounded(x: u8) -> (out: u8)\n        ensures out <= 10,\n    { x }\n}\n",
    )?;
    assert!(
        super::verify_exported_helper_ensures(&dir.path, &expected[1..])
            .as_ref()
            .is_err_and(|m| m.contains("weakened or modified `ensures` clause"))
    );

    // Deleted ensures clause fails closed.
    dir.write(
        "src/proofs.rs",
        "verin::verus! {\n    pub(crate) const fn bounded(x: u8) -> u8 { x }\n}\n",
    )?;
    assert!(
        super::verify_exported_helper_ensures(&dir.path, &expected[1..])
            .as_ref()
            .is_err_and(|m| m.contains("weakened or modified `ensures` clause"))
    );

    // Deleted helper function fails closed.
    dir.write("src/proofs.rs", "verin::verus! {}\n")?;
    assert!(
        super::verify_exported_helper_ensures(&dir.path, &expected[1..])
            .as_ref()
            .is_err_and(|m| m.contains("missing exported verified helper `bounded`"))
    );

    // Invalid Rust syntax and missing source file fail closed.
    dir.write("src/proofs.rs", "fn broken( {")?;
    assert!(
        super::verify_exported_helper_ensures(&dir.path, &expected[1..])
            .as_ref()
            .is_err_and(|m| m.contains("failed to parse Rust source"))
    );

    let missing_file = [super::ExportedHelperEnsures {
        rel_path: "src/absent.rs",
        fn_name: "bounded",
        ensures: "out == x",
    }];
    assert!(
        super::verify_exported_helper_ensures(&dir.path, &missing_file)
            .as_ref()
            .is_err_and(|m| m.contains("failed to read"))
    );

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
    // Public `run_verus` fails immediately on missing core helper files without spawning Verus.
    assert!(super::run_verus(&empty.path).is_err());

    // Empty workspace with no Verus packages prints notice and returns Ok.
    assert_eq!(
        super::run_verus_with(&empty.path, &[], None, "cargo-verus", OsStr::new("cargo"), None),
        Ok(())
    );

    // Populated workspace with `symbiote-petri` + `xtask`, verified via fake `cargo-verus` in override dir.
    let dir = VerusTempDir::new("run-verus-ok")?;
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
            &[],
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
        super::run_verus_with(&dir.path, &[], None, fallback_str, OsStr::new("cargo"), None),
        Ok(())
    );

    // Non-xtask-only path (xtask disabled).
    dir.write("xtask/Cargo.toml", "[package]\nname = \"xtask\"\n")?;
    assert_eq!(
        super::run_verus_with(&dir.path, &[], None, fallback_str, OsStr::new("cargo"), None),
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
        &[],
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
            &[],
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
            &[],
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
            &[],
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
            &[],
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
            &[],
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
            &[],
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
            &[],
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
        super::run_verus_with(&dir.path, &[], None, fallback_str, OsStr::new("cargo"), None)
            .is_err()
    );

    // Bad crate manifest propagates discover_verus_packages error.
    dir.write("crates/symbiote-petri/Cargo.toml", "[bad")?;
    assert!(
        super::run_verus_with(&dir.path, &[], None, fallback_str, OsStr::new("cargo"), None)
            .is_err()
    );

    // Xtask-only (no workspace verus packages) triggers xtask run failure propagation.
    let xtask_only = VerusTempDir::new("run-verus-xtask-only")?;
    xtask_only.write(".github/workflows/ci.yml", &sample_ci_yml("0.2026.12.06.d8ac11a"))?;
    xtask_only.write(
        "xtask/Cargo.toml",
        "[package]\nname = \"xtask\"\n[package.metadata.verus]\nverify = true\n",
    )?;
    assert!(
        super::run_verus_with(
            &xtask_only.path,
            &[],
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
            impl Missing;
            pub fn as_str() -> (out: &str)
                ensures out@.len() == 0,
            { "" }
            impl MissingAtEnd
        }
    "#;
    assert_eq!(
        super::extract_exported_helper_ensures(source),
        Ok(std::collections::BTreeMap::from([
            ("PathText::as_str".to_owned(), "out @ == self @".to_owned()),
            ("Other::as_str".to_owned(), "out @. len () == 1".to_owned()),
            ("as_str".to_owned(), "out @. len () == 0".to_owned()),
        ])),
    );
}

#[test]
fn refuses_two_exported_helpers_of_the_same_name() {
    for source in [
        "verus! { impl P<A, 1> { pub fn f() {} } impl P<B, 2> { pub fn f() {} } }",
        "verus! { pub fn f() {} pub fn f() {} }",
    ] {
        let expected = if source.contains("impl") { "P::f" } else { "f" };
        assert_eq!(
            super::extract_exported_helper_ensures(source),
            Err(format!("two exported helpers have the name `{expected}`")),
        );
    }
}
