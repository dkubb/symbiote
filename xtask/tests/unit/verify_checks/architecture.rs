use super::*;

fn setup_arch_doc_parity_workspace(dir: &TempDir) -> Result<(), String> {
    dir.write(
        "Cargo.toml",
        "[workspace]\nresolver = \"2\"\nmembers = [\"crates/*\", \"apps/*\"]\n",
    )?;
    dir.write(
        "crates/symbiote-core/Cargo.toml",
        "[package]\nname = \"symbiote-core\"\nversion = \"0.0.0\"\nedition = \"2024\"\n",
    )?;
    dir.write("crates/symbiote-core/src/lib.rs", "")?;
    dir.write(
        "crates/symbiote-rt/Cargo.toml",
        "\
[package]
name = \"symbiote-rt\"
version = \"0.0.0\"
edition = \"2024\"

[dependencies]
symbiote-core = { path = \"../symbiote-core\" }
",
    )?;
    dir.write("crates/symbiote-rt/src/lib.rs", "")?;
    dir.write(
        "apps/symbiote/Cargo.toml",
        "\
[package]
name = \"symbiote\"
version = \"0.0.0\"
edition = \"2024\"

[dependencies]
symbiote-rt = { path = \"../../crates/symbiote-rt\" }

[dev-dependencies]
symbiote-core = { path = \"../../crates/symbiote-core\" }
",
    )?;
    dir.write("apps/symbiote/src/main.rs", "fn main() {}\n")?;
    Ok(())
}

#[test]
fn architecture_doc_parity_checks_workspace_crates_and_trait_manifest() -> Result<(), String> {
    let dir = TempDir::new("arch-doc-parity")?;
    setup_arch_doc_parity_workspace(&dir)?;

    let manifest = [
        super::PublicTraitManifestEntry {
            crate_name: "symbiote-core",
            trait_name: "CoreTrait",
            kind: super::PublicTraitKind::DomainTrait,
        },
        super::PublicTraitManifestEntry {
            crate_name: "symbiote-rt",
            trait_name: "RtPort",
            kind: super::PublicTraitKind::Port,
        },
    ];

    let valid_doc = "\
# Architecture

Crates: `symbiote-core`, `symbiote-rt`, `symbiote`.

## 2. Crate Dependency DAG

```mermaid
flowchart TB
  subgraph T0[\"Tier 0\"]
    core[\"symbiote-core\"]
  end
  subgraph T1[\"Tier 1\"]
    rt[\"symbiote-rt\"]
  end
  subgraph T5[\"Tier 5\"]
    app[\"apps/symbiote (symbiote)\"]
  end
  rt --> core
  app -. \"narrow debt\" .-> rt
```

## 4. Trait Inventory

| Crate | Trait | Kind | Role |
| --- | --- | --- | --- |
| `symbiote-core` | `CoreTrait` | `DomainTrait` | Core abstraction. |
| `symbiote-rt` | `RtPort` | `Port` | Runtime seam. |
";
    dir.write("docs/architecture.md", valid_doc)?;
    assert_eq!(super::check_architecture_doc_parity_with(&dir.path, &manifest), Ok(()));

    // Missing workspace package fails.
    dir.write("docs/architecture.md", valid_doc.replace(", `symbiote`", "").as_str())?;
    let missing_pkg = super::check_architecture_doc_parity_with(&dir.path, &manifest)
        .err()
        .ok_or("expected missing package error")?;
    assert!(missing_pkg.contains("`symbiote`"), "unexpected error: {missing_pkg}");

    // Stale `symbiote-*` crate name fails.
    dir.write("docs/architecture.md", &format!("{valid_doc}\nMention `symbiote-ghost`.\n"))?;
    let stale_pkg = super::check_architecture_doc_parity_with(&dir.path, &manifest)
        .err()
        .ok_or("expected stale package error")?;
    assert!(stale_pkg.contains("`symbiote-ghost`"), "unexpected error: {stale_pkg}");

    // Missing trait entry fails.
    dir.write(
        "docs/architecture.md",
        valid_doc.replace("| `symbiote-rt` | `RtPort` | `Port` | Runtime seam. |\n", "").as_str(),
    )?;
    let missing_trait = super::check_architecture_doc_parity_with(&dir.path, &manifest)
        .err()
        .ok_or("expected missing trait error")?;
    assert!(missing_trait.contains("RtPort"), "unexpected error: {missing_trait}");

    // Wrong trait Kind fails.
    dir.write(
        "docs/architecture.md",
        valid_doc.replace("| `RtPort` | `Port` |", "| `RtPort` | `DomainTrait` |").as_str(),
    )?;
    let wrong_kind = super::check_architecture_doc_parity_with(&dir.path, &manifest)
        .err()
        .ok_or("expected wrong kind error")?;
    assert!(wrong_kind.contains("RtPort"), "unexpected error: {wrong_kind}");

    // Stale extra trait entry fails.
    dir.write(
        "docs/architecture.md",
        &format!("{valid_doc}| `symbiote-rt` | `OldPort` | `Port` | Removed. |\n"),
    )?;
    let stale_trait = super::check_architecture_doc_parity_with(&dir.path, &manifest)
        .err()
        .ok_or("expected stale trait error")?;
    assert!(stale_trait.contains("OldPort"), "unexpected error: {stale_trait}");

    // Duplicate trait row fails.
    dir.write(
        "docs/architecture.md",
        &format!("{valid_doc}| `symbiote-rt` | `RtPort` | `Port` | Duplicate. |\n"),
    )?;
    let dup_trait = super::check_architecture_doc_parity_with(&dir.path, &manifest)
        .err()
        .ok_or("expected duplicate trait error")?;
    assert!(dup_trait.contains("duplicate"), "unexpected error: {dup_trait}");

    // Missing inventory table header fails.
    let without_table =
        valid_doc.split("## 4. Trait Inventory").next().ok_or("expected section 4 marker")?;
    dir.write("docs/architecture.md", without_table)?;
    assert!(super::check_architecture_doc_parity_with(&dir.path, &manifest).is_err());

    Ok(())
}

#[test]
fn architecture_doc_parity_enforces_exact_section2_mermaid_edges_against_cargo_metadata()
-> Result<(), String> {
    let dir = TempDir::new("arch-doc-diagram-edges")?;
    setup_arch_doc_parity_workspace(&dir)?;

    let valid_doc = "\
# Architecture

Crates: `symbiote-core`, `symbiote-rt`, `symbiote`.

## 2. Crate Dependency DAG

```mermaid
flowchart TB
  core[\"symbiote-core\"]
  rt[\"symbiote-rt\"]
  app[\"apps/symbiote (symbiote)\"]
  rt --> core
  app --> rt
```

## 4. Trait Inventory

| Crate | Trait | Kind | Role |
| --- | --- | --- | --- |
";
    dir.write("docs/architecture.md", valid_doc)?;
    assert_eq!(super::check_architecture_doc_parity_with(&dir.path, &[]), Ok(()));

    // Missing normal dependency edge fails closed.
    dir.write("docs/architecture.md", valid_doc.replace("  rt --> core\n", "").as_str())?;
    let missing_edge = super::check_architecture_doc_parity_with(&dir.path, &[])
        .err()
        .ok_or("expected missing edge error")?;
    assert!(
        missing_edge.contains("missing dependency edge")
            && missing_edge.contains("symbiote-rt -> symbiote-core"),
        "unexpected error: {missing_edge}"
    );

    // Extra edge (including dev-dependency `symbiote -> symbiote-core`) fails closed.
    dir.write(
        "docs/architecture.md",
        valid_doc.replace("  app --> rt\n", "  app --> rt\n  app --> core\n").as_str(),
    )?;
    let extra_edge = super::check_architecture_doc_parity_with(&dir.path, &[])
        .err()
        .ok_or("expected extra edge error")?;
    assert!(
        extra_edge.contains("extra/stale dependency edge")
            && extra_edge.contains("symbiote -> symbiote-core"),
        "unexpected error: {extra_edge}"
    );

    // Duplicate edge in diagram fails closed.
    dir.write(
        "docs/architecture.md",
        valid_doc.replace("  app --> rt\n", "  app --> rt\n  app --> rt\n").as_str(),
    )?;
    let dup_edge = super::check_architecture_doc_parity_with(&dir.path, &[])
        .err()
        .ok_or("expected duplicate edge error")?;
    assert!(dup_edge.contains("duplicate dependency edge"), "unexpected error: {dup_edge}");

    // Edge referencing undeclared node ID fails closed.
    dir.write(
        "docs/architecture.md",
        valid_doc.replace("  app --> rt\n", "  app --> rt\n  app --> ghost\n").as_str(),
    )?;
    let unknown_node = super::check_architecture_doc_parity_with(&dir.path, &[])
        .err()
        .ok_or("expected undeclared node error")?;
    assert!(
        unknown_node.contains("undeclared node ID `ghost`"),
        "unexpected error: {unknown_node}"
    );

    // Unrecognized Mermaid line fails closed.
    dir.write(
        "docs/architecture.md",
        valid_doc.replace("  app --> rt\n", "  app --> rt\n  bogus syntax here\n").as_str(),
    )?;
    let bad_line = super::check_architecture_doc_parity_with(&dir.path, &[])
        .err()
        .ok_or("expected malformed mermaid line error")?;
    assert!(
        bad_line.contains("unrecognized Mermaid diagram statement"),
        "unexpected error: {bad_line}"
    );

    // Missing section 2 Mermaid block fails closed.
    dir.write(
        "docs/architecture.md",
        "# Architecture\n\nCrates: `symbiote-core`, `symbiote-rt`, `symbiote`.\n\n| Crate | Trait | Kind | Role |\n| --- | --- | --- | --- |\n",
    )?;
    let missing_sec2 = super::check_architecture_doc_parity_with(&dir.path, &[])
        .err()
        .ok_or("expected missing section 2 error")?;
    assert!(missing_sec2.contains("missing section `## 2.`"), "unexpected error: {missing_sec2}");

    Ok(())
}

#[test]
fn repository_architecture_doc_parity_passes_end_to_end() -> Result<(), String> {
    let repo_root = crate::resolve_repo_root()?;
    super::check_architecture_doc_parity(&repo_root)
}

#[test]
fn crate_tier_dependency_check_enforces_direction_metadata_and_shrinking_allowlist()
-> Result<(), String> {
    let dir = TempDir::new("crate-tier-deps")?;
    dir.write(
        "Cargo.toml",
        "\
[workspace]
members = [\"crates/*\", \"apps/*\"]

[workspace.dependencies]
symbiote-rt = { path = \"crates/symbiote-rt\" }
",
    )?;
    dir.write(
        "crates/symbiote-t0/Cargo.toml",
        "[package]\nname = \"symbiote-t0\"\n[package.metadata.symbiote]\ntier = 0\n",
    )?;
    dir.write(
        "crates/symbiote-t1a/Cargo.toml",
        "\
[package]
name = \"symbiote-t1a\"
[package.metadata.symbiote]
tier = 1
[dependencies]
symbiote-t0 = { path = \"../symbiote-t0\" }
",
    )?;
    dir.write(
        "crates/symbiote-t1b/Cargo.toml",
        "\
[package]
name = \"symbiote-t1b\"
[package.metadata.symbiote]
tier = 1
[dependencies]
symbiote-t1a = { path = \"../symbiote-t1a\" }
",
    )?;
    dir.write(
        "crates/symbiote-rt/Cargo.toml",
        "\
[package]
name = \"symbiote-rt\"
[package.metadata.symbiote]
tier = 2
[dependencies]
symbiote-t1b = { path = \"../symbiote-t1b\" }
",
    )?;
    dir.write(
        "crates/symbiote-a1/Cargo.toml",
        "\
[package]
name = \"symbiote-a1\"
[package.metadata.symbiote]
tier = 3
[dependencies]
symbiote-rt = { workspace = true }
",
    )?;
    dir.write(
        "crates/symbiote-a2/Cargo.toml",
        "\
[package]
name = \"symbiote-a2\"
[package.metadata.symbiote]
tier = 3
[dependencies]
symbiote-rt = { workspace = true }
symbiote-a1 = { path = \"../symbiote-a1\" }
",
    )?;
    dir.write(
        "apps/symbiote/Cargo.toml",
        "\
[package]
name = \"symbiote\"
[package.metadata.symbiote]
tier = 5
[dependencies]
symbiote-a2 = { path = \"../../crates/symbiote-a2\" }
",
    )?;

    let design = [super::StaticCrateEdge::new("symbiote-t1b", "symbiote-t1a")];
    let debt = [super::StaticCrateEdge::new("symbiote-a2", "symbiote-a1")];
    assert_eq!(super::check_crate_tier_dependencies_with(&dir.path, &design, &debt), Ok(()));

    // Unlisted lateral dependency fails.
    let lateral_err = super::check_crate_tier_dependencies_with(&dir.path, &design, &[])
        .err()
        .ok_or("expected forbidden lateral dependency error")?;
    assert!(
        lateral_err.contains("symbiote-a2") && lateral_err.contains("symbiote-a1"),
        "unexpected error: {lateral_err}"
    );

    // Stale debt allowlist entry fails once lateral edge is removed.
    dir.write(
        "crates/symbiote-a2/Cargo.toml",
        "\
[package]
name = \"symbiote-a2\"
[package.metadata.symbiote]
tier = 3
[dependencies]
symbiote-rt = { workspace = true }
",
    )?;
    let stale_debt = super::check_crate_tier_dependencies_with(&dir.path, &design, &debt)
        .err()
        .ok_or("expected stale debt allowlist error")?;
    assert!(stale_debt.contains("stale"), "unexpected error: {stale_debt}");
    assert_eq!(super::check_crate_tier_dependencies_with(&dir.path, &design, &[]), Ok(()));

    // Upward dependency via target-specific workspace-inherited dep fails.
    dir.write(
        "crates/symbiote-t1a/Cargo.toml",
        "\
[package]
name = \"symbiote-t1a\"
[package.metadata.symbiote]
tier = 1
[target.'cfg(unix)'.dependencies]
rt_alias = { package = \"symbiote-rt\", path = \"../symbiote-rt\" }
",
    )?;
    let upward_err = super::check_crate_tier_dependencies_with(&dir.path, &design, &[])
        .err()
        .ok_or("expected upward tier dependency error")?;
    assert!(
        upward_err.contains("upward") && upward_err.contains("symbiote-rt"),
        "unexpected error: {upward_err}"
    );

    // Restore t1a; out-of-range tier fails.
    dir.write(
        "crates/symbiote-t1a/Cargo.toml",
        "[package]\nname = \"symbiote-t1a\"\n[package.metadata.symbiote]\ntier = 9\n",
    )?;
    assert!(super::check_crate_tier_dependencies_with(&dir.path, &design, &[]).is_err());

    // Missing tier metadata fails.
    dir.write("crates/symbiote-t1a/Cargo.toml", "[package]\nname = \"symbiote-t1a\"\n")?;
    assert!(super::check_crate_tier_dependencies_with(&dir.path, &design, &[]).is_err());

    Ok(())
}

#[test]
fn crate_tier_dependencies_validates_real_repo_and_rejects_malformed_manifests()
-> Result<(), String> {
    let repo_root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .map(Path::to_path_buf)
        .ok_or("failed to resolve repo root")?;
    assert_eq!(super::check_crate_tier_dependencies(&repo_root), Ok(()));

    let dir = TempDir::new("tier-malformed-manifests")?;
    dir.write("Cargo.toml", "[workspace]\nmembers = [\"crates/bad\"]\n")?;

    // Missing member manifest fails closed.
    assert!(super::check_crate_tier_dependencies_with(&dir.path, &[], &[]).is_err());

    for bad_manifest in [
        "not valid toml = = =",
        "[package]\n",
        "[package]\nname = \"BAD NAME\"\n",
        "[package]\nname = \"symbiote-bad\"\n[package.metadata.symbiote]\ntier = \"one\"\n",
    ] {
        dir.write("crates/bad/Cargo.toml", bad_manifest)?;
        assert!(
            super::check_crate_tier_dependencies_with(&dir.path, &[], &[]).is_err(),
            "expected failure for `{bad_manifest}`"
        );
    }

    Ok(())
}
