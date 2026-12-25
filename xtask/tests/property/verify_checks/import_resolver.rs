use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use proptest::prelude::*;

use super::super::cfg_resolver::{CfgExpr, conjoin_attrs_cfg};
use super::{
    CrateExportGraph, ImportScope, ImportTarget, extend_scope_with_type_aliases, format_mod_path,
    push_unique_resolved_bounded, push_unique_target_bounded,
};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

struct PropTempDir {
    path: PathBuf,
}

impl PropTempDir {
    fn new(label: &str) -> Result<Self, TestCaseError> {
        let base = std::env::temp_dir();
        let pid = std::process::id();
        for _ in 0..64 {
            let id = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = base.join(format!("symbiote-prop-impres-{label}-{pid}-{id}"));
            match fs::create_dir(&path) {
                Ok(()) => return Ok(Self { path }),
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(err) => return Err(TestCaseError::fail(format!("create_dir failed: {err}"))),
            }
        }
        Err(TestCaseError::fail("exhausted temp dir attempts"))
    }

    fn write(&self, rel: &str, content: &str) -> Result<(), TestCaseError> {
        self.write_bytes(rel, content.as_bytes())
    }

    fn write_bytes(&self, rel: &str, bytes: &[u8]) -> Result<(), TestCaseError> {
        let target = self.path.join(rel);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)
                .map_err(|err| TestCaseError::fail(format!("create_dir_all failed: {err}")))?;
        }
        fs::write(&target, bytes).map_err(|err| TestCaseError::fail(format!("write failed: {err}")))
    }
}

impl Drop for PropTempDir {
    fn drop(&mut self) {
        drop(fs::remove_dir_all(&self.path));
    }
}

fn parse_file_tc(src: &str) -> Result<syn::File, TestCaseError> {
    syn::parse_file(src).map_err(|e| TestCaseError::fail(e.to_string()))
}

fn ident_slug() -> impl Strategy<Value = String> {
    "[a-z]{3,6}".prop_map(|s| format!("id_{s}"))
}

fn check_export_graph_overflow_cases() -> Result<(), TestCaseError> {
    // 1. normalize_use_path_cfg: 65x65 cfg-forked alias overflow.
    let mut src_fork = String::new();
    for i in 0..65 {
        let _ = writeln!(src_fork, "#[cfg(feature = \"f{i}\")] use b{i} as a;");
        for j in 0..65 {
            let _ = writeln!(src_fork, "#[cfg(feature = \"g{j}\")] use crate::c_{i}_{j} as b{i};");
        }
    }
    src_fork.push_str("pub use a::T;\n");
    let mut g_fork = CrateExportGraph::default();
    g_fork.record_from_module_items(&[], &parse_file_tc(&src_fork)?.items, &CfgExpr::True);
    let fork_err = g_fork.public_export_paths_for("demo", &["T".to_owned()]).is_err();
    if !fork_err {
        return Err(TestCaseError::fail("expected 65x65 alias overflow"));
    }

    // 2. normalize_use_path_cfg: None branch and remainder branch overflow.
    let mut norm_none = String::from("use d as a;\nuse z as a;\n");
    for i in 0..4096 {
        let _ = writeln!(norm_none, "use e{i} as d;");
    }
    norm_none.push_str("pub use a::T;\n");
    let mut g_none = CrateExportGraph::default();
    g_none.record_from_module_items(&[], &parse_file_tc(&norm_none)?.items, &CfgExpr::True);
    if g_none.public_export_paths_for("demo", &["T".to_owned()]).is_ok() {
        return Err(TestCaseError::fail("expected None branch overflow"));
    }

    let mut norm_rem =
        String::from("use d as a;\nuse z as a;\n#[cfg(feature = \"k\")] use w as z;\n");
    for i in 0..4095 {
        let _ = writeln!(norm_rem, "use e{i} as d;");
    }
    norm_rem.push_str("pub use a::T;\n");
    let mut g_rem = CrateExportGraph::default();
    g_rem.record_from_module_items(&[], &parse_file_tc(&norm_rem)?.items, &CfgExpr::True);
    if g_rem.public_export_paths_for("demo", &["T".to_owned()]).is_ok() {
        return Err(TestCaseError::fail("expected remainder overflow"));
    }

    // 3. resolve_in_crate_cfg overflow on explicit & glob reexports.
    for is_glob in [false, true] {
        let mut g = CrateExportGraph::default();
        let mut root_src = String::new();
        for i in 0..65 {
            let _ = writeln!(root_src, "pub mod m{i};");
            if is_glob {
                let _ = writeln!(root_src, "pub mod mi{i};");
            }
            let _ = writeln!(root_src, "pub use crate::m{i} as a;");
            let mut m_src = String::new();
            for j in 0..65 {
                let _ = writeln!(m_src, "pub struct t_{i}_{j};");
                if is_glob {
                    let terms: Vec<String> = (0..7)
                        .map(|bit| {
                            if (j >> bit) & 1 == 1 {
                                format!("feature = \"b{bit}\"")
                            } else {
                                format!("not(feature = \"b{bit}\")")
                            }
                        })
                        .collect();
                    let _ = writeln!(
                        m_src,
                        "#[cfg(all({}))] pub use self::t_{i}_{j} as b;",
                        terms.join(", ")
                    );
                } else {
                    let _ = writeln!(m_src, "pub use self::t_{i}_{j} as b;");
                }
            }
            if is_glob {
                let mw = format!("pub use crate::mi{i}::*;\n");
                g.record_from_module_items(
                    &[format!("mi{i}")],
                    &parse_file_tc(&m_src)?.items,
                    &CfgExpr::True,
                );
                g.record_from_module_items(
                    &[format!("m{i}")],
                    &parse_file_tc(&mw)?.items,
                    &CfgExpr::True,
                );
            } else {
                g.record_from_module_items(
                    &[format!("m{i}")],
                    &parse_file_tc(&m_src)?.items,
                    &CfgExpr::True,
                );
            }
        }
        if is_glob {
            root_src.push_str("pub use crate::a::b::*;\n");
        } else {
            root_src.push_str("pub use crate::a::b::Leaf as Out;\n");
        }
        g.record_from_module_items(&[], &parse_file_tc(&root_src)?.items, &CfgExpr::True);
        if g.public_export_paths_for("demo", &["Leaf".to_owned()]).is_ok() {
            return Err(TestCaseError::fail("expected resolve_in_crate_cfg overflow"));
        }
    }
    Ok(())
}

fn check_scope_4096_overflow_cases() -> Result<(), TestCaseError> {
    check_scope_4096_glob_inherit_overflow()?;
    check_scope_4096_glob_parent_overflow()?;
    check_scope_4096_direct_and_extern_overflow()
}

fn check_scope_4096_glob_inherit_overflow() -> Result<(), TestCaseError> {
    // 1. inherit_glob_from_scope super_glob_aliases + resolve_segments local_defs + extend_scope_with_type_aliases slot.
    let mut parent_x = String::from("struct X;\n");
    for i in 0..4096 {
        let _ = writeln!(parent_x, "#[cfg(feature = \"x{i}\")] use p{i}::X;");
    }
    let mut px_scope = ImportScope::from_items(
        "demo",
        &[],
        None,
        false,
        &CfgExpr::True,
        &parse_file_tc(&parent_x)?.items,
    )
    .map_err(TestCaseError::fail)?;
    let use_super = parse_file_tc("use super::*;\n")?;
    let use_self = parse_file_tc("use self::*;\n")?;
    if ImportScope::from_items(
        "demo",
        &["c".to_owned()],
        Some(&px_scope),
        false,
        &CfgExpr::True,
        &use_super.items,
    )
    .is_ok()
        || ImportScope::from_items(
            "demo",
            &[],
            Some(&px_scope),
            true,
            &CfgExpr::True,
            &use_self.items,
        )
        .is_ok()
        || px_scope.resolve_segments(&["X".to_owned()], &CfgExpr::True).is_ok()
    {
        return Err(TestCaseError::fail("expected px_scope overflow"));
    }
    let ta_x = parse_file_tc("type X = other::B;\n")?;
    if extend_scope_with_type_aliases(&mut px_scope, &ta_x.items, &[], &CfgExpr::True).is_ok() {
        return Err(TestCaseError::fail("expected type alias slot overflow"));
    }

    // 2. inherit_glob_from_scope globs overflow.
    let mut p_half = String::new();
    for i in 0..2048 {
        let _ = writeln!(p_half, "use pg{i}::*;");
    }
    let mut c_half = String::new();
    for i in 0..2049 {
        let _ = writeln!(c_half, "use cg{i}::*;");
    }
    c_half.push_str("use super::*;\n");
    let half_parent = ImportScope::from_items(
        "demo",
        &[],
        None,
        false,
        &CfgExpr::True,
        &parse_file_tc(&p_half)?.items,
    )
    .map_err(TestCaseError::fail)?;
    if ImportScope::from_items(
        "demo",
        &["c".to_owned()],
        Some(&half_parent),
        false,
        &CfgExpr::True,
        &parse_file_tc(&c_half)?.items,
    )
    .is_ok()
    {
        return Err(TestCaseError::fail("expected glob inherit overflow"));
    }
    Ok(())
}

fn check_scope_4096_glob_parent_overflow() -> Result<(), TestCaseError> {
    // 3. expand_binding_prefixes, direct 4097 aliases, type alias resolve_path, and extern/super_glob queries.
    let mut parent_globs = String::new();
    for i in 0..4096 {
        let _ = writeln!(parent_globs, "use g{i}::*;");
    }
    let mut glob_parent = ImportScope::from_items(
        "demo",
        &[],
        None,
        false,
        &CfgExpr::True,
        &parse_file_tc(&parent_globs)?.items,
    )
    .map_err(TestCaseError::fail)?;
    if glob_parent.resolve_segments(&["foo".to_owned(), "Bar".to_owned()], &CfgExpr::True).is_ok() {
        return Err(TestCaseError::fail("expected 4096 globs + extern_root resolve overflow"));
    }
    if ImportScope::from_items(
        "demo",
        &["c".to_owned()],
        Some(&glob_parent),
        false,
        &CfgExpr::True,
        &parse_file_tc("use super::ext::Foo;\n")?.items,
    )
    .is_ok()
    {
        return Err(TestCaseError::fail("expected super::ext::Foo overflow"));
    }
    let pg_alias = format!("{parent_globs}#[cfg(feature = \"z\")] use a::ext as ext;\n");
    let aliased_glob = ImportScope::from_items(
        "demo",
        &[],
        None,
        false,
        &CfgExpr::True,
        &parse_file_tc(&pg_alias)?.items,
    )
    .map_err(TestCaseError::fail)?;
    if ImportScope::from_items(
        "demo",
        &[],
        Some(&aliased_glob),
        true,
        &CfgExpr::True,
        &parse_file_tc("use self::ext::Foo;\n")?.items,
    )
    .is_ok()
    {
        return Err(TestCaseError::fail("expected self::ext::Foo overflow"));
    }
    let ta_ext = parse_file_tc("type T = ext::Foo;\n")?;
    if extend_scope_with_type_aliases(&mut glob_parent, &ta_ext.items, &[], &CfgExpr::True).is_ok()
    {
        return Err(TestCaseError::fail("expected type alias resolve_path overflow"));
    }
    Ok(())
}

fn check_scope_4096_direct_and_extern_overflow() -> Result<(), TestCaseError> {
    let mut direct_4097 = String::new();
    for i in 0..4097 {
        let _ = writeln!(direct_4097, "#[cfg(feature = \"d{i}\")] use q{i}::X;");
    }
    if ImportScope::from_items(
        "demo",
        &[],
        None,
        false,
        &CfgExpr::True,
        &parse_file_tc(&direct_4097)?.items,
    )
    .is_ok()
    {
        return Err(TestCaseError::fail("expected direct 4097 alias overflow"));
    }

    let mut ext_x = String::new();
    for i in 0..4096 {
        let _ = writeln!(ext_x, "#[cfg(feature = \"a\")] use p{i}::X;");
    }
    let ext_scope = ImportScope::from_items(
        "demo",
        &[],
        None,
        false,
        &CfgExpr::True,
        &parse_file_tc(&ext_x)?.items,
    )
    .map_err(TestCaseError::fail)?;
    if ext_scope.resolve_segments(&["X".to_owned(), "Y".to_owned()], &CfgExpr::True).is_ok() {
        return Err(TestCaseError::fail("expected extern_root overflow"));
    }

    let mut parent_a = String::new();
    for i in 0..4096 {
        let _ = writeln!(parent_a, "#[cfg(all(feature = \"a\", feature = \"f{i}\"))] use p{i}::X;");
    }
    let gated_parent = ImportScope::from_items(
        "demo",
        &[],
        None,
        false,
        &CfgExpr::True,
        &parse_file_tc(&parent_a)?.items,
    )
    .map_err(TestCaseError::fail)?;
    let sc = ImportScope::from_items(
        "demo",
        &["c".to_owned()],
        Some(&gated_parent),
        false,
        &CfgExpr::True,
        &parse_file_tc("use super::*;\n#[cfg(not(feature = \"a\"))] use other::X;\n")?.items,
    )
    .map_err(TestCaseError::fail)?;
    if sc.resolve_segments(&["X".to_owned()], &CfgExpr::True).is_ok() {
        return Err(TestCaseError::fail("expected super_glob_aliases query overflow"));
    }
    Ok(())
}

fn check_expand_alias_4096_overflow_cases() -> Result<(), TestCaseError> {
    check_expand_alias_4096_glob_and_base_overflow()?;
    check_expand_alias_4096_parent_and_local_overflow()
}

fn check_expand_alias_4096_glob_and_base_overflow() -> Result<(), TestCaseError> {
    let mut g4096 = String::new();
    for i in 0..4096 {
        let _ = writeln!(g4096, "use g{i}::*;");
    }
    for extra in ["use self::missing::T;\n", "use other::T;\nuse self::missing::T;\n"] {
        let s = format!("{g4096}{extra}");
        if ImportScope::from_items(
            "demo",
            &[],
            None,
            false,
            &CfgExpr::True,
            &parse_file_tc(&s)?.items,
        )
        .is_ok()
        {
            return Err(TestCaseError::fail("expected g4096 self:: overflow"));
        }
    }
    let mut g4097 = String::new();
    for i in 0..4097 {
        let _ = writeln!(g4097, "#[cfg(feature = \"z{i}\")] use g{i}::*;");
    }
    if ImportScope::from_items(
        "demo",
        &[],
        None,
        false,
        &CfgExpr::True,
        &parse_file_tc(&g4097)?.items,
    )
    .is_ok()
    {
        return Err(TestCaseError::fail("expected g4097 overflow"));
    }

    let mut base_4096 = String::new();
    for i in 0..4096 {
        let _ = writeln!(base_4096, "use p{i} as mid;");
    }
    for extra in [
        "struct x;\nuse mid::T;\nuse self::x::T;\n",
        "use other::T;\nuse mid::T;\n",
        "use mid::T;\nuse self::unknown::T;\n",
        "use mid::T;\nuse unknown::T;\n",
        "use mid::*;\nuse z::*;\n",
    ] {
        let s = format!("{base_4096}{extra}");
        if ImportScope::from_items(
            "demo",
            &[],
            None,
            false,
            &CfgExpr::True,
            &parse_file_tc(&s)?.items,
        )
        .is_ok()
        {
            return Err(TestCaseError::fail("expected base_4096 overflow"));
        }
    }
    Ok(())
}

fn check_expand_alias_4096_parent_and_local_overflow() -> Result<(), TestCaseError> {
    let mut parent_4096 = String::new();
    for i in 0..4096 {
        let _ = writeln!(parent_4096, "#[cfg(feature = \"k{i}\")] use q{i} as mid;");
    }
    let p_scope = ImportScope::from_items(
        "demo",
        &[],
        None,
        false,
        &CfgExpr::True,
        &parse_file_tc(&parent_4096)?.items,
    )
    .map_err(TestCaseError::fail)?;
    let child_self = parse_file_tc(
        "use super::*;\n#[cfg(feature = \"x\")] use other as mid;\nuse self::mid::T;\n",
    )?;
    if ImportScope::from_items(
        "demo",
        &["c".to_owned()],
        Some(&p_scope),
        false,
        &CfgExpr::True,
        &child_self.items,
    )
    .is_ok()
    {
        return Err(TestCaseError::fail("expected parent super_glob self:: overflow"));
    }

    let mut self_local = String::from("struct mid;\n");
    for i in 0..4096 {
        let _ = writeln!(self_local, "#[cfg(feature = \"s{i}\")] use p{i} as mid;");
    }
    for extra in ["use self::mid::T;\n", "use mid::T;\n"] {
        let s = format!("{self_local}{extra}");
        if ImportScope::from_items(
            "demo",
            &[],
            None,
            false,
            &CfgExpr::True,
            &parse_file_tc(&s)?.items,
        )
        .is_ok()
        {
            return Err(TestCaseError::fail("expected local_defs + alias overflow"));
        }
    }
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(16))]

    #[test]
    fn bounded_collectors_and_format_mod_path_preserve_dedup_and_bounds(
        pkg in ident_slug(),
        seg_a in ident_slug(),
        seg_b in ident_slug(),
    ) {
        prop_assert_eq!(format_mod_path(&pkg, &[]), pkg.clone());
        prop_assert_eq!(
            format_mod_path(&pkg, &[seg_a.clone(), seg_b.clone()]),
            format!("{pkg}::{seg_a}::{seg_b}")
        );

        let mut resolved = Vec::new();
        push_unique_resolved_bounded(&mut resolved, vec![], CfgExpr::True, 1)
            .map_err(TestCaseError::fail)?;
        push_unique_resolved_bounded(&mut resolved, vec![seg_a.clone()], CfgExpr::False, 1)
            .map_err(TestCaseError::fail)?;
        prop_assert!(resolved.is_empty());

        push_unique_resolved_bounded(
            &mut resolved,
            vec![seg_a.clone()],
            CfgExpr::Atom("x".to_owned()),
            1,
        )
        .map_err(TestCaseError::fail)?;
        push_unique_resolved_bounded(
            &mut resolved,
            vec![seg_a.clone()],
            CfgExpr::Atom("y".to_owned()),
            1,
        )
        .map_err(TestCaseError::fail)?;
        prop_assert_eq!(resolved.len(), 1);
        let overflow_r = push_unique_resolved_bounded(
            &mut resolved,
            vec![format!("{seg_b}_extra")],
            CfgExpr::True,
            1,
        )
        .is_err();
        prop_assert!(overflow_r);

        let mut targets = Vec::new();
        push_unique_target_bounded(
            &mut targets,
            ImportTarget { path: vec![], absolute: false, cfg: CfgExpr::True },
            1,
        )
        .map_err(TestCaseError::fail)?;
        push_unique_target_bounded(
            &mut targets,
            ImportTarget { path: vec![seg_a.clone()], absolute: false, cfg: CfgExpr::False },
            1,
        )
        .map_err(TestCaseError::fail)?;
        prop_assert!(targets.is_empty());

        push_unique_target_bounded(
            &mut targets,
            ImportTarget { path: vec![seg_a.clone()], absolute: false, cfg: CfgExpr::Atom("x".to_owned()) },
            1,
        )
        .map_err(TestCaseError::fail)?;
        push_unique_target_bounded(
            &mut targets,
            ImportTarget { path: vec![seg_a], absolute: false, cfg: CfgExpr::Atom("y".to_owned()) },
            1,
        )
        .map_err(TestCaseError::fail)?;
        prop_assert_eq!(targets.len(), 1);
        let overflow_t = push_unique_target_bounded(
            &mut targets,
            ImportTarget { path: vec![format!("{seg_b}_extra")], absolute: true, cfg: CfgExpr::True },
            1,
        )
        .is_err();
        prop_assert!(overflow_t);
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(4))]

    #[test]
    fn crate_export_graph_resolves_reexports_globs_cfgs_and_depth_cutoffs(
        crate_id in ident_slug(),
    ) {
        let empty = CrateExportGraph::default();
        prop_assert_eq!(empty.public_export_paths_for(&crate_id, &["T".to_owned()]), Ok(Vec::new()));

        let mut g = CrateExportGraph::default();
        let root_src = parse_file_tc(concat!(
            "#[cfg(test)] pub struct Ignored;\n",
            "pub trait RootTrait {}\n",
            "pub type Pair = (u8, u8);\n",
            "pub type AliasTarget = crate::target::T;\n",
            "type QSelf = <Foo as Bar>::Assoc;\n",
            "trait MyAlias = Copy;\n",
            "enum MyEnum { A }\n",
            "union MyUnion { a: u8 }\n",
            "#[cfg(feature = \"a\")] struct Dup;\n",
            "#[cfg(feature = \"b\")] struct Dup;\n",
            "#[cfg(feature = \"a\")] pub mod m {}\n",
            "#[cfg(not(feature = \"a\"))] mod m {}\n",
            "pub extern crate ext_a as ext_alias;\n",
            "use ::core::fmt::Debug as PrivAbs;\n",
            "pub use ::*;\n",
            "pub use super::BeyondRoot;\n",
            "use foo::bar as foo;\n",
            "pub use foo::Baz;\n",
            "#[cfg(feature = \"a\")] use target as cond_alias;\n",
            "#[cfg(not(feature = \"a\"))] pub use cond_alias::T as ContraT;\n",
            "pub use cond_alias::T as PartialT;\n",
            "#[cfg(feature = \"x\")] use target as same_priv;\n",
            "#[cfg(feature = \"y\")] use target as same_priv;\n",
            "pub use ::foo::*;\n",
            "pub use foo::*;\n",
            "pub use unknown_crate::*;\n",
            "use g1::*;\n",
            "#[cfg(feature = \"a\")] pub use g1::*;\n",
            "#[cfg(feature = \"b\")] pub use g2::*;\n",
            "#[cfg(not(feature = \"a\"))] pub use g3::*;\n",
            "#[cfg(feature = \"a\")] pub use g1::*;\n",
            "pub use g_mod::*;\n",
            "pub use via_glob_mod::T as ViaGlob;\n",
            "#[cfg(feature = \"a\")] pub use via_glob_mod::OpaqueViaGlob as ViaGlobOpaque;\n",
            "#[cfg(not(feature = \"a\"))] pub use via_glob_mod::T as ViaGlobContra;\n",
            "#[cfg(feature = \"x\")] pub use target as dual;\n",
            "#[cfg(feature = \"y\")] pub use g_dual::*;\n",
            "pub use target as dual_same;\n",
            "pub use g_dual_same::*;\n",
            "pub mod sub { #[cfg(not(feature = \"a\"))] pub struct T; pub mod child { pub struct Z; } pub use child::Z; pub use unknown_rel::W; }\n",
            "#[cfg(feature = \"a\")] pub use crate::sub::T as SubT;\n",
            "pub mod m1 { pub struct X; pub use crate::target as b; }\n",
            "pub mod m2 { pub struct X; pub use crate::target as b; }\n",
            "pub mod target { pub struct T; }\n",
            "pub mod ambig { #[cfg(feature = \"a\")] pub use super::m1::*; pub use super::m2::*; }\n",
            "#[cfg(not(feature = \"a\"))] pub use crate::ambig::X as ReXContra;\n",
            "pub use crate::ambig::X as ReX;\n",
            "pub mod chain_b { pub struct CX; pub struct CY; }\n",
            "pub mod chain_a { pub use crate::chain_b::*; #[cfg(feature = \"p\")] pub struct CX; }\n",
            "pub use chain_a::*;\n",
            "#[cfg(feature = \"q\")] pub struct CX;\n",
            "pub struct CY;\n",
            "pub use external_crate::m as ext_m;\n",
            "pub use crate::ext_m::*;\n",
            "pub struct S;\n",
            "pub use crate::S::*;\n",
            "#[cfg(all(feature = \"p\", feature = \"q\"))] pub use crate::m1 as a;\n",
            "#[cfg(feature = \"q\")] pub use crate::m2 as a;\n",
            "#[cfg(feature = \"q\")] pub use crate::m1 as a_rev;\n",
            "#[cfg(all(feature = \"p\", feature = \"q\"))] pub use crate::m2 as a_rev;\n",
            "#[cfg(feature = \"a\")] pub mod gated_sub {}\n",
            "pub mod src_g { pub struct H; }\n",
            "#[cfg(feature = \"x\")] use crate::target as dup_t;\n",
            "#[cfg(feature = \"y\")] use self::target as dup_t;\n",
            "pub use dup_t::T as DupT;\n",
        ))?;
        g.record_from_module_items(&[], &root_src.items, &CfgExpr::True);
        for item in &root_src.items {
            if let syn::Item::Mod(m) = item
                && let Some((_, items)) = &m.content
            {
                let m_cfg = conjoin_attrs_cfg(&CfgExpr::True, &m.attrs).unwrap_or(CfgExpr::True);
                g.record_from_module_items(&[m.ident.to_string()], items, &m_cfg);
            }
        }
        g.record_from_module_items(
            &["gated_sub".to_owned()],
            &parse_file_tc(
                "#[cfg(not(feature = \"a\"))] pub struct G;\n#[cfg(not(feature = \"a\"))] pub use crate::src_g::*;\n",
            )?
            .items,
            &CfgExpr::True,
        );
        g.record_from_module_items(
            &["g1".to_owned()],
            &parse_file_tc("pub use crate::target::T;\npub use crate::target::T as Disjoint;\n")?.items,
            &CfgExpr::True,
        );
        g.record_from_module_items(
            &["g2".to_owned()],
            &parse_file_tc("pub use crate::target::T;\n")?.items,
            &CfgExpr::True,
        );
        g.record_from_module_items(
            &["g3".to_owned()],
            &parse_file_tc("pub struct Disjoint;\n")?.items,
            &CfgExpr::True,
        );
        g.record_from_module_items(
            &["g_mod".to_owned()],
            &parse_file_tc("#[cfg(feature = \"a\")] pub use crate::target as via_glob_mod;\npub mod empty_mod {}\n")?.items,
            &CfgExpr::True,
        );
        g.record_from_module_items(
            &["g_dual".to_owned()],
            &parse_file_tc("pub use crate::target as dual;\n")?.items,
            &CfgExpr::True,
        );
        g.record_from_module_items(
            &["g_dual_same".to_owned()],
            &parse_file_tc("pub use crate::target as dual_same;\n")?.items,
            &CfgExpr::True,
        );

        let pub_paths = g
            .public_export_paths_for(&crate_id, &["target".to_owned(), "T".to_owned()])
            .map_err(TestCaseError::fail)?;
        prop_assert!(!pub_paths.is_empty());
        let priv_paths = g
            .export_paths_for(&crate_id, &["sub".to_owned(), "T".to_owned()], true)
            .map_err(TestCaseError::fail)?;
        prop_assert!(!priv_paths.is_empty());

        // Dedicated 2-level glob chain where explicit_exports settles before glob_exports.
        let mut g_glob2 = CrateExportGraph::default();
        g_glob2.record_from_module_items(
            &[],
            &parse_file_tc("pub mod a;\npub mod b;\npub use crate::a::*;\n")?.items,
            &CfgExpr::True,
        );
        g_glob2.record_from_module_items(
            &["a".to_owned()],
            &parse_file_tc("pub use crate::b::*;\n")?.items,
            &CfgExpr::True,
        );
        g_glob2.record_from_module_items(
            &["b".to_owned()],
            &parse_file_tc("pub struct Leaf;\n")?.items,
            &CfgExpr::True,
        );
        let glob2_paths = g_glob2
            .public_export_paths_for(&crate_id, &["b".to_owned(), "Leaf".to_owned()])
            .map_err(TestCaseError::fail)?;
        prop_assert!(glob2_paths.iter().any(|(p, _)| p == &[crate_id.clone(), "Leaf".to_owned()]));

        // Cutoff 1: private alias chain > 8 in explicit use and glob use.
        for tail in ["pub use a0::X;\n", "pub use a0::*;\n"] {
            let chain_src = format!(
                "use a1 as a0; use a2 as a1; use a3 as a2; use a4 as a3;\n\
                use a5 as a4; use a6 as a5; use a7 as a6; use a8 as a7; use a9 as a8;\n{tail}"
            );
            let mut gc = CrateExportGraph::default();
            gc.record_from_module_items(&[], &parse_file_tc(&chain_src)?.items, &CfgExpr::True);
            let err = gc.public_export_paths_for(&crate_id, &["X".to_owned()]).is_err();
            prop_assert!(err);
        }

        // Cutoff 2: reexport fixpoint non-convergence (18 hops).
        let mut hop_src = String::from("pub struct H0;\n");
        for i in 0..18 {
            let _ = writeln!(hop_src, "pub use self::H{i} as H{};", i + 1);
        }
        let mut gh = CrateExportGraph::default();
        gh.record_from_module_items(&[], &parse_file_tc(&hop_src)?.items, &CfgExpr::True);
        let hop_err = gh.public_export_paths_for(&crate_id, &["H0".to_owned()]).is_err();
        prop_assert!(hop_err);

        // Cutoff 3: export path depth > 8 nested public modules.
        let mut gd = CrateExportGraph::default();
        let mut mod_path = Vec::new();
        for i in 0..=9 {
            let next = format!("m{i}");
            let f = parse_file_tc(&format!("pub mod {next} {{}}\n"))?;
            gd.record_from_module_items(&mod_path, &f.items, &CfgExpr::True);
            mod_path.push(next);
        }
        gd.record_from_module_items(&mod_path, &parse_file_tc("pub struct Leaf;\n")?.items, &CfgExpr::True);
        let depth_err = gd.public_export_paths_for(&crate_id, &["Leaf".to_owned()]).is_err();
        prop_assert!(depth_err);
    }

    #[test]
    fn import_scope_resolves_aliases_shadowing_includes_and_type_aliases(
        crate_id in ident_slug(),
    ) {
        let root_file = parse_file_tc(concat!(
            "#[cfg(test)] struct TestOnly;\n",
            "trait MyTrait {}\n",
            "mod local_mod {}\n",
            "trait TA = Copy;\n",
            "enum En { A }\n",
            "union Un { a: u8 }\n",
            "struct LocalS;\n",
            "#[cfg(feature = \"a\")] struct DupLocal;\n",
            "#[cfg(feature = \"b\")] struct DupLocal;\n",
            "#[cfg(feature = \"a\")] struct GatedLocal;\n",
            "use self::LocalS as SelfLocalAlias;\n",
            "use local_mod::SubItem;\n",
            "use demo_rt as rt_glob;\n",
            "use rt_glob::*;\n",
            "use super::*;\n",
            "use super;\n",
            "use super::RootSuper;\n",
            "use self;\n",
            "use self::*;\n",
            "use ::*;\n",
            "use ::abs_crate::Abs;\n",
            "use crate::LocalS as CrateLocal;\n",
            "use foo::bar as foo;\n",
            "#[cfg(feature = \"a\")] use demo_rt as cond_rt;\n",
            "#[cfg(not(feature = \"a\"))] use cond_rt::Clock as ContraClock;\n",
            "#[cfg(feature = \"a\")] use demo_rt::*;\n",
            "#[cfg(feature = \"a\")] use only_a_glob::*;\n",
            "#[cfg(not(feature = \"a\"))] use self::Other as ContraSelf;\n",
            "use demo_rt::clock::*;\n",
            "use self::clock::*;\n",
            "#[cfg(feature = \"x\")] use ext::Same as DupAlias;\n",
            "#[cfg(feature = \"y\")] use ext::Same as DupAlias;\n",
            "pub use demo_rt::SystemClock as ParentAlias;\n",
            "#[cfg(feature = \"a\")] use ext::Bar;\n",
        ))?;
        let root_scope = ImportScope::from_items(&crate_id, &[], None, false, &CfgExpr::True, &root_file.items)
            .map_err(TestCaseError::fail)?;

        prop_assert_eq!(root_scope.resolve_segments(&["a".to_owned()], &CfgExpr::False), Ok(Vec::new()));
        prop_assert_eq!(root_scope.resolve_segments(&[], &CfgExpr::True), Ok(Vec::new()));
        prop_assert_eq!(root_scope.resolve_segments(&["super".to_owned()], &CfgExpr::True), Ok(Vec::new()));
        prop_assert_eq!(
            root_scope.resolve_segments(&["super".to_owned(), "X".to_owned()], &CfgExpr::True),
            Ok(vec![(vec!["X".to_owned()], CfgExpr::True)])
        );
        let crate_res = root_scope
            .resolve_segments(&["crate".to_owned(), "LocalS".to_owned()], &CfgExpr::True)
            .map_err(TestCaseError::fail)?;
        prop_assert_eq!(crate_res, vec![(vec![crate_id.clone(), "LocalS".to_owned()], CfgExpr::True)]);
        let path_a: syn::Path = syn::parse_str("a::b").map_err(|e| TestCaseError::fail(e.to_string()))?;
        let path_abs: syn::Path = syn::parse_str("::a::b").map_err(|e| TestCaseError::fail(e.to_string()))?;
        prop_assert_eq!(root_scope.resolve_path(&path_a, &CfgExpr::False), Ok(Vec::new()));
        prop_assert_eq!(
            root_scope.resolve_path(&path_abs, &CfgExpr::True),
            Ok(vec![(vec!["a".to_owned(), "b".to_owned()], CfgExpr::True)])
        );
        let not_a = CfgExpr::Atom("feature=\"a\"".to_owned()).negate();
        drop(root_scope.resolve_segments(&["self".to_owned(), "unknown".to_owned(), "P".to_owned()], &not_a));
        drop(root_scope.resolve_segments(&["Bar".to_owned()], &not_a));
        drop(root_scope.resolve_segments(&["GatedLocal".to_owned()], &not_a));

        // Child module + grand-child super::super::* + function block scope shadowing.
        let child_file = parse_file_tc("use *;\nuse super::*;\nuse self::ParentAlias as ViaSuperGlob;\n")?;
        let child_scope = ImportScope::from_items(
            &crate_id,
            &["child".to_owned()],
            Some(&root_scope),
            false,
            &CfgExpr::True,
            &child_file.items,
        )
        .map_err(TestCaseError::fail)?;
        let via_super = child_scope
            .resolve_segments(&["ParentAlias".to_owned()], &CfgExpr::True)
            .map_err(TestCaseError::fail)?;
        prop_assert!(!via_super.is_empty());
        let bar_not_a = child_scope
            .resolve_segments(&["Bar".to_owned()], &not_a)
            .map_err(TestCaseError::fail)?;
        let leaked_bar = bar_not_a.iter().any(|(p, _)| p == &["ext", "Bar"]);
        prop_assert!(!leaked_bar);
        let grand_file = parse_file_tc("use super::super::*;\nuse super::ParentAlias;\n")?;
        let _grand_scope = ImportScope::from_items(
            &crate_id,
            &["child".to_owned(), "grand".to_owned()],
            Some(&child_scope),
            false,
            &CfgExpr::True,
            &grand_file.items,
        )
        .map_err(TestCaseError::fail)?;

        let fn_file = parse_file_tc(concat!(
            "#[cfg(feature = \"a\")] struct LocalS;\n",
            "#[cfg(feature = \"a\")] struct ViaSuperGlob;\n",
            "#[cfg(feature = \"a\")] struct ParentAlias;\n",
            "use self::*;\n",
            "use self::ParentAlias as BlockSelf;\n",
        ))?;
        let fn_scope = ImportScope::from_items(
            &crate_id,
            &["child".to_owned()],
            Some(&child_scope),
            true,
            &CfgExpr::True,
            &fn_file.items,
        )
        .map_err(TestCaseError::fail)?;
        let _nested_fn = ImportScope::from_items(
            &crate_id,
            &["child".to_owned()],
            Some(&fn_scope),
            true,
            &CfgExpr::True,
            &parse_file_tc("struct LocalS;\n")?.items,
        )
        .map_err(TestCaseError::fail)?;
        let _root_block = ImportScope::from_items(
            &crate_id,
            &[],
            None,
            true,
            &CfgExpr::True,
            &parse_file_tc("struct LocalS;\n")?.items,
        )
        .map_err(TestCaseError::fail)?;

        // Chained alias non-convergence (> 8 iterations).
        let mut chain_src = String::from("use demo_rt as a0;\n");
        for i in 1..=260 {
            let _ = writeln!(chain_src, "use a{} as a{i};", i - 1);
        }
        let chain_err = ImportScope::from_items(
            &crate_id,
            &[],
            None,
            false,
            &CfgExpr::True,
            &parse_file_tc(&chain_src)?.items,
        )
        .is_err();
        prop_assert!(chain_err);

        // absorb_included_items + cache + extra_type_aliases + error paths.
        let dir = PropTempDir::new("includes")?;
        dir.write_bytes("src/bad_utf8.inc", &[0xff])?;
        dir.write("src/bad_syntax.inc", "fn broken( {")?;
        dir.write("src/cfg_test.inc", "#![cfg(test)]\nstruct Ign;\n")?;
        dir.write("src/cycle.inc", "include!(\"cycle.inc\");\n")?;
        dir.write("src/good.inc", "type IncAlias = demo_rt::SystemClock;\nuse demo_rt::Clock;\n")?;
        let mut inc_scope = ImportScope::from_items(&crate_id, &[], None, false, &CfgExpr::True, &[])
            .map_err(TestCaseError::fail)?;
        for bad_inc in [
            "include!(\"missing.inc\");\n",
            "include!(\"bad_utf8.inc\");\n",
            "include!(\"bad_syntax.inc\");\n",
        ] {
            let mut active = BTreeSet::new();
            let err = inc_scope
                .absorb_included_items(
                    &dir.path,
                    &dir.path.join("src/lib.rs"),
                    &dir.path.join("src"),
                    &CfgExpr::True,
                    &parse_file_tc(bad_inc)?.items,
                    false,
                    &mut active,
                    None,
                )
                .is_err();
            prop_assert!(err);
        }
        let ok_inc = parse_file_tc(concat!(
            "#[cfg(test)] include!(\"missing.inc\");\n",
            "struct Plain;\n",
            "println!(\"not include\");\n",
            "include!(\"cfg_test.inc\");\n",
            "include!(\"cycle.inc\");\n",
            "include!(\"good.inc\");\n",
        ))?;
        let mut active = BTreeSet::new();
        let mut extra_aliases = Vec::new();
        let mut cache = BTreeMap::new();
        inc_scope
            .absorb_included_items_with_cache(
                &dir.path,
                &dir.path.join("src/lib.rs"),
                &dir.path.join("src"),
                &CfgExpr::True,
                &ok_inc.items,
                false,
                &mut active,
                Some(&mut extra_aliases),
                Some(&mut cache),
            )
            .map_err(TestCaseError::fail)?;
        prop_assert_eq!(extra_aliases.len(), 1);
        prop_assert_eq!(cache.len(), 2);

        // extend_scope_with_type_aliases: empty, benign, self-local, extra_aliases, and non-converging.
        let mut empty_ta_scope =
            ImportScope::from_items(&crate_id, &[], None, false, &CfgExpr::True, &[])
                .map_err(TestCaseError::fail)?;
        extend_scope_with_type_aliases(&mut empty_ta_scope, &[], &[], &CfgExpr::True)
            .map_err(TestCaseError::fail)?;
        let benign = parse_file_tc(concat!(
            "#[cfg(test)] type TestT = u8;\n",
            "type Q = <Foo as Bar>::Assoc;\n",
            "type Tup = (u8, u8);\n",
            "type SelfA = SelfA;\n",
            "type GoodAlias = demo_rt::SystemClock;\n",
        ))?;
        let mut ta_scope =
            ImportScope::from_items(&crate_id, &[], None, false, &CfgExpr::True, &benign.items)
                .map_err(TestCaseError::fail)?;
        extend_scope_with_type_aliases(&mut ta_scope, &benign.items, &extra_aliases, &CfgExpr::True)
            .map_err(TestCaseError::fail)?;
        let grow = parse_file_tc("type Grow = Grow::Sub;\n")?;
        let mut grow_scope = ImportScope::from_items(&crate_id, &[], None, false, &CfgExpr::True, &grow.items)
            .map_err(TestCaseError::fail)?;
        let grow_err = extend_scope_with_type_aliases(&mut grow_scope, &grow.items, &[], &CfgExpr::True).is_err();
        prop_assert!(grow_err);
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(1))]

    #[test]
    fn export_graph_enforces_4096_candidate_limits_fail_closed(_seed_tag in ident_slug()) {
        check_export_graph_overflow_cases()?;
    }

    #[test]
    fn import_scope_enforces_4096_candidate_limits_fail_closed(_seed_tag in ident_slug()) {
        check_scope_4096_overflow_cases()?;
    }

    #[test]
    fn expand_alias_and_includes_enforce_4096_limits_fail_closed(_seed_tag in ident_slug()) {
        check_expand_alias_4096_overflow_cases()?;

        let dir = PropTempDir::new("inc-limits")?;
        let mut inc_globs = String::new();
        for i in 0..4097 {
            let _ = writeln!(inc_globs, "use ig{i}::*;");
        }
        let mut inc_chain = String::new();
        for i in 0..260 {
            let _ = writeln!(inc_chain, "use a{} as a{i};", i + 1);
        }
        dir.write("src/globs.inc", &inc_globs)?;
        dir.write("src/chain.inc", &inc_chain)?;
        for inc_name in ["globs.inc", "chain.inc"] {
            let mut s = ImportScope::from_items("demo", &[], None, false, &CfgExpr::True, &[])
                .map_err(TestCaseError::fail)?;
            let parsed = parse_file_tc(&format!("include!(\"{inc_name}\");\n"))?;
            let mut active = BTreeSet::new();
            let err = s
                .absorb_included_items(
                    &dir.path,
                    &dir.path.join("src/lib.rs"),
                    &dir.path.join("src"),
                    &CfgExpr::True,
                    &parsed.items,
                    false,
                    &mut active,
                    None,
                )
                .is_err();
            prop_assert!(err);
        }
    }
}
