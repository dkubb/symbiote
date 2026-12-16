use std::fs;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use super::{
    VerusPackage, extract_ci_verus_pin, find_verus_dir_with, parse_verus_cli_version,
    plan_verus_feature_sets, read_local_verus_version,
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
    }

    Ok(())
}

#[test]
fn plans_verus_feature_matrix_including_schemars_and_routing_combinations() {
    let base = VerusPackage {
        name: "demo".to_owned(),
        has_serde: false,
        has_schemars: false,
        has_routing: false,
    };
    assert_eq!(plan_verus_feature_sets(&base), vec!["verus"]);

    let schemars_only = VerusPackage { has_schemars: true, ..base.clone() };
    assert_eq!(plan_verus_feature_sets(&schemars_only), vec!["verus", "verus,schemars"]);

    let serde_and_schemars = VerusPackage { has_serde: true, has_schemars: true, ..base.clone() };
    assert_eq!(
        plan_verus_feature_sets(&serde_and_schemars),
        vec!["verus", "verus,serde", "verus,schemars", "verus,serde,schemars"]
    );

    let full = VerusPackage { has_serde: true, has_schemars: true, has_routing: true, ..base };
    assert_eq!(
        plan_verus_feature_sets(&full),
        vec![
            "verus",
            "verus,serde",
            "verus,schemars",
            "verus,serde,schemars",
            "verus,routing",
            "verus,serde,routing",
            "verus,schemars,routing",
            "verus,serde,schemars,routing",
        ]
    );
}
