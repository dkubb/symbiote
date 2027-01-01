use std::fs;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use proptest::prelude::*;

use super::{check_generic_json_schema_id, find_generic_json_schema_impl_missing_schema_id};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

struct PropTempDir {
    path: PathBuf,
}

impl PropTempDir {
    fn new(label: &str) -> Result<Self, TestCaseError> {
        let pid = std::process::id();
        let base = std::env::temp_dir();
        for _ in 0..64 {
            let id = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = base.join(format!("symbiote-prop-jschema-{label}-{pid}-{id}"));
            match fs::create_dir(&path) {
                Ok(()) => return Ok(Self { path }),
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                Err(err) => {
                    return Err(TestCaseError::fail(format!(
                        "failed to create temp dir `{}`: {err}",
                        path.display()
                    )));
                }
            }
        }
        Err(TestCaseError::fail("exhausted temp dir attempts"))
    }

    fn write(&self, rel: &str, content: &str) -> Result<(), TestCaseError> {
        self.write_bytes(rel, content.as_bytes())
    }

    fn write_bytes(&self, rel: &str, content: &[u8]) -> Result<(), TestCaseError> {
        let target = self.path.join(rel);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).map_err(|err| TestCaseError::fail(err.to_string()))?;
        }
        fs::write(&target, content).map_err(|err| TestCaseError::fail(err.to_string()))
    }
}

impl Drop for PropTempDir {
    fn drop(&mut self) {
        drop(fs::remove_dir_all(&self.path));
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(6))]

    #[test]
    fn generic_impl_requires_unconditional_schema_id_iff_type_or_const_param(
        ty_name in "[A-Z][a-zA-Z]{2,8}",
        has_schema_id in any::<bool>(),
        is_cfg_gated in any::<bool>(),
        generic_kind in 0u8..4,
    ) {
        let (generics, ty_args, requires_id) = match generic_kind {
            0 => ("", "", false),
            1 => ("<'a>", "<'a>", false),
            2 => ("<T>", "<T>", true),
            _ => ("<const N: usize>", "<N>", true),
        };
        let method = if has_schema_id {
            if is_cfg_gated {
                "#[cfg(feature = \"serde\")] fn schema_id() -> &'static str { \"x\" }"
            } else {
                "fn schema_id() -> &'static str { \"x\" }"
            }
        } else {
            "fn schema_name() -> &'static str { \"x\" }"
        };
        let src = format!(
            "impl{generics} schemars::JsonSchema for {ty_name}{ty_args} {{ {method} }}\n"
        );
        let res = find_generic_json_schema_impl_missing_schema_id(&src)
            .map_err(TestCaseError::fail)?;
        let expected_violation = requires_id && (!has_schema_id || is_cfg_gated);
        prop_assert_eq!(res.is_some(), expected_violation);
    }

    #[test]
    fn import_graph_aliases_reexports_and_cfg_attr_gating_are_tracked_soundly(
        alias in "[A-Z][a-z]{2,6}Js",
        ty_name in "[A-Z][a-z]{2,6}Wrap",
    ) {
        // Syntax error fails closed.
        let syn_err = find_generic_json_schema_impl_missing_schema_id("struct Broken(");
        prop_assert!(syn_err.is_err());

        // Scoped alias does not leak out of child module; harmless cfg_attr passes.
        let clean_src = format!(
            concat!(
                "pub mod sub {{ pub use schemars::JsonSchema as {alias}; }}\n",
                "impl<T> {alias} for {ty_name}<T> {{}}\n",
                "impl<T> schemars::JsonSchema for {ty_name}<[T; 1 << 1]> {{\n",
                "    const K: u8 = 1;\n",
                "    #[cfg_attr(test, allow(dead_code))]\n",
                "    #[cfg_attr(feature = \"x\", allow(dead_code))]\n",
                "    #[cfg_attr]\n",
                "    #[cfg_attr(all())]\n",
                "    #[cfg_attr(all(), bad = = (not_a_cfg))]\n",
                "    fn schema_id() {{}}\n",
                "}}\n",
                "mod cyc_a {{ pub use super::cyc_b as b; }}\n",
                "mod cyc_b {{ pub use super::cyc_a as a; }}\n",
                "use crate::*;\n",
                "use self::*;\n",
                "use super::super::missing;\n",
                "use crate::JsonSchema::*;\n",
                "use schemars::*;\n",
                "use ::SingleLeading;\n",
                "use SingleOther;\n",
                "mod sub2 {{ pub use schemars; pub use schemars::JsonSchema; }}\n",
                "use sub2::schemars::JsonSchema::*;\n",
                "use sub2::JsonSchema::*;\n",
                "use super::super::Alias as _;\n",
                "mod a {{ pub mod b {{}} }}\n",
                "impl<T> super::super::Missing for {ty_name}<T> {{}}\n",
                "impl<T> ::other::Trait for {ty_name}<T> {{}}\n",
                "impl<T> a::b::Missing for {ty_name}<T> {{}}\n",
                "impl<T> {ty_name}<T> {{}}\n",
            ),
            alias = alias,
            ty_name = ty_name,
        );
        let clean_res = find_generic_json_schema_impl_missing_schema_id(&clean_src)
            .map_err(TestCaseError::fail)?;
        prop_assert_eq!(clean_res, None);

        // Every alias / reexport / cfg-gating form must detect missing unconditional schema_id.
        let must_catch = [
            format!("impl<T> schemars::r#JsonSchema for {ty_name}<T, {{ 1 + 1 }}> {{}}"),
            format!(
                "impl<T> schemars::JsonSchema for {ty_name}<T> {{ #[core::cfg(any())] fn schema_id() {{}} }}"
            ),
            format!(
                "impl<T> schemars::JsonSchema for {ty_name}<T> {{ #[core::cfg_attr(all(), std::cfg_attr(all(), core::cfg(feature = \"x\")))] fn schema_id() {{}} }}"
            ),
            format!(
                "impl<T> schemars::JsonSchema for {ty_name}<T> {{ #[cfg_attr(all(), bad = = (cfg))] fn schema_id() {{}} }}"
            ),
            format!(
                "mod a {{ pub use schemars::JsonSchema as {alias}; }}\nuse self::a::{alias};\nimpl<T> {alias} for {ty_name}<T> {{}}"
            ),
            format!(
                "mod u;\nuse self::u::JsonSchema as {alias};\nimpl<T> {alias} for {ty_name}<T> {{}}"
            ),
            format!(
                "mod inner {{ use super::missing::JsonSchema as {alias}; impl<T> {alias} for {ty_name}<T> {{}} }}"
            ),
            format!(
                "mod a {{}}\nuse a::missing::JsonSchema as {alias};\nimpl<T> {alias} for {ty_name}<T> {{}}"
            ),
            format!(
                "mod a {{ pub use schemars as s; }}\nuse a::s as s2;\nuse s2::JsonSchema as {alias};\nimpl<T> {alias} for {ty_name}<T> {{}}"
            ),
            format!(
                "mod a {{ pub use schemars as s; }}\nuse a::s::JsonSchema as {alias};\nimpl<T> {alias} for {ty_name}<T> {{}}"
            ),
            format!(
                "mod a {{ pub mod b {{ pub use schemars::JsonSchema as {alias}; }} }}\nuse a::b::*;\nimpl<T> {alias} for {ty_name}<T> {{}}"
            ),
            format!(
                "use ::schemars as s;\nuse s::JsonSchema as {alias};\nimpl<T> {alias} for {ty_name}<T> {{}}"
            ),
            format!(
                "use ::schemars::JsonSchema as {alias};\nimpl<T> {alias} for {ty_name}<T> {{}}"
            ),
            format!(
                "use other::api::JsonSchema as {alias};\nimpl<T> {alias} for {ty_name}<T> {{}}"
            ),
            format!(
                "use schemars::JsonSchema as {alias};\nuse {alias} as {alias}2;\nimpl<T> {alias}2 for {ty_name}<T> {{}}"
            ),
            format!(
                "mod exports {{ pub use super::defs::{alias}; }}\nmod defs {{ pub use schemars::JsonSchema as {alias}; }}\nuse crate::exports::{alias};\nimpl<T> {alias} for {ty_name}<T> {{}}"
            ),
            format!(
                "mod a {{ pub use schemars::JsonSchema as {alias}; }}\nuse a as e;\nimpl<T> e::{alias} for {ty_name}<T> {{}}"
            ),
            format!(
                "mod a {{ pub use schemars::JsonSchema as {alias}; }}\nimpl<T> self::a::{alias} for {ty_name}<T> {{}}"
            ),
            format!(
                "use schemars::JsonSchema as {alias};\nmod inner {{ impl<T> super::{alias} for {ty_name}<T> {{}} }}"
            ),
            format!(
                "mod a {{ pub use schemars::JsonSchema as {alias}; }}\nimpl<T> crate::a::{alias} for {ty_name}<T> {{}}"
            ),
            format!(
                "pub mod a {{ pub use crate::a as x; pub use schemars::JsonSchema as {alias}; }}\nimpl<T> a::x::{alias} for {ty_name}<T> {{}}"
            ),
            format!(
                "mod defs;\nuse crate::defs::JsonSchema as {alias};\nimpl<T> {alias} for {ty_name}<T> {{}}"
            ),
        ];
        for src in must_catch {
            let hit = find_generic_json_schema_impl_missing_schema_id(&src)
                .map_err(TestCaseError::fail)?;
            prop_assert!(hit.is_some());
        }
    }

    #[test]
    fn ast_containers_macros_and_token_scanner_detect_nested_impls_without_false_positives(
        ty_name in "[A-Z][a-z]{2,6}Item",
    ) {
        // Violations in all item/impl/trait/fn/const/static/stmt/expr/macro/token forms.
        let violations = [
            format!("fn f() {{ impl<T> schemars::JsonSchema for {ty_name}<T> {{}} }}"),
            format!("const _: () = {{ impl<T> schemars::JsonSchema for {ty_name}<T> {{}} }};"),
            format!("static S: () = {{ use schemars::JsonSchema as JS; impl<const N: usize> JS for {ty_name}<N> {{}} }};"),
            format!("struct H; impl H {{ fn f() {{ impl<T> schemars::JsonSchema for {ty_name}<T> {{}} }} }}"),
            format!("struct H; impl H {{ const C: () = {{ impl<T> schemars::JsonSchema for {ty_name}<T> {{}} }}; }}"),
            format!("struct H; impl H {{ m!(impl<T> schemars::JsonSchema for {ty_name}<T> {{}}); }}"),
            format!("trait Tr {{ fn f() {{ impl<T> schemars::JsonSchema for {ty_name}<T> {{}} }} }}"),
            format!("trait Tr {{ const C: () = {{ impl<T> schemars::JsonSchema for {ty_name}<T> {{}} }}; }}"),
            format!("trait Tr {{ m!(impl<T> schemars::JsonSchema for {ty_name}<T> {{}}); }}"),
            format!("fn f() {{ let _ = {{ impl<T> schemars::JsonSchema for {ty_name}<T> {{}} }}; }}"),
            format!("fn f(o: Option<u8>) {{ let Some(_) = o else {{ impl<T> schemars::JsonSchema for {ty_name}<T> {{}} return; }}; }}"),
            format!("fn f() {{ {{ impl<T> schemars::JsonSchema for {ty_name}<T> {{}} }} }}"),
            format!("fn f() {{ m!(impl<T> schemars::JsonSchema for {ty_name}<T> {{}}); }}"),
            format!("const C: () = m!(impl<T> schemars::JsonSchema for {ty_name}<T> {{}} ???);"),
            format!("const C: ((), ()) = ({{ impl<T> schemars::JsonSchema for {ty_name}<T> {{}} }}, {{ impl<T> schemars::JsonSchema for {ty_name}<T> {{}} }});"),
            format!("const C: ((), ()) = (m!(impl<T> schemars::JsonSchema for {ty_name}<T> {{}} ???), m!(impl<T> schemars::JsonSchema for {ty_name}<T> {{}} ???));"),
            "macro_rules! mk { ($ty:ident) => { impl<T> $crate::schemars::JsonSchema for $ty<T> {} }; }".to_owned(),
            "pub mod defs { pub use schemars::JsonSchema as JS; }\nmacro_rules! mk { ($ty:ident) => { use $crate::defs as d; impl<T> d::JS for $ty<T> {} }; }".to_owned(),
            format!("cfg_if! {{ if #[cfg(feature = \"s\")] {{ impl<T> schemars::JsonSchema for {ty_name}<T> {{}} }} }}"),
            format!("macro_rules! pass {{ ($($t:tt)*) => {{ $($t)* }}; }}\npass!(impl<T> schemars::JsonSchema for {ty_name}<T> {{}});"),
            format!("macro_rules! fwd {{ ($t:ident) => {{ impl<T> schemars::JsonSchema for $t<T> {{}} }}; }}\nfwd!(impl<T> schemars::JsonSchema for {ty_name}<T> {{}} ???);"),
            format!("macro_rules! eat {{ ($x:ident) => {{ struct $x; }}; }}\nwrap!(foo::eat!(impl<T> schemars::JsonSchema for {ty_name}<T> {{}} ???) ???);"),
            format!("wrap!(macro_rules! inner {{ () => {{ impl<T> schemars::JsonSchema for {ty_name}<T> {{}} }}; }} ???);"),
            format!("wrap!(impl<'a, T: Fn() -> i32> ::schemars::JsonSchema<T> for {ty_name}<T> where T: Fn() -> i32 {{ #![allow(all)] #[bad = = (cfg)] fn schema_id() {{}} fn other() {{}} const K: u8 = 1; }} ???);"),
            format!("wrap!(impl<T: Foo<Bar>, U> schemars::JsonSchema for {ty_name}<T, U> {{}} ???);"),
            format!("wrap!(mod m {{ impl<T> schemars::JsonSchema for {ty_name}<T> {{}} }});"),
        ];
        for src in violations {
            let hit = find_generic_json_schema_impl_missing_schema_id(&src)
                .map_err(TestCaseError::fail)?;
            prop_assert!(hit.is_some());
        }

        // Clean / inert / non-forwarding macro and token edge cases must NOT false-positive.
        let clean = concat!(
            "struct CleanImpl;\n",
            "impl CleanImpl { type A = u8; fn f() { let _x: u8; let _ = (1, 2); } wrap!(struct Clean;); }\n",
            "trait CleanTr { fn no_body(); const C: u8; type A; fn f() { let _ = 1; } const D: u8 = 1; wrap!(struct Clean;); }\n",
            "static CLEAN_STATIC: u8 = 1;\n",
            "fn clean_fn(x: Option<()>) { let Some(()) = x else { return; }; wrap!(struct Clean;); }\n",
            "macro_rules! eat { ($x:ident) => { struct $x; }; }\n",
            "macro_rules! eat { ($x:ident, $y:ident) => { struct $x; }; }\n",
            "eat!(impl<T> schemars::JsonSchema for Ignored<T> {});\n",
            "const INERT: &str = stringify!(impl<T> schemars::JsonSchema for Ignored<T> {});\n",
            "wrap!(impl<T> schemars::JsonSchema);\n",
            "wrap!(eat!(impl<T> schemars::JsonSchema for X<T> {}) ???);\n",
            "wrap!(\n",
            "    let x = 1; eat!(impl<T> schemars::JsonSchema for X<T> {})\n",
            "    macro_rules! inner_ok { () => { struct S; }; }\n",
            "    stringify!(impl<T> schemars::JsonSchema for X<T> {})\n",
            "    other_mac!(struct Z;)\n",
            "    ::eat!(struct A;)\n",
            "    foo:+eat!(struct B;)\n",
            "    foo+:eat!(struct C;)\n",
            "    macro_rules + not_a_macro {}\n",
            "    impl Plain {}\n",
            "    impl + Foo {}\n",
            "    impl<T> {}\n",
            "    impl<T> Other for X<T> {}\n",
            "    impl<T> schemars::JsonSchema ;\n",
            "    impl<T> schemars::JsonSchema {}\n",
            "    impl<T> schemars::JsonSchema + ;\n",
            "    impl<T> schemars::JsonSchema for X<T> ;\n",
            "    impl<T> schemars::JsonSchema for X<T> { #[cfg(unix)] fn other() {} fn schema_id() {} }\n",
            "    impl<T> schemars::JsonSchema for X<T> { #[cfg(unix)] const C: u8 = 1; fn schema_id() {} }\n",
            "    impl<T> schemars::JsonSchema for X<T> where T: Fn() -> i32\n",
            "    impl<T\n",
            "    impl<Foo<A, B>, 'a> schemars::JsonSchema for X<'a> { fn schema_id() {} }\n",
            "    impl<, 'a> schemars::JsonSchema for X<'a> {}\n",
            "    impl<+ T, 'a> schemars::JsonSchema for X<'a> { fn schema_id() {} }\n",
            "    impl<'a, + T> schemars::JsonSchema for X<'a> { fn schema_id() {} }\n",
            "    impl<T> +crate::JsonSchema for X<T> {}\n",
            "    impl<T> $other::JsonSchema for X<T> {}\n",
            "    impl<T> $crate+::JsonSchema for X<T> {}\n",
            "    impl<T> $crate:+JsonSchema for X<T> {}\n",
            "    impl<T> +:JsonSchema for X<T> {}\n",
            "    impl<T> :+JsonSchema for X<T> {}\n",
            "    impl<T> Foo<T for X<T> {}\n",
            "    impl<T> Foo:+Bar for X<T> {}\n",
            "    impl<T> Foo+:Bar for X<T> {}\n",
            "    impl<T> schemars::JsonSchema ()\n",
            "    impl<T> for X<T> {}\n",
            "    impl<T> schemars::JsonSchema for Foo<;> { fn schema_id() {} }\n",
            "    impl<T> schemars::JsonSchema for Foo<{ 1 }> { fn schema_id() {} }\n",
            "    impl<T> schemars::JsonSchema for X<T> { #(not_bracket) #+[x] +![x] #![allow(all)] fn schema_id() {} }\n",
            "    ???\n",
            ");\n",
        );
        let clean_res = find_generic_json_schema_impl_missing_schema_id(clean)
            .map_err(TestCaseError::fail)?;
        prop_assert_eq!(clean_res, None);
    }

    #[test]
    fn multifile_module_loading_resolves_cross_file_aliases_and_fails_closed_on_io_errors(
        alias in "[A-Z][a-z]{2,6}Js",
    ) {
        let dir = PropTempDir::new("multifile")?;
        dir.write("crates/demo/src/defs.rs", &format!("pub use schemars::JsonSchema as {alias};\n"))?;
        dir.write(
            "crates/demo/src/consumer.rs",
            &format!("use crate::defs::{alias};\nimpl<T> {alias} for Wrap<T> {{ fn schema_id() {{}} }}\n"),
        )?;
        dir.write(
            "crates/demo/src/lib.rs",
            concat!(
                "pub mod defs;\n",
                "mod consumer;\n",
                "#[path = \"defs.rs\"] mod dup_defs;\n",
                "#[path = \"sub\"] pub mod inline_with_path { mod leaf; }\n",
                "mod missing;\n",
            ),
        )?;
        dir.write("crates/demo/src/sub/leaf.rs", "pub struct Leaf;\n")?;
        dir.write("crates/demo/src/README.md", "ignored non-rs\n")?;
        let ok_res = check_generic_json_schema_id(&dir.path);
        prop_assert_eq!(ok_res, Ok(()));

        // Missing schema_id in child file fails with file:line.
        dir.write(
            "crates/demo/src/consumer.rs",
            &format!("use crate::defs::{alias};\nimpl<T> {alias} for Wrap<T> {{}}\n"),
        )?;
        let child_err = check_generic_json_schema_id(&dir.path);
        let has_child = child_err.as_ref().is_err_and(|m| m.contains("consumer.rs:2"));
        prop_assert!(has_child);

        // Missing schema_id in root file fails with file:line.
        dir.write("crates/demo/src/lib.rs", "impl<T> schemars::JsonSchema for RootBad<T> {}\n")?;
        let root_err = check_generic_json_schema_id(&dir.path);
        let has_root = root_err.as_ref().is_err_and(|m| m.contains("lib.rs:1"));
        prop_assert!(has_root);

        // Syntax / UTF-8 errors in child, inline nested child, deep nested child, and root fail.
        dir.write("crates/demo/src/lib.rs", "pub mod defs;\n")?;
        dir.write("crates/demo/src/defs.rs", "struct Broken(")?;
        let bad_child_syn = check_generic_json_schema_id(&dir.path);
        prop_assert!(bad_child_syn.is_err());
        dir.write_bytes("crates/demo/src/defs.rs", &[0xff])?;
        let bad_child_utf8 = check_generic_json_schema_id(&dir.path);
        prop_assert!(bad_child_utf8.is_err());

        dir.write("crates/demo/src/lib.rs", "struct Broken(")?;
        let bad_root_syn = check_generic_json_schema_id(&dir.path);
        prop_assert!(bad_root_syn.is_err());
        dir.write_bytes("crates/demo/src/lib.rs", &[0xff])?;
        let bad_root_utf8 = check_generic_json_schema_id(&dir.path);
        prop_assert!(bad_root_utf8.is_err());

        let nested_err = PropTempDir::new("nested-err")?;
        nested_err.write("crates/demo/src/lib.rs", "mod inline_bad { mod bad_leaf; }\n")?;
        nested_err.write("crates/demo/src/inline_bad/bad_leaf.rs", "struct Broken(")?;
        let nested_res = check_generic_json_schema_id(&nested_err.path);
        prop_assert!(nested_res.is_err());

        let deep_err = PropTempDir::new("deep-err")?;
        deep_err.write("crates/demo/src/lib.rs", "mod outer;\n")?;
        deep_err.write("crates/demo/src/outer.rs", "mod inner;\n")?;
        deep_err.write("crates/demo/src/outer/inner.rs", "struct Broken(")?;
        let deep_res = check_generic_json_schema_id(&deep_err.path);
        prop_assert!(deep_res.is_err());

        let file_crates = PropTempDir::new("file-crates")?;
        file_crates.write("crates", "not a dir")?;
        let non_dir_res = check_generic_json_schema_id(&file_crates.path);
        prop_assert!(non_dir_res.is_err());
    }

    #[test]
    fn nested_scope_overlays_match_isomorphic_visibility_and_rollback_invariants(
        alias in "[A-Z][a-z]{2,6}Ov",
        ty_name in "[A-Z][a-z]{2,6}Ty",
        depth in 1usize..=4,
        leak_check in any::<bool>(),
    ) {
        use std::fmt::Write as _;

        // Nested blocks inherit outer aliases and mod edges without suffix fallback,
        // and local imports plus macro shadows roll back cleanly on scope exit.
        let mut src = String::from(
            "mod exports { pub use schemars::JsonSchema as BaseJS; }\n\
            macro_rules! eat { ($x:ident) => { struct $x; }; }\n\
            fn scoped() {\n",
        );
        let _ = write!(
            src,
            "    {{\n\
                 use exports as e;\n\
                 use e::BaseJS as {alias};\n\
                 macro_rules! local_eat {{ ($x:ident) => {{ struct $x; }}; }}\n\
                 macro_rules! eat {{ ($($t:tt)*) => {{ $($t)* }}; }}\n\
                 local_eat!(impl<T> {alias} for Ignored<T> {{}});\n\
                 eat!(impl<T> {alias} for OkWrap<T> {{ fn schema_id() {{}} }});\n",
        );
        for level in 0..depth {
            let _ = writeln!(src, "        {{ use std::fmt as fmt_{level};");
        }
        if leak_check {
            let _ = writeln!(src, "        impl<T> {alias} for {ty_name}<T> {{ fn schema_id() {{}} }}");
        } else {
            let _ = writeln!(src, "        impl<T> {alias} for {ty_name}<T> {{}}");
        }
        for _ in 0..depth {
            src.push_str("        }\n");
        }
        src.push_str("    }\n");
        let _ = write!(
            src,
            "    {{\n\
                 impl<T> {alias} for Unrelated<T> {{}}\n\
                 eat!(impl<T> schemars::JsonSchema for StillIgnored<T> {{}});\n\
             }}\n\
             wrap!(use schemars::JsonSchema as Tok{alias}; impl<T> Tok{alias} for OkTok<T> {{ fn schema_id() {{}} }} ???);\n\
             wrap!(impl<T> Tok{alias} for UnrelatedTok<T> {{}} ???);\n\
            }}\n",
        );
        let res = find_generic_json_schema_impl_missing_schema_id(&src)
            .map_err(TestCaseError::fail)?;
        if leak_check {
            prop_assert_eq!(res, None);
        } else {
            let expected_line = 11 + depth;
            prop_assert_eq!(res, Some(expected_line));
        }

        // Qualified path through an enclosing module alias inside a nested overlay is caught.
        let qual_src = format!(
            "mod exports {{ pub use schemars::JsonSchema as {alias}; }}\n\
             fn f() {{ use exports as e; {{ use std::fmt; impl<T> e::{alias} for {ty_name}<T> {{}} }} }}\n"
        );
        prop_assert_eq!(
            find_generic_json_schema_impl_missing_schema_id(&qual_src).map_err(TestCaseError::fail)?,
            Some(2)
        );

        // Block-local module glob export reaches an inline child mod via use super::* and fails.
        let glob_child_src = format!(
            "fn f() {{ mod le {{ pub use schemars::JsonSchema as {alias}; }} use le::*; mod inner {{ use super::*; impl<T> {alias} for {ty_name}<T> {{}} }} }}\n"
        );
        prop_assert_eq!(
            find_generic_json_schema_impl_missing_schema_id(&glob_child_src).map_err(TestCaseError::fail)?,
            Some(1)
        );

        // Nested item and token overlays inherit non-root parent module resolution for super:: paths.
        let item_parent_super = format!(
            "mod outer {{ use schemars::JsonSchema as {alias};\n\
             mod m {{ fn f() {{ use std::fmt; impl<T> super::{alias} for {ty_name}<T> {{}} }} }} }}\n"
        );
        prop_assert_eq!(
            find_generic_json_schema_impl_missing_schema_id(&item_parent_super)
                .map_err(TestCaseError::fail)?,
            Some(2)
        );
        let token_parent_super = format!(
            "mod outer {{ use schemars::JsonSchema as {alias};\n\
             mod m {{ wrap!(use std::fmt; impl<T> super::{alias} for {ty_name}<T> {{}} ???); }} }}\n"
        );
        prop_assert_eq!(
            find_generic_json_schema_impl_missing_schema_id(&token_parent_super)
                .map_err(TestCaseError::fail)?,
            Some(2)
        );

        // Token-level local use bindings inherit non-root enclosing function aliases.
        let tok_inherit = format!(
            "fn f() {{ use schemars::JsonSchema as {alias}; wrap!(use std::fmt; impl<T> {alias} for {ty_name}<T> {{}} ???); }}\n"
        );
        prop_assert_eq!(
            find_generic_json_schema_impl_missing_schema_id(&tok_inherit)
                .map_err(TestCaseError::fail)?,
            Some(1)
        );

        // Macro body resolves public crate:: exports without exposing private root aliases.
        let priv_mac = format!("use schemars::JsonSchema as {alias};\nsample! {{ impl<T> crate::{alias} for {ty_name}<T> {{}} }}\n");
        prop_assert_eq!(
            find_generic_json_schema_impl_missing_schema_id(&priv_mac).map_err(TestCaseError::fail)?,
            None
        );
        let pub_mac = format!("pub use schemars::JsonSchema as {alias};\nsample! {{ impl<T> crate::{alias} for {ty_name}<T> {{}} }}\n");
        prop_assert_eq!(
            find_generic_json_schema_impl_missing_schema_id(&pub_mac).map_err(TestCaseError::fail)?,
            Some(2)
        );
    }

    #[test]
    fn macro_forwarding_rollback_and_shadowing_hold_invariants(
        ty_name in "[A-Z][a-z]{2,6}Mc",
    ) {
        // Local non-forwarding macro removed on exit so sibling call is scanned.
        let removed_src = format!(
            "fn a() {{ macro_rules! local_eat {{ ($x:ident) => {{ struct $x; }}; }} local_eat!(impl<T> schemars::JsonSchema for Ignored<T> {{}}); }}\n\
             fn b() {{ local_eat!(impl<T> schemars::JsonSchema for {ty_name}<T> {{}}); }}\n"
        );
        prop_assert_eq!(
            find_generic_json_schema_impl_missing_schema_id(&removed_src).map_err(TestCaseError::fail)?,
            Some(2)
        );

        // Block defining a non-forwarding then forwarding macro does not hide sibling violations.
        let flip_src = format!(
            "fn a() {{ macro_rules! flip {{ ($x:ident) => {{ struct $x; }}; }} macro_rules! flip {{ ($($t:tt)*) => {{ $($t)* }}; }} flip!(impl<T> schemars::JsonSchema for Ok<T> {{ fn schema_id() {{}} }}); }}\n\
             fn b() {{ flip!(impl<T> schemars::JsonSchema for {ty_name}<T> {{}}); }}\n"
        );
        prop_assert_eq!(
            find_generic_json_schema_impl_missing_schema_id(&flip_src).map_err(TestCaseError::fail)?,
            Some(2)
        );

        // Non-forwarding macro inside a block-local inline mod suppresses locally without leaking.
        let inner_mod_local_src = format!(
            "fn a() {{ mod inner {{ macro_rules! inner_eat {{ ($x:ident) => {{ struct $x; }}; }} }} inner_eat!(impl<T> schemars::JsonSchema for {ty_name}<T> {{}}); }}\n"
        );
        prop_assert_eq!(
            find_generic_json_schema_impl_missing_schema_id(&inner_mod_local_src)
                .map_err(TestCaseError::fail)?,
            None
        );
        let inner_mod_src = format!(
            "fn a() {{ mod inner {{ macro_rules! inner_eat {{ ($x:ident) => {{ struct $x; }}; }} }} inner_eat!(impl<T> schemars::JsonSchema for Ignored<T> {{}}); }}\n\
             fn b() {{ inner_eat!(impl<T> schemars::JsonSchema for {ty_name}<T> {{}}); }}\n"
        );
        prop_assert_eq!(
            find_generic_json_schema_impl_missing_schema_id(&inner_mod_src).map_err(TestCaseError::fail)?,
            Some(2)
        );

        // Shadowing outer non-forwarding macro with forwarding macro catches sole inner violation.
        let shadow_hit_src = format!(
            "macro_rules! eat {{ ($x:ident) => {{ struct $x; }}; }}\n\
             fn a() {{ macro_rules! eat {{ ($($t:tt)*) => {{ $($t)* }}; }} eat!(impl<T> schemars::JsonSchema for {ty_name}<T> {{}}); }}\n"
        );
        prop_assert_eq!(
            find_generic_json_schema_impl_missing_schema_id(&shadow_hit_src).map_err(TestCaseError::fail)?,
            Some(2)
        );

        // Duplicate forwarding macro_rules stays forwarding.
        let dup_fwd_src = format!(
            "macro_rules! fwd {{ ($($t:tt)*) => {{ $($t)* }}; }}\n\
             macro_rules! fwd {{ ($($t:tt)*) => {{ $($t)* }}; }}\n\
             fwd!(impl<T> schemars::JsonSchema for {ty_name}<T> {{}});\n"
        );
        prop_assert_eq!(
            find_generic_json_schema_impl_missing_schema_id(&dup_fwd_src).map_err(TestCaseError::fail)?,
            Some(3)
        );
    }
}
