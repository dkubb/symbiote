use super::*;

#[test]
fn workspace_member_discovery_covers_explicit_tools_member_and_path_deps() -> Result<(), String> {
    const REV: &str = "125026ed390ff25d6d20344377719a699ed61cb8";
    let dir = TempDir::new("workspace-member-discovery")?;
    dir.write(
            "Cargo.toml",
            &format!(
                "[workspace]\nmembers = [\"crates/*\", \"tools/example\"]\nexclude = [\"xtask\", \"tools/excluded\"]\n\n[workspace.dependencies]\nverin = {{ git = \"https://github.com/dkubb/verin.git\", rev = \"{REV}\", default-features = false }}\n"
            ),
        )?;
    dir.write(
            "xtask/Cargo.toml",
            &format!(
                "[package]\nname = \"xtask\"\n[dependencies]\nverin = {{ git = \"https://github.com/dkubb/verin.git\", rev = \"{REV}\", default-features = false }}\n"
            ),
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
    dir.write(
            "crates/symbiote-petri/Cargo.toml",
            "[package]\nname = \"symbiote-petri\"\n[package.metadata.verus]\nverify = true\n[features]\nverus = [\"verin/verus\"]\n[dependencies]\nverin = { workspace = true }\n",
        )?;
    // Excluded crate with bad verin pin must be ignored because `[workspace].exclude` skips it.
    dir.write(
            "tools/excluded/Cargo.toml",
            "[package]\nname = \"excluded-tool\"\n[dependencies]\nverin = { path = \"../local-verin\" }\n",
        )?;

    // Explicit member `tools/example` missing `verin/verus` forwarding must fail forwarding check.
    dir.write(
            "tools/example/Cargo.toml",
            "[package]\nname = \"symbiote-example\"\n[package.metadata.verus]\nverify = true\n[features]\nverus = []\n[dependencies]\nverin = { workspace = true }\n",
        )?;
    let fwd_err = check_verus_feature_forwarding(&dir.path)
        .err()
        .ok_or_else(|| "expected tools/example to fail verus forwarding".to_owned())?;
    assert!(fwd_err.contains("symbiote-example"), "unexpected error: {fwd_err}");

    // Explicit member `tools/example` with inline verin pin must fail pin parity check.
    dir.write(
            "tools/example/Cargo.toml",
            &format!(
                "[package]\nname = \"symbiote-example\"\n[package.metadata.verus]\nverify = true\n[features]\nverus = [\"verin/verus\"]\n[dependencies]\nverin = {{ git = \"https://github.com/dkubb/verin.git\", rev = \"{REV}\", default-features = false }}\n"
            ),
        )?;
    assert_eq!(check_verus_feature_forwarding(&dir.path), Ok(()));
    let pin_err = super::check_verin_pin_parity(&dir.path)
        .err()
        .ok_or_else(|| "expected tools/example to fail verin pin parity".to_owned())?;
    assert!(pin_err.contains("tools/example"), "unexpected error: {pin_err}");

    // Implicit in-tree non-excluded path dependency from `tools/example` is also discovered.
    dir.write(
            "tools/example/Cargo.toml",
            "[package]\nname = \"symbiote-example\"\n[package.metadata.verus]\nverify = true\n[features]\nverus = [\"verin/verus\", \"symbiote-implicit/verus\"]\n[dependencies]\nverin = { workspace = true }\nsymbiote-implicit = { path = \"../implicit-helper\" }\n",
        )?;
    dir.write(
            "tools/implicit-helper/Cargo.toml",
            "[package]\nname = \"symbiote-implicit\"\n[package.metadata.verus]\nverify = true\n[features]\nverus = []\n[dependencies]\nverin = { path = \"../local-verin\" }\n",
        )?;
    let implicit_fwd_err = check_verus_feature_forwarding(&dir.path)
        .err()
        .ok_or_else(|| "expected implicit path dep to fail verus forwarding".to_owned())?;
    assert!(implicit_fwd_err.contains("symbiote-implicit"), "unexpected error: {implicit_fwd_err}");
    let implicit_pin_err = super::check_verin_pin_parity(&dir.path)
        .err()
        .ok_or_else(|| "expected implicit path dep to fail verin pin parity".to_owned())?;
    assert!(implicit_pin_err.contains("implicit-helper"), "unexpected error: {implicit_pin_err}");

    dir.write(
            "tools/implicit-helper/Cargo.toml",
            "[package]\nname = \"symbiote-implicit\"\n[package.metadata.verus]\nverify = true\n[features]\nverus = [\"verin/verus\"]\n[dependencies]\nverin = { workspace = true }\n",
        )?;
    assert_eq!(check_verus_feature_forwarding(&dir.path), Ok(()));
    assert_eq!(super::check_verin_pin_parity(&dir.path), Ok(()));
    Ok(())
}
