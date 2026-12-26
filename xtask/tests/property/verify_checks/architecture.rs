use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use proptest::prelude::*;

use crate::domain::{PublicTraitKind, StaticCrateEdge};
use crate::verify_checks::port_parity::PublicTraitManifestEntry;

use super::{
    DependencyGraph, check_architecture_doc_parity, check_architecture_doc_parity_with,
    check_architecture_doc_parity_with_cargo, check_crate_tier_dependencies,
    check_crate_tier_dependencies_with, extract_section2_mermaid_lines,
    parse_architecture_mermaid_graph, parse_architecture_trait_inventory,
    resolve_mermaid_node_package, verify_mermaid_graph_parity, verify_trait_inventory_parity,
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
            let path = base.join(format!("symbiote-prop-arch-{label}-{pid}-{id}"));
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
    fn mermaid_section2_and_node_parsers_extract_graph_and_reject_malformed(
        pkg_a in "symbiote-[a-z]{2,6}",
        pkg_b in "symbiote-[a-z]{2,6}",
        edge_style in prop_oneof![Just("-->"), Just("-.->"), Just("-. \"dep\" .->")],
    ) {
        prop_assume!(pkg_a != pkg_b);

        // Node label resolution (parenthesized and plain) + invalid label.
        let paren_label = format!("Display ({pkg_a})");
        prop_assert_eq!(resolve_mermaid_node_package(&paren_label, 1), Ok(pkg_a.clone()));
        prop_assert_eq!(resolve_mermaid_node_package(&pkg_b, 2), Ok(pkg_b.clone()));
        prop_assert!(resolve_mermaid_node_package("Invalid Label!", 3).is_err());

        // Valid section 2 with non-mermaid fence before mermaid fence and section 3 after.
        let valid_md = format!(
            "# Arch\n\
             ## 1. Intro\n\
             ```mermaid\nignored\n```\n\
             ## 2. Dependency Graph\n\
             ```text\nnot mermaid\n```\n\
             ```mermaid\n\
             %% comment\n\
             flowchart TD\n\
             subgraph Core\n\
               A[\"Layer A ({pkg_a})\"]\n\
               B[\"{pkg_b}\"]\n\
             end\n\
             A {edge_style} B\n\
             ```\n\
             ## 3. Next\n\
             ```mermaid\nignored_too\n```\n"
        );
        let parsed = parse_architecture_mermaid_graph(&valid_md);
        prop_assert!(parsed.is_ok());
        if let Ok(graph) = parsed {
            prop_assert!(graph.packages.contains(&pkg_a));
            prop_assert!(graph.packages.contains(&pkg_b));
            prop_assert!(graph.edges.contains(&(pkg_a.clone(), pkg_b.clone())));
        }

        // Also cover `graph TD` header.
        let graph_hdr = format!("## 2. Graph\n```mermaid\ngraph TD\nA[\"{pkg_a}\"]\n```\n");
        prop_assert!(parse_architecture_mermaid_graph(&graph_hdr).is_ok());

        // Section 2 errors: missing heading, missing mermaid block, unclosed fence, duplicate mermaid blocks.
        prop_assert!(extract_section2_mermaid_lines("## 1. Only\n").is_err());
        prop_assert!(extract_section2_mermaid_lines("## 2. Empty\nNo block\n").is_err());
        prop_assert!(extract_section2_mermaid_lines("## 2. Open\n```mermaid\nA[\"x\"]\n").is_err());
        prop_assert!(
            extract_section2_mermaid_lines(
                "## 2. Two\n```mermaid\nA[\"a\"]\n```\n```mermaid\nB[\"b\"]\n```\n"
            )
            .is_err()
        );

        // Graph statement errors: dup node ID, dup package, unrecognized stmt, undeclared from/to, dup edge.
        let bad_graphs = [
            format!("## 2. G\n```mermaid\nA[\"{pkg_a}\"]\nA[\"{pkg_b}\"]\n```\n"),
            format!("## 2. G\n```mermaid\nA[\"{pkg_a}\"]\nB[\"{pkg_a}\"]\n```\n"),
            "## 2. G\n```mermaid\nA[\"Bad Label!\"]\n```\n".to_owned(),
            "## 2. G\n```mermaid\ngarbage statement\n```\n".to_owned(),
            format!("## 2. G\n```mermaid\nA[\"{pkg_a}\"]\nX --> A\n```\n"),
            format!("## 2. G\n```mermaid\nA[\"{pkg_a}\"]\nA --> Y\n```\n"),
            format!("## 2. G\n```mermaid\nA[\"{pkg_a}\"]\nB[\"{pkg_b}\"]\nA --> B\nA --> B\n```\n"),
        ];
        for bad in &bad_graphs {
            let res = parse_architecture_mermaid_graph(bad);
            prop_assert!(res.is_err());
        }
    }

    #[test]
    fn mermaid_and_trait_inventory_parity_checks_enforce_exact_bijection(
        pkg_a in "symbiote-a[a-z]{2,5}",
        pkg_b in "symbiote-b[a-z]{2,5}",
        trait_name in "[A-Z][a-z]{3,8}Port",
    ) {
        prop_assume!(pkg_a != pkg_b);
        let arch = Path::new("docs/architecture.md");

        let meta = DependencyGraph {
            packages: [pkg_a.clone(), pkg_b.clone()].into_iter().collect(),
            edges: [(pkg_a.clone(), pkg_b.clone())].into_iter().collect(),
        };
        let exact = DependencyGraph {
            packages: meta.packages.clone(),
            edges: meta.edges.clone(),
        };
        prop_assert!(verify_mermaid_graph_parity(arch, &meta, &exact).is_ok());

        // Missing package in diagram.
        let missing_pkg = DependencyGraph {
            packages: [pkg_a.clone()].into_iter().collect(),
            edges: BTreeSet::new(),
        };
        prop_assert!(verify_mermaid_graph_parity(arch, &meta, &missing_pkg).is_err());

        // Stale package in diagram.
        let mut stale_pkgs = meta.packages.clone();
        stale_pkgs.insert("symbiote-stale".to_owned());
        let stale_pkg = DependencyGraph { packages: stale_pkgs, edges: meta.edges.clone() };
        prop_assert!(verify_mermaid_graph_parity(arch, &meta, &stale_pkg).is_err());

        // Missing edge in diagram.
        let missing_edge = DependencyGraph {
            packages: meta.packages.clone(),
            edges: BTreeSet::new(),
        };
        prop_assert!(verify_mermaid_graph_parity(arch, &meta, &missing_edge).is_err());

        // Extra edge in diagram.
        let mut extra_edges = meta.edges.clone();
        extra_edges.insert((pkg_b.clone(), pkg_a.clone()));
        let extra_edge = DependencyGraph { packages: meta.packages.clone(), edges: extra_edges };
        prop_assert!(verify_mermaid_graph_parity(arch, &meta, &extra_edge).is_err());

        // Trait inventory parser: valid table (preceded by unrelated 2-col and 3-col tables & followed by text).
        let table_md = format!(
            "| Other | Col |\n| --- | --- |\n| x | y |\n\n\
             | Other | Trait | Kind |\n| --- | --- | --- |\n| x | y | z |\n\n\
             | Crate | Other | Kind |\n| --- | --- | --- |\n| x | y | z |\n\n\
             | Crate | Trait | Other |\n| --- | --- | --- |\n| x | y | z |\n\n\
             | Crate | Trait | Kind | Notes |\n\
             | --- | --- | --- | --- |\n\
             | `{pkg_a}` | `{trait_name}` | `Port` | ok |\n\
             Trailing prose.\n"
        );
        let parsed_traits = parse_architecture_trait_inventory(&table_md);
        prop_assert!(parsed_traits.is_ok());
        if let Ok(doc_traits) = parsed_traits {
            let expected_key = (pkg_a.clone(), trait_name.clone());
            prop_assert_eq!(doc_traits.get(&expected_key), Some(&PublicTraitKind::Port));
        }

        // Trait inventory parser errors.
        for bad_tbl in [
            "No table here\n",
            "| Crate | Trait | Kind |\n| --- | --- | --- |\n| only_two | cols |\n",
            "| Crate | Trait | Kind |\n| --- | --- | --- |\n| `` | `T` | `Port` |\n",
            "| Crate | Trait | Kind |\n| --- | --- | --- |\n| `c` | `` | `Port` |\n",
            "| Crate | Trait | Kind |\n| --- | --- | --- |\n| `c` | `T` | `Invalid` |\n",
            "| Crate | Trait | Kind |\n| --- | --- | --- |\n| `c` | `T` | `Port` |\n| `c` | `T` | `Port` |\n",
        ] {
            let res = parse_architecture_trait_inventory(bad_tbl);
            prop_assert!(res.is_err());
        }

        // Trait inventory parity: exact, duplicate manifest, missing in doc, wrong kind, stale in doc.
        let manifest = [PublicTraitManifestEntry {
            crate_name: "symbiote-a",
            trait_name: "ClockPort",
            kind: PublicTraitKind::Port,
        }];
        let mut doc_map = BTreeMap::new();
        doc_map.insert(("symbiote-a".to_owned(), "ClockPort".to_owned()), PublicTraitKind::Port);
        prop_assert!(verify_trait_inventory_parity(arch, &doc_map, &manifest).is_ok());

        let dup_manifest = [manifest[0], manifest[0]];
        prop_assert!(verify_trait_inventory_parity(arch, &doc_map, &dup_manifest).is_err());

        let empty_doc = BTreeMap::new();
        prop_assert!(verify_trait_inventory_parity(arch, &empty_doc, &manifest).is_err());

        let mut wrong_kind = BTreeMap::new();
        wrong_kind.insert(
            ("symbiote-a".to_owned(), "ClockPort".to_owned()),
            PublicTraitKind::DomainTrait,
        );
        prop_assert!(verify_trait_inventory_parity(arch, &wrong_kind, &manifest).is_err());

        let mut stale_doc = doc_map;
        stale_doc.insert(
            ("symbiote-a".to_owned(), "ExtraPort".to_owned()),
            PublicTraitKind::Port,
        );
        prop_assert!(verify_trait_inventory_parity(arch, &stale_doc, &manifest).is_err());
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(2))]

    #[test]
    fn check_architecture_doc_parity_end_to_end_with_fake_cargo_and_live_repo(
        pkg_a in "symbiote-a[a-z]{2,5}",
        pkg_b in "symbiote-b[a-z]{2,5}",
    ) {
        prop_assume!(pkg_a != pkg_b);

        // Live repo exercises `check_architecture_doc_parity` and `check_crate_tier_dependencies`.
        let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
        let Some(repo_root) = manifest_dir.parent() else {
            return Err(TestCaseError::fail("missing repo root"));
        };
        prop_assert!(check_architecture_doc_parity(repo_root).is_ok());
        prop_assert!(check_crate_tier_dependencies(repo_root).is_ok());

        // Synthetic repo with fake cargo binary exercises every error and success path cleanly.
        let dir = PropTempDir::new("docparity").map_err(TestCaseError::fail)?;
        let manifest = [PublicTraitManifestEntry {
            crate_name: "demo-a",
            trait_name: "ClockPort",
            kind: PublicTraitKind::Port,
        }];

        // Nonexistent cargo binary fails spawn.
        let spawn_err =
            check_architecture_doc_parity_with_cargo(&dir.path, &manifest, "/nonexistent/cargo");
        prop_assert!(spawn_err.is_err());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;

            let fake_cargo = dir.path.join("fake-cargo");
            let write_script = |body: &str| -> Result<(), String> {
                fs::write(&fake_cargo, body).map_err(|e| format!("write fake cargo: {e}"))?;
                fs::set_permissions(&fake_cargo, fs::Permissions::from_mode(0o755))
                    .map_err(|e| format!("chmod fake cargo: {e}"))
            };
            let cargo_str = fake_cargo.to_string_lossy().into_owned();

            // Non-zero cargo exit.
            write_script("#!/bin/sh\necho boom >&2\nexit 1\n").map_err(TestCaseError::fail)?;
            prop_assert!(
                check_architecture_doc_parity_with_cargo(&dir.path, &manifest, &cargo_str).is_err()
            );

            // Invalid JSON from cargo metadata.
            write_script("#!/bin/sh\nprintf 'not-json'\n").map_err(TestCaseError::fail)?;
            prop_assert!(
                check_architecture_doc_parity_with_cargo(&dir.path, &manifest, &cargo_str).is_err()
            );

            // Valid JSON with normal internal dep, dev dep (ignored), and external dep (ignored).
            let json = format!(
                "{{\"packages\":[{{\"name\":\"{pkg_a}\",\"dependencies\":[{{\"name\":\"{pkg_b}\",\"kind\":null}},{{\"name\":\"{pkg_b}\",\"kind\":\"dev\"}},{{\"name\":\"serde\",\"kind\":null}}]}},{{\"name\":\"{pkg_b}\",\"dependencies\":[]}}]}}"
            );
            write_script(&format!("#!/bin/sh\nprintf '%s' '{json}'\n"))
                .map_err(TestCaseError::fail)?;

            // Missing docs/architecture.md fails.
            prop_assert!(
                check_architecture_doc_parity_with_cargo(&dir.path, &manifest, &cargo_str).is_err()
            );

            // Missing workspace package in backticks fails.
            dir.write("docs/architecture.md", format!("`{pkg_a}` only\n").as_bytes())
                .map_err(TestCaseError::fail)?;
            prop_assert!(
                check_architecture_doc_parity_with_cargo(&dir.path, &manifest, &cargo_str).is_err()
            );

            // Stale symbiote-* crate token fails.
            dir.write(
                "docs/architecture.md",
                format!("`{pkg_a}` `{pkg_b}` `symbiote-ghost`\n").as_bytes(),
            )
            .map_err(TestCaseError::fail)?;
            prop_assert!(
                check_architecture_doc_parity_with_cargo(&dir.path, &manifest, &cargo_str).is_err()
            );

            // Invalid mermaid diagram fails.
            dir.write("docs/architecture.md", format!("`{pkg_a}` `{pkg_b}`\n").as_bytes())
                .map_err(TestCaseError::fail)?;
            prop_assert!(
                check_architecture_doc_parity_with_cargo(&dir.path, &manifest, &cargo_str).is_err()
            );

            // Valid mermaid, missing trait inventory fails.
            let mermaid_part = format!(
                "Backticks: `{pkg_a}` `{pkg_b}`\n\
                 ## 2. Deps\n\
                 ```mermaid\n\
                 flowchart TD\n\
                 A[\"{pkg_a}\"]\n\
                 B[\"{pkg_b}\"]\n\
                 A --> B\n\
                 ```\n"
            );
            dir.write("docs/architecture.md", mermaid_part.as_bytes())
                .map_err(TestCaseError::fail)?;
            prop_assert!(
                check_architecture_doc_parity_with_cargo(&dir.path, &manifest, &cargo_str).is_err()
            );

            // Mismatched mermaid fails before trait inventory.
            let bad_mermaid = format!(
                "Backticks: `{pkg_a}` `{pkg_b}`\n\
                 ## 2. Deps\n\
                 ```mermaid\n\
                 flowchart TD\n\
                 A[\"{pkg_a}\"]\n\
                 B[\"{pkg_b}\"]\n\
                 ```\n"
            );
            dir.write("docs/architecture.md", bad_mermaid.as_bytes())
                .map_err(TestCaseError::fail)?;
            prop_assert!(
                check_architecture_doc_parity_with_cargo(&dir.path, &manifest, &cargo_str).is_err()
            );

            // Complete parity passes!
            let full_doc = format!(
                "{mermaid_part}\n\
                 | Crate | Trait | Kind |\n\
                 | --- | --- | --- |\n\
                 | `demo-a` | `ClockPort` | `Port` |\n"
            );
            dir.write("docs/architecture.md", full_doc.as_bytes())
                .map_err(TestCaseError::fail)?;
            prop_assert!(
                check_architecture_doc_parity_with_cargo(&dir.path, &manifest, &cargo_str).is_ok()
            );
        }

        // Also cover `check_architecture_doc_parity_with` error path on empty temp dir.
        let empty = PropTempDir::new("empty-with").map_err(TestCaseError::fail)?;
        prop_assert!(check_architecture_doc_parity_with(&empty.path, &[]).is_err());
    }

    #[test]
    fn check_crate_tier_dependencies_enforces_strictly_downward_policy_and_allowlists(
        tier_lo in 1u8..3,
    ) {
        let tier_hi = tier_lo + 1;
        let dir = PropTempDir::new("tiers").map_err(TestCaseError::fail)?;

        // Missing root Cargo.toml fails.
        prop_assert!(check_crate_tier_dependencies_with(&dir.path, &[], &[]).is_err());

        // Invalid root TOML fails parse_workspace_dependencies.
        dir.write("Cargo.toml", b"broken = [toml\n").map_err(TestCaseError::fail)?;
        prop_assert!(check_crate_tier_dependencies_with(&dir.path, &[], &[]).is_err());

        // Missing [workspace] fails member discovery.
        dir.write("Cargo.toml", b"[package]\nname = \"root\"\n").map_err(TestCaseError::fail)?;
        prop_assert!(check_crate_tier_dependencies_with(&dir.path, &[], &[]).is_err());

        // Build 3-crate workspace: pkg-low (tier_lo), pkg-hi (tier_hi), pkg-lat (tier_hi).
        let root_cargo = "[workspace]\nmembers = [\"crates/pkg-low\", \"crates/pkg-hi\", \"crates/pkg-lat\"]\n\
            [workspace.dependencies]\npkg-low = { path = \"crates/pkg-low\" }\n";
        dir.write("Cargo.toml", root_cargo.as_bytes()).map_err(TestCaseError::fail)?;
        dir.write(
            "crates/pkg-low/Cargo.toml",
            format!("[package]\nname = \"pkg-low\"\n[package.metadata.symbiote]\ntier = {tier_lo}\n").as_bytes(),
        )
        .map_err(TestCaseError::fail)?;
        dir.write(
            "crates/pkg-hi/Cargo.toml",
            format!(
                "[package]\nname = \"pkg-hi\"\n[package.metadata.symbiote]\ntier = {tier_hi}\n\
                 [dependencies]\nserde = \"1.0\"\n\
                 [target.'cfg(unix)'.dependencies]\npkg-low = {{ workspace = true }}\n\
                 [target]\nignored = \"x\"\n"
            )
            .as_bytes(),
        )
        .map_err(TestCaseError::fail)?;
        dir.write(
            "crates/pkg-lat/Cargo.toml",
            format!(
                "[package]\nname = \"pkg-lat\"\n[package.metadata.symbiote]\ntier = {tier_hi}\n\
                 [dependencies]\npkg-hi = {{ path = \"../pkg-hi\" }}\n"
            )
            .as_bytes(),
        )
        .map_err(TestCaseError::fail)?;

        // Forbidden lateral edge fails without allowlist.
        prop_assert!(check_crate_tier_dependencies_with(&dir.path, &[], &[]).is_err());

        // Allowed via design edge or debt allowlist succeeds.
        let lat_edge = [StaticCrateEdge::new("pkg-lat", "pkg-hi")];
        prop_assert!(check_crate_tier_dependencies_with(&dir.path, &lat_edge, &[]).is_ok());
        prop_assert!(check_crate_tier_dependencies_with(&dir.path, &[], &lat_edge).is_ok());

        // Stale design edge and stale debt edge fail.
        let stale_edge = [StaticCrateEdge::new("pkg-hi", "pkg-lat")];
        prop_assert!(check_crate_tier_dependencies_with(&dir.path, &lat_edge, &stale_edge).is_err());
        prop_assert!(check_crate_tier_dependencies_with(&dir.path, &stale_edge, &lat_edge).is_err());

        // Invalid StaticCrateEdge name fails.
        let bad_edge = [StaticCrateEdge::new("", "pkg-hi")];
        prop_assert!(check_crate_tier_dependencies_with(&dir.path, &bad_edge, &[]).is_err());
        prop_assert!(check_crate_tier_dependencies_with(&dir.path, &lat_edge, &bad_edge).is_err());

        // Upward dependency fails.
        dir.write(
            "crates/pkg-low/Cargo.toml",
            format!(
                "[package]\nname = \"pkg-low\"\n[package.metadata.symbiote]\ntier = {tier_lo}\n\
                 [dependencies]\npkg-hi = {{ path = \"../pkg-hi\" }}\n"
            )
            .as_bytes(),
        )
        .map_err(TestCaseError::fail)?;
        prop_assert!(check_crate_tier_dependencies_with(&dir.path, &lat_edge, &[]).is_err());

        // Tier 0 workspace dependency fails.
        dir.write(
            "crates/pkg-low/Cargo.toml",
            b"[package]\nname = \"pkg-low\"\n[package.metadata.symbiote]\ntier = 0\n[dependencies]\npkg-hi = { path = \"../pkg-hi\" }\n",
        )
        .map_err(TestCaseError::fail)?;
        prop_assert!(check_crate_tier_dependencies_with(&dir.path, &lat_edge, &[]).is_err());

        // Malformed member manifests fail closed.
        for bad_manifest in [
            b"[package]\nname = \"pkg-low\"\n[package.metadata.symbiote]\ntier = 99\n".as_slice(),
            b"[package]\nname = \"pkg-low\"\n[package.metadata.symbiote]\ntier = \"2\"\n".as_slice(),
            b"[package]\nname = \"pkg-low\"\n".as_slice(),
            b"[package]\nname = \"bad name!\"\n[package.metadata.symbiote]\ntier = 1\n".as_slice(),
            b"[package]\nversion = \"0.1.0\"\n".as_slice(),
            b"bad = [toml\n".as_slice(),
            &[0xff, 0xfe],
        ] {
            dir.write("crates/pkg-low/Cargo.toml", bad_manifest).map_err(TestCaseError::fail)?;
            prop_assert!(check_crate_tier_dependencies_with(&dir.path, &lat_edge, &[]).is_err());
        }
    }
}
