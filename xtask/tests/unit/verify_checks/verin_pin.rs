use super::*;

#[test]
fn parses_single_and_multiline_verus_manifest_features() -> Result<(), String> {
    let toml = r#"
[package]
name = "symbiote-sim"

[package.metadata.verus]
verify = true # enabled

[features]
default = []
verus = [
    "verin/verus",
    # forwarded workspace crates
    "symbiote-petri/verus",
    "petri_alias?/verus",
    "dep:vstd",
]

[dependencies]
symbiote-petri = { path = "../symbiote-petri", default-features = false }
petri_alias = { package = "symbiote-atlas", path = "../symbiote-atlas", optional = true }

[dev-dependencies]
symbiote-kernel = { path = "../symbiote-kernel" }
"#;
    let parsed = parse_crate_verus_manifest(toml, &toml::Table::new())?;
    assert_eq!(parsed.package_name, "symbiote-sim");
    assert!(parsed.verus_verified);
    assert_eq!(
        parsed.verus_candidate_deps,
        vec![
            ("petri_alias".to_owned(), "symbiote-atlas".to_owned(), false),
            ("symbiote-petri".to_owned(), "symbiote-petri".to_owned(), false),
        ]
    );
    assert_eq!(
        parsed.verus_feature_entries,
        Some(vec![
            "verin/verus".to_owned(),
            "symbiote-petri/verus".to_owned(),
            "petri_alias?/verus".to_owned(),
            "dep:vstd".to_owned(),
        ])
    );

    let dotted = r#"
package.name = "symbiote-dotted"
package.metadata.verus.verify = true
features.verus = ["ctx/verus"]
dependencies.ctx.package = "symbiote-context"
[target.'cfg(unix)'.dependencies]
petri = { package = "symbiote-petri", path = "../symbiote-petri" }
"#;
    let parsed_dotted = parse_crate_verus_manifest(dotted, &toml::Table::new())?;
    assert_eq!(parsed_dotted.package_name, "symbiote-dotted");
    assert!(parsed_dotted.verus_verified);
    assert_eq!(
        parsed_dotted.verus_candidate_deps,
        vec![
            ("ctx".to_owned(), "symbiote-context".to_owned(), false),
            ("petri".to_owned(), "symbiote-petri".to_owned(), false),
        ]
    );
    assert!(parse_crate_verus_manifest("[package\nname = \"bad\"\n", &toml::Table::new()).is_err());
    Ok(())
}

#[test]
fn verus_feature_forwarding_enforces_cross_crate_forwarding() -> Result<(), String> {
    let dir = TempDir::new("verus-forwarding")?;
    dir.write("Cargo.toml", "[workspace]\nmembers = [\"crates/*\", \"apps/*\"]\n")?;
    dir.write(
            "crates/symbiote-petri/Cargo.toml",
            "[package]\nname = \"symbiote-petri\"\n[package.metadata.verus]\nverify = true\n[features]\nverus = [\"verin/verus\", \"dep:vstd\"]\n",
        )?;
    dir.write(
            "crates/symbiote-unverified/Cargo.toml",
            "[package]\nname = \"symbiote-unverified\"\n[dependencies]\nsymbiote-petri = { path = \"../symbiote-petri\" }\n",
        )?;
    dir.write(
            "crates/symbiote-atlas/Cargo.toml",
            "[package]\nname = \"symbiote-atlas\"\n[package.metadata.verus]\nverify = true\n[features]\nverus = [\n    \"verin/verus\",\n    \"symbiote-petri/verus\",\n    \"dep:vstd\",\n]\n[dependencies]\nsymbiote-petri = { path = \"../symbiote-petri\" }\nsymbiote-unverified = { path = \"../symbiote-unverified\" }\n[dev-dependencies]\nsymbiote-extra = { path = \"../symbiote-extra\" }\n",
        )?;
    dir.write(
            "crates/symbiote-extra/Cargo.toml",
            "[package]\nname = \"symbiote-extra\"\n[package.metadata.verus]\nverify = true\n[features]\nverus = [\"verin/verus\"]\n",
        )?;
    assert_eq!(check_verus_feature_forwarding(&dir.path), Ok(()));

    // Removing `"symbiote-petri/verus"` from a verified downstream crate must fail.
    dir.write(
            "crates/symbiote-atlas/Cargo.toml",
            "[package]\nname = \"symbiote-atlas\"\n[package.metadata.verus]\nverify = true\n[features]\nverus = [\"verin/verus\", \"dep:vstd\"]\n[dependencies]\nsymbiote-petri = { path = \"../symbiote-petri\" }\n",
        )?;
    assert!(check_verus_feature_forwarding(&dir.path).is_err());

    // Missing `[features] verus` altogether must also fail.
    dir.write(
            "crates/symbiote-atlas/Cargo.toml",
            "[package]\nname = \"symbiote-atlas\"\n[package.metadata.verus]\nverify = true\n[dependencies]\nsymbiote-petri = { path = \"../symbiote-petri\" }\n",
        )?;
    assert!(check_verus_feature_forwarding(&dir.path).is_err());

    // Optional weak forwarding (`?/verus`) and renamed dependencies are accepted when present.
    dir.write(
            "crates/symbiote-atlas/Cargo.toml",
            "[package]\nname = \"symbiote-atlas\"\n[package.metadata.verus]\nverify = true\n[features]\nverus = [\"petri?/verus\"]\n[dependencies]\npetri = { package = \"symbiote-petri\", path = \"../symbiote-petri\", optional = true }\n",
        )?;
    assert_eq!(check_verus_feature_forwarding(&dir.path), Ok(()));

    // Workspace-inherited renamed `symbiote-*` and `verin` dependencies must also forward `/verus`.
    dir.write(
            "Cargo.toml",
            "[workspace]\nmembers = [\"crates/*\", \"apps/*\"]\n[workspace.dependencies]\nverin_ws = { package = \"verin\", version = \"0.0.0\" }\npetri_ws = { package = \"symbiote-petri\", path = \"crates/symbiote-petri\" }\n",
        )?;
    dir.write(
            "crates/symbiote-atlas/Cargo.toml",
            "[package]\nname = \"symbiote-atlas\"\n[package.metadata.verus]\nverify = true\n[features]\nverus = [\"verin_ws/verus\"]\n[dependencies]\nverin_ws = { workspace = true }\npetri_ws = { workspace = true }\n",
        )?;
    assert!(check_verus_feature_forwarding(&dir.path).is_err());

    dir.write(
            "crates/symbiote-atlas/Cargo.toml",
            "[package]\nname = \"symbiote-atlas\"\n[package.metadata.verus]\nverify = true\n[features]\nverus = [\"petri_ws/verus\"]\n[dependencies]\nverin_ws = { workspace = true }\npetri_ws = { workspace = true }\n",
        )?;
    assert!(check_verus_feature_forwarding(&dir.path).is_err());

    dir.write(
            "crates/symbiote-atlas/Cargo.toml",
            "[package]\nname = \"symbiote-atlas\"\n[package.metadata.verus]\nverify = true\n[features]\nverus = [\"verin_ws/verus\", \"petri_ws/verus\"]\n[dependencies]\nverin_ws = { workspace = true }\npetri_ws = { workspace = true }\n",
        )?;
    assert_eq!(check_verus_feature_forwarding(&dir.path), Ok(()));

    Ok(())
}

#[test]
fn verus_feature_forwarding_ignores_differing_directory_basename() -> Result<(), String> {
    let dir = TempDir::new("verus-forwarding-dir-mismatch")?;
    dir.write(
            "Cargo.toml",
            "[workspace]\nmembers = [\"crates/*\"]\n[workspace.dependencies]\nsymbiote-petri = { path = \"crates/symbiote-storage\" }\n",
        )?;
    dir.write(
            "crates/symbiote-storage/Cargo.toml",
            "[package]\nname = \"symbiote-petri\"\n[package.metadata.verus]\nverify = true\n[features]\nverus = [\"verin/verus\"]\n",
        )?;

    // Workspace-inherited dependency whose directory basename differs from package name.
    dir.write(
            "crates/symbiote-atlas/Cargo.toml",
            "[package]\nname = \"symbiote-atlas\"\n[package.metadata.verus]\nverify = true\n[features]\nverus = [\"verin/verus\"]\n[dependencies]\nsymbiote-petri = { workspace = true }\n",
        )?;
    let ws_err = check_verus_feature_forwarding(&dir.path)
        .err()
        .ok_or_else(|| "expected missing forwarding failure for workspace dep".to_owned())?;
    assert!(ws_err.contains("symbiote-petri/verus"), "unexpected error: {ws_err}");

    // Direct path dependency whose directory basename differs from package name.
    dir.write(
            "crates/symbiote-atlas/Cargo.toml",
            "[package]\nname = \"symbiote-atlas\"\n[package.metadata.verus]\nverify = true\n[features]\nverus = [\"verin/verus\"]\n[dependencies]\nsymbiote-petri = { path = \"../symbiote-storage\" }\n",
        )?;
    let path_err = check_verus_feature_forwarding(&dir.path)
        .err()
        .ok_or_else(|| "expected missing forwarding failure for path dep".to_owned())?;
    assert!(path_err.contains("symbiote-petri/verus"), "unexpected error: {path_err}");

    dir.write(
            "crates/symbiote-atlas/Cargo.toml",
            "[package]\nname = \"symbiote-atlas\"\n[package.metadata.verus]\nverify = true\n[features]\nverus = [\"verin/verus\", \"symbiote-petri/verus\"]\n[dependencies]\nsymbiote-petri = { workspace = true }\n",
        )?;
    assert_eq!(check_verus_feature_forwarding(&dir.path), Ok(()));
    Ok(())
}

#[test]
fn verus_feature_forwarding_enforces_full_verin_package_family() -> Result<(), String> {
    let dir = TempDir::new("verus-forwarding-verin-family")?;
    dir.write("Cargo.toml", "[workspace]\nmembers = [\"crates/*\", \"apps/*\"]\n")?;

    for (label, dep_line, expected_feature) in [
        (
            "verin-core without .git suffix",
            "verin-core = { git = \"https://github.com/dkubb/verin\", branch = \"main\" }",
            "verin-core/verus",
        ),
        (
            "verin-macros local path",
            "verin-macros = { path = \"../verin-macros\" }",
            "verin-macros/verus",
        ),
        (
            "renamed verin-macros-impl",
            "vmi = { package = \"verin-macros-impl\", path = \"../verin-macros-impl\" }",
            "vmi/verus",
        ),
        (
            "custom alias from dkubb/verin git url without .git",
            "v_custom = { git = \"https://github.com/dkubb/verin\" }",
            "v_custom/verus",
        ),
    ] {
        dir.write(
                "crates/symbiote-petri/Cargo.toml",
                &format!(
                    "[package]\nname = \"symbiote-petri\"\n[package.metadata.verus]\nverify = true\n[features]\nverus = [\"verin/verus\"]\n[dependencies]\nverin = {{ version = \"0.0.0\" }}\n{dep_line}\n"
                ),
            )?;
        let err = check_verus_feature_forwarding(&dir.path)
            .err()
            .ok_or_else(|| format!("expected forwarding error for `{label}`"))?;
        assert!(
            err.contains(expected_feature),
            "case `{label}` expected `{expected_feature}`, got: {err}"
        );

        dir.write(
                "crates/symbiote-petri/Cargo.toml",
                &format!(
                    "[package]\nname = \"symbiote-petri\"\n[package.metadata.verus]\nverify = true\n[features]\nverus = [\"verin/verus\", \"{expected_feature}\"]\n[dependencies]\nverin = {{ version = \"0.0.0\" }}\n{dep_line}\n"
                ),
            )?;
        assert_eq!(
            check_verus_feature_forwarding(&dir.path),
            Ok(()),
            "case `{label}` should pass once `{expected_feature}` is forwarded"
        );
    }

    Ok(())
}

#[test]
fn verin_pin_parity_enforces_root_xtask_members_and_docs() -> Result<(), String> {
    const REV: &str = "125026ed390ff25d6d20344377719a699ed61cb8";
    const OTHER_REV: &str = "125026ed390ff25d6d20344377719a699ed61cb9";
    let root_ok = format!(
        "[workspace]\nmembers = [\"crates/*\", \"apps/*\"]\nexclude = [\"xtask\", \".tools\"]\n\n[workspace.dependencies]\nverin = {{ git = \"https://github.com/dkubb/verin.git\", rev = \"{REV}\", default-features = false }}\n"
    );
    let xtask_ok = format!(
        "[package]\nname = \"xtask\"\n[dependencies]\nverin = {{ git = \"https://github.com/dkubb/verin.git\", rev = \"{REV}\", default-features = false }}\n"
    );
    let crate_ok = "[package]\nname = \"symbiote-petri\"\n[dependencies]\nverin = { workspace = true, features = [\"serde\"] }\n";
    let docs_ok = format!("# Verification\n\n- `https://github.com/dkubb/verin.git` rev `{REV}`\n");

    let dir = TempDir::new("verin-pin-parity")?;
    dir.write("Cargo.toml", &root_ok)?;
    dir.write("xtask/Cargo.toml", &xtask_ok)?;
    dir.write("crates/symbiote-petri/Cargo.toml", crate_ok)?;
    dir.write(
        "apps/symbiote/Cargo.toml",
        "[package]\nname = \"symbiote\"\n[dependencies]\nverin = { workspace = true }\n",
    )?;
    dir.write("docs/verification.md", &docs_ok)?;
    dir.write("docs/verin-feature-requests.md", &docs_ok)?;
    dir.write("Cargo.lock", &sample_verin_lockfile(REV))?;
    dir.write("xtask/Cargo.lock", &sample_verin_lockfile(REV))?;
    assert_eq!(super::check_verin_pin_parity(&dir.path), Ok(()));

    // 7-char short SHA prefix alone in docs/verification.md must NOT pass.
    dir.write(
        "docs/verification.md",
        "# Verification\n\n- `https://github.com/dkubb/verin.git` rev `125026e`\n",
    )?;
    let short_doc_err = super::check_verin_pin_parity(&dir.path)
        .err()
        .ok_or_else(|| "expected short SHA in docs/verification.md to fail".to_owned())?;
    assert!(
        short_doc_err.contains("exact pinned `verin` rev"),
        "unexpected error: {short_doc_err}"
    );

    // 40-char SHA sharing the 7-char prefix but differing at the end must NOT pass.
    dir.write(
        "docs/verification.md",
        &format!("# Verification\n\n- `https://github.com/dkubb/verin.git` rev `{OTHER_REV}`\n"),
    )?;
    assert!(super::check_verin_pin_parity(&dir.path).is_err());

    // Legacy `.tools/verin-pin` in docs must fail even if URL and rev are present.
    dir.write(
        "docs/verification.md",
        &format!(
            "# Verification\n\n- `.tools/verin-pin` `https://github.com/dkubb/verin.git` `{REV}`\n"
        ),
    )?;
    assert!(super::check_verin_pin_parity(&dir.path).is_err());
    dir.write("docs/verification.md", &docs_ok)?;

    // Mismatched xtask rev or extra Verin family dependency in xtask must fail.
    for (bad_xtask, expected_err) in [
        (
            format!(
                "[package]\nname = \"xtask\"\n[dependencies]\nverin = {{ git = \"https://github.com/dkubb/verin.git\", rev = \"{OTHER_REV}\", default-features = false }}\n"
            ),
            "pins `verin` rev",
        ),
        (
            format!(
                "[package]\nname = \"xtask\"\n[dependencies]\nverin = {{ git = \"https://github.com/dkubb/verin.git\", rev = \"{REV}\", default-features = false }}\nverin-core = {{ git = \"https://github.com/dkubb/verin\", branch = \"main\" }}\n"
            ),
            "duplicate `verin` dependency `verin-core`",
        ),
    ] {
        dir.write("xtask/Cargo.toml", &bad_xtask)?;
        let err = super::check_verin_pin_parity(&dir.path)
            .err()
            .ok_or_else(|| format!("expected failure for xtask manifest:\n{bad_xtask}"))?;
        assert!(
            err.contains(expected_err),
            "expected error containing `{expected_err}`, got: {err}"
        );
    }
    dir.write("xtask/Cargo.toml", &xtask_ok)?;

    // Duplicate inline pin or renamed package in a workspace crate must fail.
    for bad_member in [
            format!(
                "[package]\nname = \"symbiote-petri\"\n[dependencies]\nverin = {{ git = \"https://github.com/dkubb/verin.git\", rev = \"{REV}\", default-features = false }}\n"
            ),
            "[package]\nname = \"symbiote-petri\"\n[dependencies]\nverin = { path = \"../../../symbiote-2026-dec/.tools/verin-pin\", default-features = false }\n".to_owned(),
            "[package]\nname = \"symbiote-petri\"\n[dependencies]\nv = { package = \"verin\", workspace = true }\n".to_owned(),
            "[package]\nname = \"symbiote-petri\"\n[dependencies]\nverin = { workspace = true, default-features = true }\n".to_owned(),
            "[package]\nname = \"symbiote-petri\"\n[dependencies]\nverin = { workspace = true }\nverin-core = { git = \"https://github.com/dkubb/verin\", branch = \"main\" }\n".to_owned(),
            "[package]\nname = \"symbiote-petri\"\n[dependencies]\nverin = { workspace = true }\nverin-core = { path = \"../local-verin-core\" }\n".to_owned(),
            "[package]\nname = \"symbiote-petri\"\n[dependencies]\nverin = { workspace = true }\nvm = { package = \"verin-macros\", path = \"../local-verin-macros\" }\n".to_owned(),
            "[package]\nname = \"symbiote-petri\"\n[dependencies]\nverin = { workspace = true }\nvmi = { package = \"verin-macros-impl\", git = \"https://github.com/dkubb/verin\" }\n".to_owned(),
        ] {
            dir.write("crates/symbiote-petri/Cargo.toml", &bad_member)?;
            assert!(
                super::check_verin_pin_parity(&dir.path).is_err(),
                "expected failure for member manifest:\n{bad_member}"
            );
        }
    dir.write("crates/symbiote-petri/Cargo.toml", crate_ok)?;

    // Legacy marker in root Cargo.toml or branch/default-features violations must fail
    // with their specific diagnostic rather than an incidental mismatch.
    for (bad_root, expected_err) in [
        (
            format!(
                "[workspace]\nmembers = [\"crates/*\", \"apps/*\"]\nexclude = [\"xtask\", \".tools/verin-pin\"]\n[workspace.dependencies]\nverin = {{ git = \"https://github.com/dkubb/verin.git\", rev = \"{REV}\", default-features = false }}\n"
            ),
            "forbidden legacy path marker",
        ),
        (
            format!(
                "[workspace]\nmembers = [\"crates/*\", \"apps/*\"]\n[workspace.dependencies]\nverin = {{ git = \"https://github.com/dkubb/verin.git\", rev = \"{REV}\", branch = \"main\", default-features = false }}\n"
            ),
            "must not set `branch`",
        ),
        (
            format!(
                "[workspace]\nmembers = [\"crates/*\", \"apps/*\"]\n[workspace.dependencies]\nverin = {{ git = \"https://github.com/dkubb/verin.git\", rev = \"{REV}\" }}\n"
            ),
            "default-features = false",
        ),
        (
            format!(
                "[workspace]\nmembers = [\"crates/*\", \"apps/*\"]\n[workspace.dependencies]\nverin = {{ git = \"https://github.com/dkubb/verin.git\", rev = \"{REV}\", default-features = false }}\nverin-core = {{ git = \"https://github.com/dkubb/verin\", branch = \"main\" }}\n"
            ),
            "duplicate `verin` workspace dependency `verin-core`",
        ),
    ] {
        dir.write("Cargo.toml", &bad_root)?;
        let err = super::check_verin_pin_parity(&dir.path)
            .err()
            .ok_or_else(|| format!("expected failure for root manifest:\n{bad_root}"))?;
        assert!(
            err.contains(expected_err),
            "expected error containing `{expected_err}` for root manifest:\n{bad_root}\ngot: {err}"
        );
    }

    // Short SHA must fail specifically on 40-char SHA validation even when root,
    // xtask, and docs all agree on the same short SHA.
    dir.write(
            "Cargo.toml",
            "[workspace]\nmembers = [\"crates/*\", \"apps/*\"]\n[workspace.dependencies]\nverin = { git = \"https://github.com/dkubb/verin.git\", rev = \"125026e\", default-features = false }\n",
        )?;
    dir.write(
            "xtask/Cargo.toml",
            "[package]\nname = \"xtask\"\n[dependencies]\nverin = { git = \"https://github.com/dkubb/verin.git\", rev = \"125026e\", default-features = false }\n",
        )?;
    dir.write(
        "docs/verification.md",
        "# Verification\n\n- `https://github.com/dkubb/verin.git` rev `125026e`\n",
    )?;
    dir.write(
        "docs/verin-feature-requests.md",
        "# Requests\n\n- `https://github.com/dkubb/verin.git` rev `125026e`\n",
    )?;
    dir.write("Cargo.lock", &sample_verin_lockfile("125026e"))?;
    dir.write("xtask/Cargo.lock", &sample_verin_lockfile("125026e"))?;
    let short_err = super::check_verin_pin_parity(&dir.path)
        .err()
        .ok_or_else(|| "expected short SHA to fail 40-char validation".to_owned())?;
    assert!(
        short_err.contains("must be a 40-char lowercase git SHA"),
        "expected 40-char SHA validation error, got: {short_err}"
    );

    Ok(())
}

#[test]
fn verin_pin_parity_rejects_cargo_patch_and_replace_overrides() -> Result<(), String> {
    const REV: &str = "125026ed390ff25d6d20344377719a699ed61cb8";
    let root_ok = format!(
        "[workspace]\nmembers = [\"crates/*\"]\nexclude = [\"xtask\"]\n\n[workspace.dependencies]\nverin = {{ git = \"https://github.com/dkubb/verin.git\", rev = \"{REV}\", default-features = false }}\n"
    );
    let xtask_ok = format!(
        "[package]\nname = \"xtask\"\n[dependencies]\nverin = {{ git = \"https://github.com/dkubb/verin.git\", rev = \"{REV}\", default-features = false }}\n"
    );

    let dir = TempDir::new("verin-pin-patch-overrides")?;
    dir.write("Cargo.toml", &root_ok)?;
    dir.write("xtask/Cargo.toml", &xtask_ok)?;
    dir.write(
        "crates/symbiote-petri/Cargo.toml",
        "[package]\nname = \"symbiote-petri\"\n[dependencies]\nverin = { workspace = true }\n",
    )?;
    dir.write(
        "docs/verification.md",
        &format!("# Verification\n\n- `https://github.com/dkubb/verin.git` rev `{REV}`\n"),
    )?;
    dir.write(
        "docs/verin-feature-requests.md",
        &format!("# Requests\n\n- `https://github.com/dkubb/verin.git` rev `{REV}`\n"),
    )?;
    dir.write("Cargo.lock", &sample_verin_lockfile(REV))?;
    dir.write("xtask/Cargo.lock", &sample_verin_lockfile(REV))?;
    assert_eq!(super::check_verin_pin_parity(&dir.path), Ok(()));

    // Unrelated `[patch.crates-io]` override must still be allowed.
    dir.write(
        "Cargo.toml",
        &format!("{root_ok}\n[patch.crates-io]\nserde = {{ path = \"../local-serde\" }}\n"),
    )?;
    assert_eq!(super::check_verin_pin_parity(&dir.path), Ok(()));

    for (label, patch_block, expected_err) in [
        (
            "root patch on canonical verin git url",
            "[patch.\"https://github.com/dkubb/verin.git\"]\nverin = { path = \"../vs-next\" }\n",
            "forbids `[patch.",
        ),
        (
            "root patch on verin git url without .git",
            "[patch.\"https://github.com/dkubb/verin\"]\nverin-core = { path = \"../vs-next/crates/verin-core\" }\n",
            "forbids `[patch.",
        ),
        (
            "root patch.crates-io targeting verin-core",
            "[patch.crates-io]\nverin-core = { path = \"../vs-next/crates/verin-core\" }\n",
            "forbids `[patch.",
        ),
        (
            "root patch.crates-io renamed verin-macros",
            "[patch.crates-io]\nvm = { package = \"verin-macros\", path = \"../local\" }\n",
            "forbids `[patch.",
        ),
        (
            "root patch.crates-io redirecting to dkubb/verin branch",
            "[patch.crates-io]\nfoo = { git = \"https://github.com/dkubb/verin\", branch = \"main\" }\n",
            "forbids `[patch.",
        ),
        (
            "root legacy replace targeting verin",
            "[replace]\n\"verin:0.0.0\" = { path = \"../vs-next\" }\n",
            "forbids `[replace]`",
        ),
    ] {
        dir.write("Cargo.toml", &format!("{root_ok}\n{patch_block}"))?;
        let err = super::check_verin_pin_parity(&dir.path)
            .err()
            .ok_or_else(|| format!("expected override failure for `{label}`"))?;
        assert!(err.contains(expected_err), "case `{label}` expected `{expected_err}`, got: {err}");
    }
    dir.write("Cargo.toml", &root_ok)?;

    // xtask `[patch]` targeting Verin must also fail.
    dir.write(
            "xtask/Cargo.toml",
            &format!(
                "{xtask_ok}\n[patch.\"https://github.com/dkubb/verin.git\"]\nverin = {{ path = \"../vs-next\" }}\n"
            ),
        )?;
    let xtask_err = super::check_verin_pin_parity(&dir.path)
        .err()
        .ok_or_else(|| "expected xtask patch override to fail".to_owned())?;
    assert!(xtask_err.contains("forbids `[patch."), "unexpected error: {xtask_err}");
    Ok(())
}

#[test]
fn verin_pin_parity_verifies_root_and_xtask_lockfiles() -> Result<(), String> {
    const REV: &str = "125026ed390ff25d6d20344377719a699ed61cb8";
    const OTHER_REV: &str = "125026ed390ff25d6d20344377719a699ed61cb9";
    let root_ok = format!(
        "[workspace]\nmembers = [\"crates/*\"]\nexclude = [\"xtask\"]\n\n[workspace.dependencies]\nverin = {{ git = \"https://github.com/dkubb/verin.git\", rev = \"{REV}\", default-features = false }}\n"
    );
    let xtask_ok = format!(
        "[package]\nname = \"xtask\"\n[dependencies]\nverin = {{ git = \"https://github.com/dkubb/verin.git\", rev = \"{REV}\", default-features = false }}\n"
    );
    let lock_ok = sample_verin_lockfile(REV);

    let dir = TempDir::new("verin-pin-lockfiles")?;
    dir.write("Cargo.toml", &root_ok)?;
    dir.write("xtask/Cargo.toml", &xtask_ok)?;
    dir.write(
        "crates/symbiote-petri/Cargo.toml",
        "[package]\nname = \"symbiote-petri\"\n[dependencies]\nverin = { workspace = true }\n",
    )?;
    dir.write(
        "docs/verification.md",
        &format!("# Verification\n\n- `https://github.com/dkubb/verin.git` rev `{REV}`\n"),
    )?;
    dir.write(
        "docs/verin-feature-requests.md",
        &format!("# Requests\n\n- `https://github.com/dkubb/verin.git` rev `{REV}`\n"),
    )?;
    dir.write("Cargo.lock", &lock_ok)?;
    dir.write("xtask/Cargo.lock", &lock_ok)?;
    assert_eq!(super::check_verin_pin_parity(&dir.path), Ok(()));

    for lock_rel in ["Cargo.lock", "xtask/Cargo.lock"] {
        for (label, bad_lock, expected_err) in [
            (
                "local path without source",
                "version = 4\n\n[[package]]\nname = \"verin\"\nversion = \"0.0.0\"\n".to_owned(),
                "local path / missing source",
            ),
            ("drifted rev", sample_verin_lockfile(OTHER_REV), "instead of"),
            (
                "branch source instead of rev",
                format!(
                    "version = 4\n\n[[package]]\nname = \"verin\"\nversion = \"0.0.0\"\nsource = \"git+https://github.com/dkubb/verin.git?branch=main#{REV}\"\n"
                ),
                "instead of",
            ),
            (
                "url missing .git suffix",
                format!(
                    "version = 4\n\n[[package]]\nname = \"verin\"\nversion = \"0.0.0\"\nsource = \"git+https://github.com/dkubb/verin?rev={REV}#{REV}\"\n"
                ),
                "instead of",
            ),
            (
                "extra verin-core from local path",
                format!("{lock_ok}\n[[package]]\nname = \"verin-core\"\nversion = \"0.0.1\"\n"),
                "resolves `verin-core`",
            ),
            (
                "missing verin entry",
                "version = 4\n\n[[package]]\nname = \"serde\"\nversion = \"1.0.0\"\n".to_owned(),
                "does not contain a resolved `verin` package entry",
            ),
        ] {
            dir.write(lock_rel, &bad_lock)?;
            let err = super::check_verin_pin_parity(&dir.path)
                .err()
                .ok_or_else(|| format!("expected `{lock_rel}` failure for `{label}`"))?;
            assert!(
                err.contains(expected_err),
                "`{lock_rel}` case `{label}` expected `{expected_err}`, got: {err}"
            );
        }
        dir.write(lock_rel, &lock_ok)?;
    }

    // Missing lockfile itself must fail closed.
    fs::remove_file(dir.path.join("xtask/Cargo.lock"))
        .map_err(|err| format!("failed to remove xtask/Cargo.lock: {err}"))?;
    let missing_err = super::check_verin_pin_parity(&dir.path)
        .err()
        .ok_or_else(|| "expected missing xtask/Cargo.lock to fail".to_owned())?;
    assert!(missing_err.contains("xtask/Cargo.lock"), "unexpected error: {missing_err}");
    Ok(())
}

#[test]
fn verin_pin_parity_validates_both_docs_independently() -> Result<(), String> {
    const REV: &str = "125026ed390ff25d6d20344377719a699ed61cb8";
    const OTHER_REV: &str = "125026ed390ff25d6d20344377719a699ed61cb9";
    let root_ok = format!(
        "[workspace]\nmembers = [\"crates/*\"]\nexclude = [\"xtask\"]\n\n[workspace.dependencies]\nverin = {{ git = \"https://github.com/dkubb/verin.git\", rev = \"{REV}\", default-features = false }}\n"
    );
    let xtask_ok = format!(
        "[package]\nname = \"xtask\"\n[dependencies]\nverin = {{ git = \"https://github.com/dkubb/verin.git\", rev = \"{REV}\", default-features = false }}\n"
    );
    let doc_ok = format!("# Pin\n\n- `https://github.com/dkubb/verin.git` rev `{REV}`\n");

    let dir = TempDir::new("verin-pin-docs-independent")?;
    dir.write("Cargo.toml", &root_ok)?;
    dir.write("xtask/Cargo.toml", &xtask_ok)?;
    dir.write(
        "crates/symbiote-petri/Cargo.toml",
        "[package]\nname = \"symbiote-petri\"\n[dependencies]\nverin = { workspace = true }\n",
    )?;
    dir.write("Cargo.lock", &sample_verin_lockfile(REV))?;
    dir.write("xtask/Cargo.lock", &sample_verin_lockfile(REV))?;
    dir.write("docs/verification.md", &doc_ok)?;
    dir.write("docs/verin-feature-requests.md", &doc_ok)?;
    assert_eq!(super::check_verin_pin_parity(&dir.path), Ok(()));

    for doc_rel in ["docs/verification.md", "docs/verin-feature-requests.md"] {
        for (label, bad_doc, expected_err) in [
            (
                "stale 40-char rev",
                format!("# Pin\n\n- `https://github.com/dkubb/verin.git` rev `{OTHER_REV}`\n"),
                "exact pinned `verin` rev",
            ),
            (
                "missing rev",
                "# Pin\n\n- `https://github.com/dkubb/verin.git`\n".to_owned(),
                "exact pinned `verin` rev",
            ),
            (
                "missing git url",
                format!("# Pin\n\n- rev `{REV}`\n"),
                "must reference `https://github.com/dkubb/verin.git`",
            ),
            (
                "legacy .tools/verin-pin marker",
                format!(
                    "# Pin\n\n- `.tools/verin-pin` `https://github.com/dkubb/verin.git` `{REV}`\n"
                ),
                "legacy `.tools/verin-pin`",
            ),
        ] {
            dir.write(doc_rel, &bad_doc)?;
            let err = super::check_verin_pin_parity(&dir.path)
                .err()
                .ok_or_else(|| format!("expected `{doc_rel}` failure for `{label}`"))?;
            assert!(
                err.contains(doc_rel) && err.contains(expected_err),
                "`{doc_rel}` case `{label}` expected `{doc_rel}` and `{expected_err}`, got: {err}"
            );
        }

        fs::remove_file(dir.path.join(doc_rel))
            .map_err(|err| format!("failed to remove `{doc_rel}`: {err}"))?;
        let missing_err = super::check_verin_pin_parity(&dir.path)
            .err()
            .ok_or_else(|| format!("expected missing `{doc_rel}` to fail"))?;
        assert!(
            missing_err.contains(doc_rel),
            "missing `{doc_rel}` error should name file, got: {missing_err}"
        );

        dir.write(doc_rel, &doc_ok)?;
        assert_eq!(super::check_verin_pin_parity(&dir.path), Ok(()));
    }

    Ok(())
}

#[test]
fn verin_pin_and_forwarding_cover_all_manifest_target_override_and_lockfile_edges()
-> Result<(), String> {
    const REV: &str = "125026ed390ff25d6d20344377719a699ed61cb8";

    // 1. `check_verus_feature_forwarding` edge cases: missing/bad root, bad members,
    //    xtask already included in workspace members, non-table dep, missing workspace dep,
    //    workspace dep with verin git url, non-table [target] entry, missing [package] name,
    //    and invalid UTF-8 / invalid TOML member manifest.
    let fwd_missing = TempDir::new("verus-fwd-missing")?;
    assert!(check_verus_feature_forwarding(&fwd_missing.path).is_err());

    let fwd_bad_root = TempDir::new("verus-fwd-bad-root")?;
    fwd_bad_root.write("Cargo.toml", "bad = = =")?;
    assert!(check_verus_feature_forwarding(&fwd_bad_root.path).is_err());
    fwd_bad_root.write("Cargo.toml", "[workspace]\nmembers = [\"../escape\"]\n")?;
    assert!(check_verus_feature_forwarding(&fwd_bad_root.path).is_err());

    let fwd = TempDir::new("verus-fwd-edges")?;
    fwd.write(
        "Cargo.toml",
        concat!(
            "[workspace]\nmembers = [\"crates/*\", \"xtask\"]\n",
            "[workspace.dependencies]\n",
            "v_git = { git = \"https://github.com/dkubb/verin.git\" }\n",
            "plain = \"1.0\"\n",
        ),
    )?;
    fwd.write(
        "xtask/Cargo.toml",
        concat!(
            "[package]\nname = \"xtask\"\n",
            "[package.metadata.verus]\nverify = true\n",
            "[features]\nverus = [\"v_git/verus\"]\n",
            "[dependencies]\n",
            "serde = \"1.0\"\n",
            "plain = { workspace = true }\n",
            "missing_ws = { workspace = true }\n",
            "v_git = { workspace = true }\n",
            "[target]\nbad = 1\n",
        ),
    )?;
    assert_eq!(check_verus_feature_forwarding(&fwd.path), Ok(()));

    fwd.write("crates/bad/Cargo.toml", "[package]\n")?;
    assert!(check_verus_feature_forwarding(&fwd.path).is_err());
    fwd.write_bytes("crates/bad/Cargo.toml", &[0xff])?;
    assert!(check_verus_feature_forwarding(&fwd.path).is_err());

    // 2. `check_verin_pin_parity` error & target-table matrix.
    let pin_empty = TempDir::new("verin-pin-empty")?;
    assert!(check_verin_pin_parity(&pin_empty.path).is_err());

    let pin = TempDir::new("verin-pin-edges")?;
    let root_no_replace = format!(
        concat!(
            "[workspace]\nmembers = [\"crates/*\"]\nexclude = [\"xtask\"]\n",
            "[workspace.dependencies]\n",
            "verin = {{ git = \"https://github.com/dkubb/verin.git\", rev = \"{REV}\", default-features = false }}\n",
            "serde = \"1.0\"\n",
            "[patch]\nnot_a_table = \"ignored\"\n",
            "[patch.crates-io]\nserde = \"1.0\"\n",
            "[target]\nbad = 1\n",
            "[target.'cfg(unix)'.dependencies]\nserde = \"1.0\"\n",
        ),
        REV = REV,
    );
    let root_ok = format!(
        "{root_no_replace}[replace]\n\"https://example.com/other#foo:0.1.0\" = \"0.1.0\"\n"
    );
    let xtask_ok = format!(
        concat!(
            "[package]\nname = \"xtask\"\n",
            "[dependencies]\n",
            "verin = {{ git = \"https://github.com/dkubb/verin.git\", rev = \"{REV}\", default-features = false }}\n",
            "serde = \"1.0\"\n",
            "[dev-dependencies]\nserde = \"1.0\"\n",
            "[target]\nbad = 1\n",
            "[target.'cfg(unix)'.dependencies]\nserde = \"1.0\"\n",
        ),
        REV = REV,
    );
    let member_ok = concat!(
        "[package]\nname = \"symbiote-petri\"\n",
        "[dependencies]\nverin = { workspace = true }\nserde = \"1.0\"\n",
        "[target]\nbad = 1\n",
        "[target.'cfg(unix)'.dependencies]\nverin = { workspace = true }\n",
    );
    let doc_ok = format!("{REV} https://github.com/dkubb/verin.git x{REV} {REV}x {REV}");
    let lock_with_non_table = format!(
        "version = 4\npackage = [\"not-a-table\", {{ name = \"verin\", version = \"0.0.0\", source = \"git+https://github.com/dkubb/verin.git?rev={REV}#{REV}\" }}]\n"
    );

    pin.write("Cargo.toml", &root_ok)?;
    pin.write("xtask/Cargo.toml", &xtask_ok)?;
    pin.write("crates/symbiote-petri/Cargo.toml", member_ok)?;
    pin.write("Cargo.lock", &lock_with_non_table)?;
    pin.write("xtask/Cargo.lock", &sample_verin_lockfile(REV))?;
    pin.write("docs/verification.md", &doc_ok)?;
    pin.write(
        "docs/verin-feature-requests.md",
        &format!("https://github.com/dkubb/verin.git\n{REV}"),
    )?;
    assert_eq!(check_verin_pin_parity(&pin.path), Ok(()));

    // Boundary-only SHA in docs (surrounded by alphanumeric chars) must fail.
    pin.write(
        "docs/verification.md",
        &format!("https://github.com/dkubb/verin.git x{REV} {REV}x"),
    )?;
    assert!(check_verin_pin_parity(&pin.path).is_err());
    pin.write("docs/verification.md", &doc_ok)?;

    // Bad lockfile TOML and lockfile missing `package`.
    pin.write("Cargo.lock", "bad = = =")?;
    assert!(check_verin_pin_parity(&pin.path).is_err());
    pin.write("Cargo.lock", "version = 4\n")?;
    assert!(check_verin_pin_parity(&pin.path).is_err());
    pin.write("Cargo.lock", &lock_with_non_table)?;

    // Root errors: invalid TOML, missing [workspace.dependencies], missing verin, non-table verin,
    // wrong git url, missing rev, root [dependencies].verin, root target verin, bad [replace] variants,
    // and invalid workspace members.
    for bad_root in [
        "bad = = =\n".to_owned(),
        "[workspace]\nmembers = [\"crates/*\"]\n".to_owned(),
        "[workspace]\nmembers = [\"crates/*\"]\n[workspace.dependencies]\nserde = \"1.0\"\n".to_owned(),
        "[workspace]\nmembers = [\"crates/*\"]\n[workspace.dependencies]\nverin = \"0.0.0\"\n".to_owned(),
        format!("[workspace]\nmembers = [\"crates/*\"]\n[workspace.dependencies]\nverin = {{ git = \"https://example.com/other.git\", rev = \"{REV}\", default-features = false }}\n"),
        "[workspace]\nmembers = [\"crates/*\"]\n[workspace.dependencies]\nverin = { git = \"https://github.com/dkubb/verin.git\", default-features = false }\n".to_owned(),
        format!("{root_ok}\n[dependencies]\nverin = \"0.0.0\"\n"),
        format!("{root_ok}\n[target.'cfg(windows)'.dependencies]\nverin = \"0.0.0\"\n"),
        format!("{root_no_replace}\n[replace]\n\"https://github.com/dkubb/verin.git#foo:0.1.0\" = \"0.1.0\"\n"),
        format!("{root_no_replace}\n[replace]\n\"https://example.com/other#verin:0.1.0\" = \"0.1.0\"\n"),
        format!("{root_no_replace}\n[replace]\n\"https://example.com/other#foo:0.1.0\" = {{ package = \"verin\", path = \"../v\" }}\n"),
        format!("[workspace]\nmembers = [\"../escape\"]\n[workspace.dependencies]\nverin = {{ git = \"https://github.com/dkubb/verin.git\", rev = \"{REV}\", default-features = false }}\n"),
    ] {
        pin.write("Cargo.toml", &bad_root)?;
        assert!(check_verin_pin_parity(&pin.path).is_err(), "expected root failure:\n{bad_root}");
    }
    pin.write("Cargo.toml", &root_ok)?;

    // xtask errors: missing file, invalid TOML, legacy marker, missing [dependencies],
    // missing verin, invalid verin spec, target verin.
    fs::remove_file(pin.path.join("xtask/Cargo.toml")).map_err(|e| e.to_string())?;
    assert!(check_verin_pin_parity(&pin.path).is_err());
    for bad_xtask in [
        "bad = = =\n".to_owned(),
        format!("{xtask_ok}\n# .tools/verin-pin\n"),
        "[package]\nname = \"xtask\"\n".to_owned(),
        "[package]\nname = \"xtask\"\n[dependencies]\nserde = \"1.0\"\n".to_owned(),
        "[package]\nname = \"xtask\"\n[dependencies]\nverin = \"0.0.0\"\n".to_owned(),
        format!("{xtask_ok}\n[target.'cfg(windows)'.dependencies]\nverin = \"0.0.0\"\n"),
    ] {
        pin.write("xtask/Cargo.toml", &bad_xtask)?;
        assert!(check_verin_pin_parity(&pin.path).is_err(), "expected xtask failure:\n{bad_xtask}");
    }
    pin.write("xtask/Cargo.toml", &xtask_ok)?;

    // Member errors: invalid UTF-8, invalid TOML, [patch] override, non-table verin,
    // workspace = true with inline forbidden field, target verin violation.
    pin.write_bytes("crates/symbiote-petri/Cargo.toml", &[0xff])?;
    assert!(check_verin_pin_parity(&pin.path).is_err());
    for bad_member in [
        "bad = = =\n",
        "[package]\nname = \"symbiote-petri\"\n[patch.\"https://github.com/dkubb/verin.git\"]\nverin = { path = \"../v\" }\n",
        "[package]\nname = \"symbiote-petri\"\n[dependencies]\nverin = \"0.0.0\"\n",
        "[package]\nname = \"symbiote-petri\"\n[dependencies]\nverin = { workspace = true, path = \"../v\" }\n",
        "[package]\nname = \"symbiote-petri\"\n[target.'cfg(unix)'.dependencies]\nverin = \"0.0.0\"\n",
    ] {
        pin.write("crates/symbiote-petri/Cargo.toml", bad_member)?;
        assert!(
            check_verin_pin_parity(&pin.path).is_err(),
            "expected member failure:\n{bad_member}"
        );
    }

    Ok(())
}
