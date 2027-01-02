use std::fs;

use super::*;

pub(super) mod common;
use common::{TempDir, sample_verin_lockfile, setup_composition_root_fixture};

mod architecture;
mod blackbox_imports;
mod cfg_resolver;
mod composition_root;
mod doc_refs;
mod domain_backing;
mod gherkin;
mod glossary;
mod import_resolver;
mod json_schema;
mod plan_order;
mod plan_ports;
mod plan_provenance;
mod plan_tasks;
mod port_parity;
mod provenance;
mod skills;
mod source_hygiene;
mod syn_helpers;
mod test_layout;
mod verin_pin;
mod verin_verus;
mod workflows;
mod workspace;
mod xtask_docs;

fn write_synthetic_docs_and_provenance(
    dir: &TempDir,
    real_repo: &Path,
    rev: &str,
) -> Result<(), String> {
    use std::collections::BTreeMap;
    use std::fmt::Write as _;
    use std::process::Command;

    dir.write(
        "spec/GLOSSARY.md",
        concat!(
            "# Glossary\n\n",
            "## Forbidden Synonyms\n\n",
            "| Term | Role | Scope | Definition | Forbidden Synonyms |\n",
            "| --- | --- | --- | --- | --- |\n",
            "| `EventLog` | Noun | `core` | History. | `ledger` |\n",
        ),
    )?;
    dir.write(
        "spec/PREFERENCES.md",
        concat!(
            "# Preferences\n\n",
            "## 1. Core\n\n",
            "- **Deterministic checks:** Keep checks deterministic.\n",
            "  - `stratum`: `L4 Governance`\n",
            "  - `origin_task`: `T-1`\n",
            "  - `enforcement_owner`: `xtask verify` (`active`)\n",
            "  - `Revisit when:` replaced by compiler checks\n",
        ),
    )?;
    let real_clippy = fs::read_to_string(real_repo.join(".cargo/clippy.toml"))
        .map_err(|err| format!("read .cargo/clippy.toml: {err}"))?;
    dir.write(".cargo/clippy.toml", &real_clippy)?;
    let real_deny = fs::read_to_string(real_repo.join(".cargo/deny.toml"))
        .map_err(|err| format!("read .cargo/deny.toml: {err}"))?;
    dir.write(".cargo/deny.toml", &real_deny)?;
    dir.write("skills/INDEX.md", "# Skills\n")?;
    dir.write(".github/workflows/actions.lock", "{\"version\": \"1\", \"dependencies\": {}}\n")?;
    dir.write(
        ".github/workflows/ci.yml",
        "jobs:\n  ci:\n    runs-on: ubuntu-24.04\n    steps:\n      - run: echo ok\n",
    )?;
    dir.write("plan.yaml", "tasks: []\n")?;

    let git_init = Command::new("git")
        .args(["init", "-q"])
        .current_dir(&dir.path)
        .output()
        .map_err(|err| format!("git init failed: {err}"))?;
    assert!(git_init.status.success(), "git init failed");

    let real_main = fs::read_to_string(real_repo.join("xtask/src/main.rs"))
        .map_err(|err| format!("read main.rs: {err}"))?;
    dir.write("xtask/src/main.rs", &real_main)?;
    let real_mod = fs::read_to_string(real_repo.join("xtask/src/verify_checks/mod.rs"))
        .map_err(|err| format!("read verify_checks/mod.rs: {err}"))?;
    dir.write("xtask/src/verify_checks/mod.rs", &real_mod)?;

    let mut allowlist_stubs: BTreeMap<&str, String> = BTreeMap::new();
    for desc in ALLOWLIST_PROVENANCE_DESCRIPTORS {
        let buf = allowlist_stubs.entry(desc.source_file).or_default();
        let _ = writeln!(buf, "pub(crate) const {}: &[&str] = &[];", desc.name);
    }
    for (file, body) in allowlist_stubs {
        dir.write(file, &body)?;
    }
    let real_ast_grep =
        fs::read_to_string(real_repo.join("rules/ast-grep/primitive-obsession.yml"))
            .map_err(|err| format!("read primitive-obsession.yml: {err}"))?;
    for desc in crate::primitive_audit::PRIMITIVE_AUDIT_EXEMPTION_DESCRIPTORS {
        dir.write(desc.source_file, &real_ast_grep)?;
    }

    let lock = sample_verin_lockfile(rev);
    dir.write("Cargo.lock", &lock)?;
    dir.write("xtask/Cargo.lock", &lock)?;
    dir.write(
        "docs/verification.md",
        &format!(
            "# Verification\n\nPinned `verin` (`https://github.com/dkubb/verin.git`, rev `{rev}`).\n"
        ),
    )?;
    dir.write(
        "xtask/Cargo.toml",
        &format!(
            "[package]\nname = \"xtask\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\n[features]\nverus = [\"verin/verus\"]\n\n[dependencies]\nverin = {{ git = \"https://github.com/dkubb/verin.git\", rev = \"{rev}\", default-features = false }}\n\n[package.metadata.verus]\nverify = true\n"
        ),
    )?;
    Ok(())
}

struct SyntheticWorkspaceLayout {
    pkg_roots: std::collections::BTreeMap<String, String>,
    pkg_files: std::collections::BTreeMap<String, std::collections::BTreeSet<String>>,
    trait_crate_by_name: std::collections::BTreeMap<&'static str, &'static str>,
    concrete_by_type: std::collections::BTreeMap<&'static str, &'static ConcreteRealWorldPort>,
    lateral_deps: std::collections::BTreeMap<String, Vec<String>>,
}

fn collect_synthetic_workspace_layout() -> Result<SyntheticWorkspaceLayout, String> {
    use std::collections::{BTreeMap, BTreeSet};

    let mut pkg_roots: BTreeMap<String, String> = BTreeMap::new();
    let mut pkg_files: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut trait_crate_by_name: BTreeMap<&str, &str> = BTreeMap::new();
    let mut concrete_by_type: BTreeMap<&str, &ConcreteRealWorldPort> = BTreeMap::new();

    for entry in PUBLIC_TRAIT_MANIFEST {
        trait_crate_by_name.insert(entry.trait_name, entry.crate_name);
        pkg_roots
            .entry(entry.crate_name.to_owned())
            .or_insert_with(|| format!("crates/{}", entry.crate_name));
    }
    pkg_roots.insert("symbiote-sim".to_owned(), "crates/symbiote-sim".to_owned());

    for port in CONCRETE_REAL_WORLD_PORTS {
        concrete_by_type.insert(port.type_name, port);
        let root_dir = port
            .defining_file
            .split("/src/")
            .next()
            .ok_or_else(|| format!("unexpected defining_file `{}`", port.defining_file))?;
        pkg_roots.insert(port.crate_name.to_owned(), root_dir.to_owned());
        pkg_files
            .entry(port.crate_name.to_owned())
            .or_default()
            .insert(port.defining_file.to_owned());
    }
    for ex in EXEMPT_PORT_IMPLEMENTATIONS {
        let default_root = if ex.crate_name == "symbiote" {
            "apps/symbiote".to_owned()
        } else {
            format!("crates/{}", ex.crate_name)
        };
        pkg_roots.entry(ex.crate_name.to_owned()).or_insert(default_root);
    }
    for allow in COMPOSITION_ROOT_ALLOWLIST {
        let root_dir = allow
            .rel_file
            .split("/src/")
            .next()
            .ok_or_else(|| format!("unexpected allowlist file `{}`", allow.rel_file))?;
        let pkg_name = root_dir
            .rsplit('/')
            .next()
            .ok_or_else(|| format!("unexpected root_dir `{root_dir}`"))?;
        pkg_roots.entry(pkg_name.to_owned()).or_insert_with(|| root_dir.to_owned());
        pkg_files.entry(pkg_name.to_owned()).or_default().insert(allow.rel_file.to_owned());
    }
    let mut lateral_deps: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for edge in crate::verify_checks::architecture::ALLOWED_INTRA_TIER_DESIGN_EDGES
        .iter()
        .chain(crate::verify_checks::architecture::LATERAL_TIER_DEBT_ALLOWLIST.iter())
    {
        pkg_roots.entry(edge.from.to_owned()).or_insert_with(|| format!("crates/{}", edge.from));
        pkg_roots.entry(edge.to.to_owned()).or_insert_with(|| format!("crates/{}", edge.to));
        lateral_deps.entry(edge.from.to_owned()).or_default().push(edge.to.to_owned());
    }
    Ok(SyntheticWorkspaceLayout {
        pkg_roots,
        pkg_files,
        trait_crate_by_name,
        concrete_by_type,
        lateral_deps,
    })
}

fn write_synthetic_workspace_crates(
    dir: &TempDir,
    layout: &SyntheticWorkspaceLayout,
    rev: &str,
) -> Result<(), String> {
    use std::collections::{BTreeMap, BTreeSet};
    use std::fmt::Write as _;

    let mut root_cargo = String::from("[workspace]\nresolver = \"3\"\nmembers = [\n");
    for root_dir in layout.pkg_roots.values() {
        let _ = writeln!(root_cargo, "    \"{root_dir}\",");
    }
    let _ = writeln!(
        root_cargo,
        "]\n\n[workspace.dependencies]\nverin = {{ git = \"https://github.com/dkubb/verin.git\", rev = \"{rev}\", default-features = false }}\n\n[workspace.lints.rust]"
    );
    for desc in crate::preferences::WORKSPACE_LINT_DESCRIPTORS {
        if let Some(name) = desc.key.strip_prefix("rust::") {
            let _ = writeln!(root_cargo, "{name} = \"deny\"");
        }
    }
    root_cargo.push_str("\n[workspace.lints.clippy]\n");
    for desc in crate::preferences::WORKSPACE_LINT_DESCRIPTORS {
        if let Some(name) = desc.key.strip_prefix("clippy::") {
            let _ = writeln!(root_cargo, "{name} = \"deny\"");
        }
    }
    dir.write("Cargo.toml", &root_cargo)?;

    let mut file_bodies: BTreeMap<String, String> = BTreeMap::new();
    for (pkg_name, root_dir) in &layout.pkg_roots {
        let mut cargo_toml = format!(
            "[package]\nname = \"{pkg_name}\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\n[package.metadata.symbiote]\ntier = 2\n"
        );
        if let Some(deps) = layout.lateral_deps.get(pkg_name) {
            cargo_toml.push_str("\n[dependencies]\n");
            for dep in deps {
                let dep_root = &layout.pkg_roots[dep];
                let _ = writeln!(cargo_toml, "{dep} = {{ path = \"../../{dep_root}\" }}");
            }
        }
        dir.write(&format!("{root_dir}/Cargo.toml"), &cargo_toml)?;
        file_bodies.entry(format!("{root_dir}/src/lib.rs")).or_default();
    }

    for (pkg_name, files) in &layout.pkg_files {
        let root_dir = &layout.pkg_roots[pkg_name];
        let src_prefix = format!("{root_dir}/src/");
        let mut parent_mods: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for rel in files {
            let Some(inner) = rel.strip_prefix(&src_prefix) else {
                continue;
            };
            if inner == "lib.rs" {
                continue;
            }
            let parts: Vec<&str> = inner.strip_suffix(".rs").unwrap_or(inner).split('/').collect();
            for depth in 0..parts.len() {
                let parent_file = if depth == 0 {
                    format!("{src_prefix}lib.rs")
                } else {
                    format!("{src_prefix}{}.rs", parts[..depth].join("/"))
                };
                parent_mods.entry(parent_file).or_default().insert(parts[depth].to_owned());
            }
            file_bodies.entry(rel.clone()).or_default();
        }
        for (parent_file, children) in parent_mods {
            let buf = file_bodies.entry(parent_file).or_default();
            for child in children {
                let _ = writeln!(buf, "pub mod {child};");
            }
        }
    }

    populate_synthetic_trait_and_port_sources(layout, &mut file_bodies);
    for (rel_file, body) in file_bodies {
        dir.write(&rel_file, &body)?;
    }
    dir.write(
        "crates/symbiote-sim/src/oracle.rs",
        "pub struct StateFingerprint;\nimpl StateFingerprint { pub fn from_view() {} }\n",
    )?;
    for &rel_test in BLACKBOX_UNIT_PROP_IMPORT_ALLOWLIST {
        let pkg_dir = rel_test
            .split("/tests/")
            .next()
            .ok_or_else(|| format!("unexpected allowlist test path `{rel_test}`"))?;
        if !dir.path.join(pkg_dir).join("Cargo.toml").is_file() {
            let pkg_name = pkg_dir
                .rsplit('/')
                .next()
                .ok_or_else(|| format!("unexpected pkg dir `{pkg_dir}`"))?;
            dir.write(
                &format!("{pkg_dir}/Cargo.toml"),
                &format!(
                    "[package]\nname = \"{pkg_name}\"\nversion = \"0.0.0\"\nedition = \"2024\"\n"
                ),
            )?;
        }
        dir.write(rel_test, "use super::legacy;\n")?;
    }
    Ok(())
}

fn populate_synthetic_trait_and_port_sources(
    layout: &SyntheticWorkspaceLayout,
    file_bodies: &mut std::collections::BTreeMap<String, String>,
) {
    use std::collections::BTreeSet;
    use std::fmt::Write as _;

    let mut sim_body = String::from("pub struct SimPort;\n");
    for entry in PUBLIC_TRAIT_MANIFEST {
        let root_dir = &layout.pkg_roots[entry.crate_name];
        let buf = file_bodies.entry(format!("{root_dir}/src/lib.rs")).or_default();
        let _ = writeln!(buf, "pub trait {} {{}}", entry.trait_name);
        if entry.kind.requires_sim_impl() {
            let crate_ident = entry.crate_name.replace('-', "_");
            let _ = writeln!(sim_body, "impl {crate_ident}::{} for SimPort {{}}", entry.trait_name);
        }
    }
    file_bodies.entry("crates/symbiote-sim/src/lib.rs".to_owned()).or_default().push_str(&sim_body);

    for port in CONCRETE_REAL_WORLD_PORTS {
        let def_buf = file_bodies.entry(port.defining_file.to_owned()).or_default();
        let _ = writeln!(
            def_buf,
            "pub struct {t};\nimpl {t} {{ pub fn new() -> Self {{ Self }} }}",
            t = port.type_name
        );
        for &trait_name in port.implemented_ports {
            let trait_crate = layout.trait_crate_by_name[trait_name].replace('-', "_");
            let _ =
                writeln!(def_buf, "impl {trait_crate}::{trait_name} for {} {{}}", port.type_name);
        }
        let root_dir = &layout.pkg_roots[port.crate_name];
        let src_prefix = format!("{root_dir}/src/");
        if let Some(inner) = port.defining_file.strip_prefix(&src_prefix)
            && inner != "lib.rs"
        {
            let mod_path = inner.strip_suffix(".rs").unwrap_or(inner).replace('/', "::");
            let lib_buf = file_bodies.entry(format!("{src_prefix}lib.rs")).or_default();
            let _ = writeln!(lib_buf, "pub use {mod_path}::{};", port.type_name);
        }
    }

    let mut declared_exempt_structs: BTreeSet<(&str, &str)> = BTreeSet::new();
    for ex in EXEMPT_PORT_IMPLEMENTATIONS {
        let root_dir = &layout.pkg_roots[ex.crate_name];
        let lib_buf = file_bodies.entry(format!("{root_dir}/src/lib.rs")).or_default();
        if declared_exempt_structs.insert((ex.crate_name, ex.type_name)) {
            let _ = writeln!(lib_buf, "pub struct {};", ex.type_name);
        }
        let trait_crate = layout.trait_crate_by_name[ex.port_trait].replace('-', "_");
        let _ =
            writeln!(lib_buf, "impl {trait_crate}::{} for {} {{}}", ex.port_trait, ex.type_name);
    }

    for (idx, allow) in COMPOSITION_ROOT_ALLOWLIST.iter().enumerate() {
        let buf = file_bodies.entry(allow.rel_file.to_owned()).or_default();
        let _ = writeln!(buf, "pub fn wire_root_{idx}() {{");
        for &port_name in allow.allowed_ports {
            let port = layout.concrete_by_type[port_name];
            let port_crate_ident = port.crate_name.replace('-', "_");
            let _ = writeln!(buf, "    let _ = {port_crate_ident}::{port_name}::new();");
        }
        buf.push_str("}\n");
    }
}

fn write_synthetic_architecture_doc(
    dir: &TempDir,
    layout: &SyntheticWorkspaceLayout,
) -> Result<(), String> {
    use std::collections::BTreeMap;
    use std::fmt::Write as _;

    let mut arch_md =
        String::from("# Architecture\n\n## 2. Crate Dependency Graph\n\n```mermaid\ngraph TD\n");
    let mut node_ids: BTreeMap<&str, String> = BTreeMap::new();
    for (idx, pkg_name) in layout.pkg_roots.keys().enumerate() {
        let node_id = format!("N{idx}");
        let _ = writeln!(arch_md, "    {node_id}[\"{pkg_name}\"]");
        node_ids.insert(pkg_name.as_str(), node_id);
    }
    for (from, deps) in &layout.lateral_deps {
        for to in deps {
            let _ =
                writeln!(arch_md, "    {} --> {}", node_ids[from.as_str()], node_ids[to.as_str()]);
        }
    }
    arch_md.push_str("```\n\n### Workspace Crates\n\n");
    for pkg_name in layout.pkg_roots.keys() {
        let _ = writeln!(arch_md, "- `{pkg_name}`");
    }
    arch_md.push_str("\n## Trait Inventory\n\n| Crate | Trait | Kind |\n| --- | --- | --- |\n");
    for entry in PUBLIC_TRAIT_MANIFEST {
        let kind_str = match entry.kind {
            PublicTraitKind::Port => "Port",
            PublicTraitKind::DomainTrait => "DomainTrait",
        };
        let _ =
            writeln!(arch_md, "| `{}` | `{}` | `{kind_str}` |", entry.crate_name, entry.trait_name);
    }
    dir.write("docs/architecture.md", &arch_md)
}

pub(super) fn build_synthetic_repository(label: &str) -> Result<TempDir, String> {
    let dir = TempDir::new(label)?;
    let real_repo = crate::resolve_repo_root()?;
    let rev = "0123456789abcdef0123456789abcdef01234567";
    write_synthetic_docs_and_provenance(&dir, &real_repo, rev)?;
    let layout = collect_synthetic_workspace_layout()?;
    write_synthetic_workspace_crates(&dir, &layout, rev)?;
    write_synthetic_architecture_doc(&dir, &layout)?;
    write_ensures_snapshot(&dir.path)?;
    Ok(dir)
}

#[test]
fn run_all_passes_on_synthetic_repository_and_fails_on_empty_dir() -> Result<(), String> {
    let empty = TempDir::new("run-all-empty")?;
    assert!(run_all(&empty.path, None).is_err());
    assert!(run_all(&empty.path, Some(RatchetVerifyCheck::GlossaryForbiddenSynonyms)).is_err());

    // Single-check isolation: `check_no_personal_paths` passes on an empty dir even though
    // `check_glossary_forbidden_synonyms` fails on that same directory.
    assert_eq!(run_all(&empty.path, Some(RatchetVerifyCheck::NoPersonalPaths)), Ok(()));

    let dir = build_synthetic_repository("run-all-synthetic")?;

    run_all(&dir.path, None)?;
    let snapshot = dir.path.join("xtask/ensures-snapshot.txt");
    fs::remove_file(snapshot).map_err(|err| err.to_string())?;
    let err = run_all(&dir.path, None).expect_err("all checks require the snapshot");
    assert!(err.contains("xtask/ensures-snapshot.txt"));
    let member_names: Vec<&str> =
        RatchetVerifyCheck::members().iter().map(|c| c.as_str()).collect();
    let descriptor_names: Vec<&str> = VERIFY_CHECK_DESCRIPTORS.iter().map(|d| d.name).collect();
    assert_eq!(member_names, descriptor_names);
    Ok(())
}
