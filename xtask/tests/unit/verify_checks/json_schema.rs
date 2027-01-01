use super::*;

#[test]
fn generic_json_schema_id_ratchet_enforces_schema_id_on_generic_impls() -> Result<(), String> {
    let valid = r#"
            impl<A, G> schemars::JsonSchema for Pattern<A, G> {
                fn schema_name() -> Cow<'static, str> { Cow::Borrowed("Pattern") }
                fn schema_id() -> Cow<'static, str> { RawPattern::<A, G>::schema_id() }
                fn json_schema(g: &mut SchemaGenerator) -> Schema { RawPattern::<A, G>::json_schema(g) }
            }
            impl schemars::JsonSchema for NonGeneric {
                fn schema_name() -> Cow<'static, str> { Cow::Borrowed("NonGeneric") }
                fn json_schema(g: &mut SchemaGenerator) -> Schema { todo!() }
            }
            impl<'a> schemars::JsonSchema for BorrowedOnly<'a> {
                fn schema_name() -> Cow<'static, str> { Cow::Borrowed("BorrowedOnly") }
                fn json_schema(g: &mut SchemaGenerator) -> Schema { todo!() }
            }
            // impl<T> JsonSchema for CommentedOut<T> { fn schema_name() {} }
            const EXAMPLE: &str = "impl<T> JsonSchema for StringLiteral<T> {}";
        "#;
    assert_eq!(super::find_generic_json_schema_impl_missing_schema_id(valid), Ok(None));

    let missing = r#"
            impl<A, G> schemars::JsonSchema for Bad<A, G> {
                fn schema_name() -> Cow<'static, str> { Cow::Borrowed("Bad") }
                // fn schema_id() -> Cow<'static, str> { ... }
                fn json_schema(g: &mut SchemaGenerator) -> Schema { todo!() }
            }
        "#;
    assert_eq!(super::find_generic_json_schema_impl_missing_schema_id(missing), Ok(Some(2)));

    let imported = r#"
            impl<T: JsonSchema> JsonSchema for ImportedBad<T> {
                fn schema_name() -> Cow<'static, str> { Cow::Borrowed("ImportedBad") }
                fn json_schema(g: &mut SchemaGenerator) -> Schema { todo!() }
            }
        "#;
    assert_eq!(super::find_generic_json_schema_impl_missing_schema_id(imported), Ok(Some(2)));

    // Aliased `use schemars::JsonSchema as SchemaTrait`.
    let aliased_bad = r#"
            use schemars::JsonSchema as SchemaTrait;
            impl<T> SchemaTrait for AliasedBad<T> {
                fn schema_name() -> Cow<'static, str> { Cow::Borrowed("AliasedBad") }
                fn json_schema(g: &mut SchemaGenerator) -> Schema { todo!() }
            }
        "#;
    assert_eq!(super::find_generic_json_schema_impl_missing_schema_id(aliased_bad), Ok(Some(3)));
    let aliased_ok = r#"
            use schemars::JsonSchema as SchemaTrait;
            impl<T> SchemaTrait for AliasedOk<T> {
                fn schema_name() -> Cow<'static, str> { Cow::Borrowed("AliasedOk") }
                fn schema_id() -> Cow<'static, str> { Cow::Borrowed("AliasedOk") }
                fn json_schema(g: &mut SchemaGenerator) -> Schema { todo!() }
            }
        "#;
    assert_eq!(super::find_generic_json_schema_impl_missing_schema_id(aliased_ok), Ok(None));

    let dir = TempDir::new("generic-schema-id")?;
    dir.write("crates/demo/src/lib.rs", valid)?;
    assert_eq!(super::check_generic_json_schema_id(&dir.path), Ok(()));

    dir.write("crates/demo/src/lib.rs", missing)?;
    assert!(super::check_generic_json_schema_id(&dir.path).is_err());
    Ok(())
}

#[test]
fn generic_json_schema_id_ratchet_handles_syn_ast_and_cfg_edge_cases() {
    // Array types with `;` and bit-shift `<<` inside `[]`, plus const-generic braces.
    let array_shift_bad = r#"
            impl<T> schemars::JsonSchema for Wrapper<[T; 1 << 1]> {
                fn schema_name() -> Cow<'static, str> { Cow::Borrowed("Wrapper") }
                fn json_schema(g: &mut SchemaGenerator) -> Schema { todo!() }
            }
        "#;
    assert_eq!(
        super::find_generic_json_schema_impl_missing_schema_id(array_shift_bad),
        Ok(Some(2))
    );
    let array_shift_ok = r#"
            impl<T> schemars::JsonSchema for Wrapper<[T; 1 << 1]> {
                fn schema_name() -> Cow<'static, str> { Cow::Borrowed("Wrapper") }
                fn schema_id() -> Cow<'static, str> { Cow::Borrowed("Wrapper") }
                fn json_schema(g: &mut SchemaGenerator) -> Schema { todo!() }
            }
        "#;
    assert_eq!(super::find_generic_json_schema_impl_missing_schema_id(array_shift_ok), Ok(None));

    let const_brace_bad = r#"
            impl<T> schemars::JsonSchema for Wrapper<T, { 1 + 1 }> {
                fn schema_name() -> Cow<'static, str> { Cow::Borrowed("Wrapper") }
                fn json_schema(g: &mut SchemaGenerator) -> Schema { todo!() }
            }
        "#;
    assert_eq!(
        super::find_generic_json_schema_impl_missing_schema_id(const_brace_bad),
        Ok(Some(2))
    );
    let const_brace_ok = r#"
            impl<T> schemars::JsonSchema for Wrapper<T, { 1 + 1 }> {
                fn schema_name() -> Cow<'static, str> { Cow::Borrowed("Wrapper") }
                fn schema_id() -> Cow<'static, str> { Cow::Borrowed("Wrapper") }
                fn json_schema(g: &mut SchemaGenerator) -> Schema { todo!() }
            }
        "#;
    assert_eq!(super::find_generic_json_schema_impl_missing_schema_id(const_brace_ok), Ok(None));

    let reexport_bad = r#"
            impl<T> api::JsonSchema for Wrapper<T> {
                fn schema_name() -> Cow<'static, str> { Cow::Borrowed("Wrapper") }
            }
        "#;
    assert_eq!(super::find_generic_json_schema_impl_missing_schema_id(reexport_bad), Ok(Some(2)));

    let raw_ident_bad = r#"
            impl<T> schemars::r#JsonSchema for Wrapper<T> {
                fn schema_name() -> Cow<'static, str> { Cow::Borrowed("Wrapper") }
            }
        "#;
    assert_eq!(super::find_generic_json_schema_impl_missing_schema_id(raw_ident_bad), Ok(Some(2)));

    let cfg_gated_schema_id = r#"
            impl<T> schemars::JsonSchema for Wrapper<T> {
                fn schema_name() -> Cow<'static, str> { Cow::Borrowed("Wrapper") }
                #[cfg(feature = "serde")]
                fn schema_id() -> Cow<'static, str> { Cow::Borrowed("Wrapper") }
            }
        "#;
    assert_eq!(
        super::find_generic_json_schema_impl_missing_schema_id(cfg_gated_schema_id),
        Ok(Some(2))
    );

    let cfg_any_schema_id = r#"
            impl<T> schemars::JsonSchema for Wrapper<T> {
                #[core::cfg(any())]
                fn schema_id() -> Cow<'static, str> { Cow::Borrowed("Wrapper") }
            }
        "#;
    assert_eq!(
        super::find_generic_json_schema_impl_missing_schema_id(cfg_any_schema_id),
        Ok(Some(2))
    );

    let scoped_alias_non_leak = "
            pub mod sub {
                pub use schemars::JsonSchema as LocalTrait;
            }
            impl<T> LocalTrait for Unrelated<T> {}
        ";
    assert_eq!(
        super::find_generic_json_schema_impl_missing_schema_id(scoped_alias_non_leak),
        Ok(None)
    );
}

#[test]
fn generic_json_schema_id_ratchet_enforces_const_generic_impls() {
    let const_generic_bad = "
            impl<const N: usize> schemars::JsonSchema for Buffer<N> {
                fn schema_name() -> Cow<'static, str> { Cow::Borrowed(\"Buffer\") }
            }
        ";
    assert_eq!(
        super::find_generic_json_schema_impl_missing_schema_id(const_generic_bad),
        Ok(Some(2))
    );
    let const_generic_ok = "
            impl<const N: usize> schemars::JsonSchema for Buffer<N> {
                fn schema_name() -> Cow<'static, str> { Cow::Borrowed(\"Buffer\") }
                fn schema_id() -> Cow<'static, str> { Cow::Owned(format!(\"Buffer<{N}>\")) }
            }
        ";
    assert_eq!(super::find_generic_json_schema_impl_missing_schema_id(const_generic_ok), Ok(None));
}

#[test]
fn generic_json_schema_id_ratchet_rejects_cfg_attr_gated_schema_id() {
    let cfg_attr_bad = "
            impl<T> schemars::JsonSchema for Wrapper<T> {
                #[cfg_attr(all(), cfg(any()))]
                fn schema_id() -> Cow<'static, str> { Cow::Borrowed(\"Wrapper\") }
            }
        ";
    assert_eq!(super::find_generic_json_schema_impl_missing_schema_id(cfg_attr_bad), Ok(Some(2)));

    let nested_cfg_attr_bad = "
            impl<T> schemars::JsonSchema for Wrapper<T> {
                #[core::cfg_attr(all(), std::cfg_attr(all(), core::cfg(feature = \"x\")))]
                fn schema_id() -> Cow<'static, str> { Cow::Borrowed(\"Wrapper\") }
            }
        ";
    assert_eq!(
        super::find_generic_json_schema_impl_missing_schema_id(nested_cfg_attr_bad),
        Ok(Some(2))
    );

    let harmless_cfg_attr_ok = "
            impl<T> schemars::JsonSchema for Wrapper<T> {
                #[cfg_attr(test, allow(dead_code))]
                fn schema_id() -> Cow<'static, str> { Cow::Borrowed(\"Wrapper\") }
            }
        ";
    assert_eq!(
        super::find_generic_json_schema_impl_missing_schema_id(harmless_cfg_attr_ok),
        Ok(None)
    );
}

#[test]
fn generic_json_schema_id_ratchet_resolves_local_submodule_reexports() {
    let imported_reexport = "
            mod exports { pub use schemars::JsonSchema as LocalTrait; }
            use exports::LocalTrait;
            impl<T> LocalTrait for Bad<T> {}
        ";
    assert_eq!(
        super::find_generic_json_schema_impl_missing_schema_id(imported_reexport),
        Ok(Some(4))
    );

    let qualified_reexport = "
            mod exports { pub use schemars::JsonSchema as LocalTrait; }
            impl<T> exports::LocalTrait for Bad<T> {}
        ";
    assert_eq!(
        super::find_generic_json_schema_impl_missing_schema_id(qualified_reexport),
        Ok(Some(3))
    );

    let glob_reexport = "
            mod exports { pub use schemars::JsonSchema as LocalTrait; }
            use exports::*;
            impl<T> LocalTrait for Bad<T> {}
        ";
    assert_eq!(super::find_generic_json_schema_impl_missing_schema_id(glob_reexport), Ok(Some(4)));

    let reverse_order_reexport = "
            mod exports { pub use super::defs::JS; }
            mod defs { pub use schemars::JsonSchema as JS; }
            use exports::JS;
            impl<T> JS for Bad<T> {}
        ";
    assert_eq!(
        super::find_generic_json_schema_impl_missing_schema_id(reverse_order_reexport),
        Ok(Some(5))
    );

    let multi_hop_reverse_reexport = "
            mod a { pub use super::b::JS; }
            mod b { pub use super::c::JS; }
            mod c { pub use schemars::JsonSchema as JS; }
            impl<T> a::JS for Bad<T> {}
        ";
    assert_eq!(
        super::find_generic_json_schema_impl_missing_schema_id(multi_hop_reverse_reexport),
        Ok(Some(5))
    );

    let reverse_order_verin = "
            mod exports { pub use super::defs::bounded; }
            mod defs { pub use verin::domain as bounded; }
            use exports::bounded;
            #[bounded(1..=7)]
            pub struct Count(u8);
        ";
    assert_eq!(super::source_uses_verin_macros(reverse_order_verin), Ok(true));

    // Cyclic module re-exports terminate cleanly within the bounded fixpoint.
    let cyclic = "
            mod a { pub use super::b as b_alias; }
            mod b { pub use super::a as a_alias; }
            pub struct Plain;
        ";
    assert_eq!(super::source_uses_verin_macros(cyclic), Ok(false));
    assert_eq!(super::find_generic_json_schema_impl_missing_schema_id(cyclic), Ok(None));
}

#[test]
fn scope_resolution_supports_crate_paths_and_module_aliases() {
    let crate_path_grouped = "
            mod exports {
                pub use verin::domain as bounded;
                pub use schemars::JsonSchema as JS;
            }
            mod consumer {
                use crate::exports::{bounded, JS};
                #[bounded(1..=7)]
                pub struct Count(u8);
                impl<T> JS for Bad<T> {}
            }
        ";
    assert_eq!(super::source_uses_verin_macros(crate_path_grouped), Ok(true));
    assert_eq!(
        super::find_generic_json_schema_impl_missing_schema_id(crate_path_grouped),
        Ok(Some(10))
    );

    let crate_path_direct = "
            mod exports {
                pub use verin::domain as bounded;
                pub use schemars::JsonSchema as JS;
            }
            mod consumer {
                #[crate::exports::bounded(1..=7)]
                pub struct Count(u8);
                impl<T> crate::exports::JS for Bad<T> {}
            }
        ";
    assert_eq!(super::source_uses_verin_macros(crate_path_direct), Ok(true));
    assert_eq!(
        super::find_generic_json_schema_impl_missing_schema_id(crate_path_direct),
        Ok(Some(9))
    );

    let module_alias_qualified = "
            mod exports {
                pub use verin::domain as bounded;
                pub use schemars::JsonSchema as JS;
            }
            use exports as e;
            #[e::bounded(1..=7)]
            pub struct Count(u8);
            impl<T> e::JS for Bad<T> {}
        ";
    assert_eq!(super::source_uses_verin_macros(module_alias_qualified), Ok(true));
    assert_eq!(
        super::find_generic_json_schema_impl_missing_schema_id(module_alias_qualified),
        Ok(Some(9))
    );

    let module_alias_reimport = "
            mod exports {
                pub use verin::domain as bounded;
                pub use schemars::JsonSchema as JS;
            }
            use exports as e;
            use e::{bounded, JS};
            #[bounded(1..=7)]
            pub struct Count(u8);
            impl<T> JS for Bad<T> {}
        ";
    assert_eq!(super::source_uses_verin_macros(module_alias_reimport), Ok(true));
    assert_eq!(
        super::find_generic_json_schema_impl_missing_schema_id(module_alias_reimport),
        Ok(Some(10))
    );
}

#[test]
fn generic_json_schema_id_ratchet_walks_const_and_static_initializers() {
    let const_anon_bad = "
            const _: () = {
                impl<T> schemars::JsonSchema for Hidden<T> {
                    fn schema_name() -> Cow<'static, str> { Cow::Borrowed(\"Hidden\") }
                }
            };
        ";
    assert_eq!(super::find_generic_json_schema_impl_missing_schema_id(const_anon_bad), Ok(Some(3)));

    let static_bad = "
            static INIT: () = {
                use schemars::JsonSchema as JS;
                impl<const N: usize> JS for StaticBuf<N> {}
            };
        ";
    assert_eq!(super::find_generic_json_schema_impl_missing_schema_id(static_bad), Ok(Some(4)));

    let impl_const_bad = "
            struct Host;
            impl Host {
                const _: () = {
                    impl<T> schemars::JsonSchema for Nested<T> {}
                };
            }
        ";
    assert_eq!(super::find_generic_json_schema_impl_missing_schema_id(impl_const_bad), Ok(Some(5)));

    let const_anon_ok = "
            const _: () = {
                impl<T> schemars::JsonSchema for Hidden<T> {
                    fn schema_id() -> Cow<'static, str> { Cow::Borrowed(\"Hidden\") }
                }
            };
        ";
    assert_eq!(super::find_generic_json_schema_impl_missing_schema_id(const_anon_ok), Ok(None));
}

#[test]
fn generic_json_schema_id_ratchet_inspects_macro_rules_and_macro_bodies() {
    let macro_rules_bad = "
            macro_rules! impl_schema {
                ($ty:ident) => {
                    impl<T> schemars::JsonSchema for $ty<T> {
                        fn schema_name() -> Cow<'static, str> { Cow::Borrowed(\"X\") }
                    }
                };
            }
        ";
    assert_eq!(
        super::find_generic_json_schema_impl_missing_schema_id(macro_rules_bad),
        Ok(Some(4))
    );

    let macro_rules_const_bad = "
            macro_rules! impl_buf_schema {
                ($ty:ident) => {
                    impl<const N: usize> schemars::JsonSchema for $ty<N> {
                        #[cfg_attr(all(), cfg(any()))]
                        fn schema_id() -> Cow<'static, str> { Cow::Borrowed(\"X\") }
                    }
                };
            }
        ";
    assert_eq!(
        super::find_generic_json_schema_impl_missing_schema_id(macro_rules_const_bad),
        Ok(Some(4))
    );

    let cfg_if_bad = "
            cfg_if! {
                if #[cfg(feature = \"schemars\")] {
                    impl<T> schemars::JsonSchema for Gated<T> {}
                }
            }
        ";
    assert_eq!(super::find_generic_json_schema_impl_missing_schema_id(cfg_if_bad), Ok(Some(4)));

    let macro_rules_ok = "
            macro_rules! impl_schema {
                ($ty:ident) => {
                    impl<T> schemars::JsonSchema for $ty<T> {
                        fn schema_id() -> Cow<'static, str> { Cow::Borrowed(\"X\") }
                    }
                    impl<'a> schemars::JsonSchema for $ty<'a> {}
                };
            }
            const INERT: &str = stringify!(impl<T> schemars::JsonSchema for Ignored<T> {});
        ";
    assert_eq!(super::find_generic_json_schema_impl_missing_schema_id(macro_rules_ok), Ok(None));

    let dollar_crate_schema_bad = "
            macro_rules! impl_schema {
                ($ty:ident) => {
                    impl<T> $crate::schemars::JsonSchema for $ty<T> {
                        fn schema_name() -> Cow<'static, str> { Cow::Borrowed(\"X\") }
                    }
                };
            }
        ";
    assert_eq!(
        super::find_generic_json_schema_impl_missing_schema_id(dollar_crate_schema_bad),
        Ok(Some(4))
    );

    let dollar_crate_alias_bad = "
            pub mod exports { pub use schemars::JsonSchema as JS; }
            macro_rules! impl_schema {
                ($ty:ident) => {
                    impl<T> $crate::exports::JS for $ty<T> {}
                };
            }
        ";
    assert_eq!(
        super::find_generic_json_schema_impl_missing_schema_id(dollar_crate_alias_bad),
        Ok(Some(5))
    );

    let dollar_crate_verin = "
            macro_rules! mk {
                ($n:ident) => {
                    #[$crate::verin::domain(1..=7)]
                    pub struct $n(u8);
                };
            }
        ";
    assert_eq!(super::source_uses_verin_macros(dollar_crate_verin), Ok(true));

    let dollar_crate_verin_alias = "
            pub mod exports { pub use verin::domain as bounded; }
            macro_rules! mk {
                ($n:ident) => {
                    #[cfg_attr(all(), $crate::exports::bounded(1..=7))]
                    pub struct $n(u8);
                };
            }
        ";
    assert_eq!(super::source_uses_verin_macros(dollar_crate_verin_alias), Ok(true));
}

#[test]
fn macro_transcriber_use_statements_normalize_dollar_crate() {
    let dollar_crate_use_schema = "
            pub mod defs { pub use schemars::JsonSchema as JS; }
            macro_rules! impl_schema {
                ($ty:ident) => {
                    use $crate::defs as d;
                    impl<T> d::JS for $ty<T> {}
                };
            }
        ";
    assert_eq!(
        super::find_generic_json_schema_impl_missing_schema_id(dollar_crate_use_schema),
        Ok(Some(6))
    );

    let dollar_crate_use_verin = "
            pub mod defs { pub use verin::domain as bounded; }
            macro_rules! mk {
                ($n:ident) => {
                    use $crate::defs as d;
                    #[d::bounded(1..=7)]
                    pub struct $n(u8);
                };
            }
        ";
    assert_eq!(super::source_uses_verin_macros(dollar_crate_use_verin), Ok(true));
}

#[test]
fn json_schema_scope_graph_handles_cyclic_module_aliases_and_deep_reverse_chains() {
    let cyclic_fanout = "
            pub mod a {
                pub use crate::a as x;
                pub use crate::a as y;
                pub use crate::a as z;
                pub use schemars::JsonSchema as JS;
            }
            impl<T> a::x::y::z::JS for Wrap<T> {}
        ";
    assert_eq!(super::find_generic_json_schema_impl_missing_schema_id(cyclic_fanout), Ok(Some(8)));

    let cyclic_clean = "
            pub mod a {
                pub use crate::a as x;
                pub use crate::a as y;
                pub use crate::a as z;
            }
            pub struct Plain;
        ";
    assert_eq!(super::find_generic_json_schema_impl_missing_schema_id(cyclic_clean), Ok(None));

    let mut deep_chain = String::new();
    for idx in 0..40 {
        let next = idx + 1;
        let _ = std::fmt::Write::write_fmt(
            &mut deep_chain,
            format_args!("mod m{idx} {{ pub use super::m{next}::JS; }}\n"),
        );
    }
    deep_chain.push_str("mod m40 { pub use schemars::JsonSchema as JS; }\n");
    deep_chain.push_str("impl<T> m0::JS for Wrap<T> {}\n");
    assert_eq!(super::find_generic_json_schema_impl_missing_schema_id(&deep_chain), Ok(Some(42)));
}

#[test]
fn json_schema_scope_resolves_out_of_line_crate_path_aliases() -> Result<(), String> {
    let single_file = "
            mod defs;
            use crate::defs::JsonSchema as JS;
            impl<T> JS for Wrap<T> {}
        ";
    assert_eq!(super::find_generic_json_schema_impl_missing_schema_id(single_file), Ok(Some(4)));

    let dir = TempDir::new("json-schema-out-of-line-mod")?;
    dir.write("crates/demo/src/defs.rs", "pub use schemars::JsonSchema as JS;\n")?;
    dir.write("crates/demo/src/consumer.rs", "use crate::defs::JS;\nimpl<T> JS for Wrap<T> {}\n")?;
    dir.write("crates/demo/src/lib.rs", "mod defs;\nmod consumer;\n")?;
    let err = super::check_generic_json_schema_id(&dir.path);
    assert!(
        err.as_ref().is_err_and(|msg| msg.contains("consumer.rs:2")),
        "expected out-of-line crate::defs::JS missing schema_id in consumer.rs:2, got: {err:?}"
    );
    Ok(())
}

#[test]
fn macro_rules_scanners_ignore_matchers_and_inspect_expansion_bodies_only() {
    let matcher_only_verin = "
            macro_rules! strip_verin {
                (#[verin::domain(1..=7)] $name:ident) => {
                    pub struct $name(u8);
                };
            }
            strip_verin!(#[verin::domain(1..=7)] Count);
            cfg_if! {
                if #[cfg(all())] {
                    macro_rules! nested_strip {
                        [#[verin::model] $name:ident] => (pub struct $name;);
                    }
                    nested_strip!(#[verin::model] Nested);
                }
            }
        ";
    assert_eq!(super::source_uses_verin_macros(matcher_only_verin), Ok(false));

    let forwarding_verin = "
            macro_rules! passthrough {
                ($($tt:tt)*) => { $($tt)* };
            }
            passthrough!(#[verin::domain(1..=7)] pub struct Count(u8););
        ";
    assert_eq!(super::source_uses_verin_macros(forwarding_verin), Ok(true));

    let matcher_only_schema = "
            macro_rules! describe_impl {
                (impl<T> schemars::JsonSchema for $ty:ident<T> {}) => {
                    \"matched\"
                };
            }
            describe_impl!(impl<T> schemars::JsonSchema for Wrap<T> {});
            cfg_if! {
                if #[cfg(all())] {
                    macro_rules! nested_describe {
                        (impl<T> schemars::JsonSchema for $ty:ident<T> {}) => { \"ok\" };
                    }
                    nested_describe!(impl<T> schemars::JsonSchema for Wrap<T> {});
                }
            }
        ";
    assert_eq!(
        super::find_generic_json_schema_impl_missing_schema_id(matcher_only_schema),
        Ok(None)
    );

    let forwarding_schema = "
            macro_rules! passthrough {
                ($($tt:tt)*) => { $($tt)* };
            }
            passthrough!(impl<T> schemars::JsonSchema for Wrap<T> {});
        ";
    assert_eq!(
        super::find_generic_json_schema_impl_missing_schema_id(forwarding_schema),
        Ok(Some(5))
    );

    let second_arm_body_still_caught = "
            macro_rules! multi_arm {
                (#[verin::domain(1..=7)] $name:ident) => { pub struct $name(u8); };
                ($name:ident) => { #[verin::domain(1..=7)] pub struct $name(u8); };
            }
        ";
    assert_eq!(super::source_uses_verin_macros(second_arm_body_still_caught), Ok(true));
}

#[test]
fn generic_json_schema_id_covers_scope_items_tokens_macros_and_io_edges() -> Result<(), String> {
    assert!(super::find_generic_json_schema_impl_missing_schema_id("struct Broken(").is_err());

    // 1. Scope graph & import edges: self::, super::, ::schemars, crate aliases, trait re-aliases,
    //    glob on submodule, unresolved suffix fallback, and all Item/Impl/Trait/Stmt/Expr forms.
    for (label, src) in [
        (
            "self_import",
            "mod a { pub use schemars::JsonSchema as JS; }\nuse self::a::JS;\nimpl<T> JS for X<T> {}\n",
        ),
        ("self_fallback", "mod u;\nuse self::u::JsonSchema as JS;\nimpl<T> JS for X<T> {}\n"),
        (
            "super_fallback",
            "mod inner { use super::missing::JsonSchema as JS; impl<T> JS for X<T> {} }\n",
        ),
        (
            "mod_edge_fallback",
            "mod a {}\nuse a::missing::JsonSchema as JS;\nimpl<T> JS for X<T> {}\n",
        ),
        (
            "mod_edge_crate_alias",
            "mod a { pub use schemars as s; }\nuse a::s as s2;\nuse s2::JsonSchema as JS;\nimpl<T> JS for X<T> {}\n",
        ),
        (
            "mod_edge_multi_crate",
            "mod a { pub use schemars as s; }\nuse a::s::JsonSchema as JS;\nimpl<T> JS for X<T> {}\n",
        ),
        (
            "mod_edge_glob",
            "mod a { pub mod b { pub use schemars::JsonSchema as JS; } }\nuse a::b::*;\nimpl<T> JS for X<T> {}\n",
        ),
        (
            "direct_leading_schemars_alias",
            "use ::schemars as s;\nuse s::JsonSchema as JS;\nimpl<T> JS for X<T> {}\n",
        ),
        (
            "direct_leading_json_schema",
            "use ::schemars::JsonSchema as JS;\nimpl<T> JS for X<T> {}\n",
        ),
        ("direct_other_json_schema", "use other::api::JsonSchema as JS;\nimpl<T> JS for X<T> {}\n"),
        (
            "direct_trait_re_alias",
            "use schemars::JsonSchema as JS;\nuse JS as JS2;\nimpl<T> JS2 for X<T> {}\n",
        ),
    ] {
        assert!(
            super::find_generic_json_schema_impl_missing_schema_id(src)?.is_some(),
            "expected `{label}` to report missing schema_id"
        );
    }

    Ok(())
}

#[test]
fn generic_json_schema_id_covers_item_stmt_expr_and_token_macro_variants() -> Result<(), String> {
    for (label, src) in [
        (
            "self_qualified_trait",
            "mod a { pub use schemars::JsonSchema as JS; }\nimpl<T> self::a::JS for X<T> {}\n",
        ),
        (
            "super_qualified_trait",
            "use schemars::JsonSchema as JS;\nmod inner { impl<T> super::JS for X<T> {} }\n",
        ),
        ("fn_body_impl", "fn f() { impl<T> schemars::JsonSchema for X<T> {} }\n"),
        ("impl_fn_body", "impl S { fn f() { impl<T> schemars::JsonSchema for X<T> {} } }\n"),
        ("impl_macro_body", "impl S { m!(impl<T> schemars::JsonSchema for X<T> {}); }\n"),
        ("trait_fn_default", "trait Tr { fn f() { impl<T> schemars::JsonSchema for X<T> {} } }\n"),
        (
            "trait_const_default",
            "trait Tr { const C: () = { impl<T> schemars::JsonSchema for X<T> {} }; }\n",
        ),
        ("trait_macro_body", "trait Tr { m!(impl<T> schemars::JsonSchema for X<T> {}); }\n"),
        ("local_init_expr", "fn f() { let _ = { impl<T> schemars::JsonSchema for X<T> {} }; }\n"),
        (
            "local_diverge",
            "fn f(o: Option<u8>) { let Some(_) = o else { impl<T> schemars::JsonSchema for X<T> {} return; }; }\n",
        ),
        ("stmt_expr", "fn f() { { impl<T> schemars::JsonSchema for X<T> {} } }\n"),
        ("stmt_macro", "fn f() { m!(impl<T> schemars::JsonSchema for X<T> {}); }\n"),
        ("expr_macro", "const C: () = m!(impl<T> schemars::JsonSchema for X<T> {} ???);\n"),
        (
            "expr_short_circuit_blocks",
            "const C: ((), ()) = ({ impl<T> schemars::JsonSchema for A<T> {} }, { impl<T> schemars::JsonSchema for B<T> {} });\n",
        ),
        (
            "expr_short_circuit_macros",
            "const C: ((), ()) = (m!(impl<T> schemars::JsonSchema for A<T> {} ???), m!(impl<T> schemars::JsonSchema for B<T> {} ???));\n",
        ),
        (
            "cfg_attr_unparseable_fallback",
            "impl<T> schemars::JsonSchema for X<T> { #[cfg_attr(all(), bad = = (cfg))] fn schema_id() {} }\n",
        ),
        (
            "token_impl_leading_colon_and_cfg_body",
            "wrap!(impl<'a, T: Fn() -> i32> ::schemars::JsonSchema<T> for X<T> where T: Fn() -> i32 { #![allow(all)] #[bad = = (cfg)] fn schema_id() {} fn other() {} const K: u8 = 1; } ???);\n",
        ),
        (
            "token_impl_macro_fwd_ident",
            "macro_rules! fwd { ($t:ident) => { impl<T> schemars::JsonSchema for $t<T> {} }; }\nfwd!(impl<T> schemars::JsonSchema for X<T> {} ???);\n",
        ),
        (
            "token_impl_path_non_fwd_macro",
            "macro_rules! eat { ($x:ident) => { struct $x; }; }\nwrap!(foo::eat!(impl<T> schemars::JsonSchema for X<T> {} ???) ???);\n",
        ),
        (
            "token_nested_macro_rules_hit",
            "wrap!(macro_rules! inner { () => { impl<T> schemars::JsonSchema for X<T> {} }; } ???);\n",
        ),
        (
            "token_nested_angle_generics",
            "wrap!(impl<T: Foo<Bar>, U> schemars::JsonSchema for X<T, U> {} ???);\n",
        ),
    ] {
        assert!(
            super::find_generic_json_schema_impl_missing_schema_id(src)?.is_some(),
            "expected `{label}` to report missing schema_id"
        );
    }

    Ok(())
}

#[test]
fn generic_json_schema_id_covers_clean_tokens_and_multifile_io_edges() -> Result<(), String> {
    // Clean / inert token & AST edge cases.
    let clean_edges = concat!(
        "use super::super::missing;\n",
        "impl<T> super::super::Missing for X<T> {}\n",
        "impl<T> ::other::Trait for X<T> {}\n",
        "impl<T> a::b::Missing for X<T> {}\n",
        "impl<T> schemars::JsonSchema for X<T> {\n",
        "    const K: u8 = 1;\n",
        "    #[cfg_attr(all(), bad = = (not_a_cfg))]\n",
        "    fn schema_id() {}\n",
        "}\n",
        "impl S { type A = u8; fn f() { let x; let _ = (1, 2); } }\n",
        "trait Tr { fn no_body(); const C: u8; type A; }\n",
        "macro_rules! eat { ($x:ident) => { struct $x; }; }\n",
        "wrap!(\n",
        "    eat!(impl<T> schemars::JsonSchema for X<T> {})\n",
        "    macro_rules! inner_ok { () => { struct S; }; }\n",
        "    stringify!(impl<T> schemars::JsonSchema for X<T> {})\n",
        "    impl Plain {}\n",
        "    impl<T> {} \n",
        "    impl<T> Other for X<T> {}\n",
        "    impl<T> schemars::JsonSchema ;\n",
        "    impl<T> schemars::JsonSchema {}\n",
        "    impl<T> schemars::JsonSchema + ;\n",
        "    impl<T> schemars::JsonSchema for X<T> ;\n",
        "    impl<T> schemars::JsonSchema for X<T> { #[cfg(unix)] fn other() {} fn schema_id() {} }\n",
        "    impl<T> schemars::JsonSchema for X<T> { #[cfg(unix)] const C: u8 = 1; fn schema_id() {} }\n",
        "    impl<T> schemars::JsonSchema for X<T> where T: Fn() -> i32\n",
        "    impl<T\n",
        "    ???\n",
        ");\n",
    );
    assert_eq!(super::find_generic_json_schema_impl_missing_schema_id(clean_edges), Ok(None));

    // 3. Multi-file directory & IO edge cases: inline mod + #[path], pub out-of-line mod,
    //    duplicate #[path] skip, missing out-of-line mod, invalid UTF-8 / syntax, collect_files error.
    let dir = TempDir::new("json-schema-multifile")?;
    dir.write(
        "crates/demo/src/lib.rs",
        concat!(
            "pub mod child;\n",
            "#[path = \"child.rs\"] mod dup_child;\n",
            "#[path = \"sub\"] pub mod inline_with_path { mod leaf; }\n",
            "mod missing;\n",
        ),
    )?;
    dir.write("crates/demo/src/child.rs", "pub struct C;\n")?;
    dir.write("crates/demo/src/sub/leaf.rs", "pub struct Leaf;\n")?;
    assert_eq!(check_generic_json_schema_id(&dir.path), Ok(()));

    // Invalid syntax & UTF-8 in child.rs and lib.rs.
    dir.write("crates/demo/src/child.rs", "struct Broken(")?;
    assert!(check_generic_json_schema_id(&dir.path).is_err());
    dir.write_bytes("crates/demo/src/child.rs", &[0xff])?;
    assert!(check_generic_json_schema_id(&dir.path).is_err());

    dir.write("crates/demo/src/lib.rs", "struct Broken(")?;
    assert!(check_generic_json_schema_id(&dir.path).is_err());
    dir.write_bytes("crates/demo/src/lib.rs", &[0xff])?;
    assert!(check_generic_json_schema_id(&dir.path).is_err());

    let file_crates = TempDir::new("json-schema-file-crates")?;
    file_crates.write("crates", "not a dir")?;
    assert!(check_generic_json_schema_id(&file_crates.path).is_err());

    Ok(())
}

#[test]
fn generic_json_schema_id_covers_glob_nested_items_and_token_prefixes() -> Result<(), String> {
    // Branch & region coverage for glob imports, nested violations in impl/trait/static/stmt,
    // token-level generic/prefix/body edge cases, and nested module load errors.
    for (label, src) in [
        (
            "impl_const_nested_violation",
            "struct S; impl S { const C: () = { impl<T> schemars::JsonSchema for X<T> {} }; }\n",
        ),
        (
            "impl_macro_violation",
            "struct S; impl S { wrap!(impl<T> schemars::JsonSchema for X<T> {}); }\n",
        ),
        (
            "trait_fn_default_violation",
            "trait Tr { fn f() { impl<T> schemars::JsonSchema for X<T> {} } }\n",
        ),
        (
            "trait_const_default_violation",
            "trait Tr { const C: () = { impl<T> schemars::JsonSchema for X<T> {} }; }\n",
        ),
        (
            "trait_macro_violation",
            "trait Tr { wrap!(impl<T> schemars::JsonSchema for X<T> {}); }\n",
        ),
        ("static_expr_violation", "static S: () = { impl<T> schemars::JsonSchema for X<T> {} };\n"),
        (
            "let_else_diverge_violation",
            "fn f(x: Option<()>) { let Some(()) = x else { impl<T> schemars::JsonSchema for X<T> {} return; }; }\n",
        ),
        ("stmt_macro_violation", "fn f() { wrap!(impl<T> schemars::JsonSchema for X<T> {}); }\n"),
        (
            "macro_inline_mod_violation",
            "wrap!(mod m { impl<T> schemars::JsonSchema for X<T> {} });\n",
        ),
        (
            "scoped_non_forwarding_macro_not_skipped",
            "macro_rules! eat { ($x:ident) => { struct $x; }; }\nwrap!(foo::eat!(impl<T> schemars::JsonSchema for X<T> {}));\n",
        ),
    ] {
        assert!(
            super::find_generic_json_schema_impl_missing_schema_id(src)?.is_some(),
            "expected `{label}` to report missing schema_id"
        );
    }

    Ok(())
}

#[test]
fn generic_json_schema_id_covers_glob_imports_token_prefixes_and_nested_load_errors()
-> Result<(), String> {
    let extra_clean = concat!(
        "use crate::JsonSchema::*;\n",
        "use schemars::*;\n",
        "use ::SingleLeading;\n",
        "use SingleOther;\n",
        "mod sub { pub use schemars; pub use schemars::JsonSchema; }\n",
        "use sub::schemars::JsonSchema::*;\n",
        "use sub::JsonSchema::*;\n",
        "use super::super::Alias as _;\n",
        "mod a { pub mod b {} }\n",
        "impl<T> super::super::Alias for X<T> {}\n",
        "impl<T> a::b::Missing for X<T> {}\n",
        "impl<T> X<T> {}\n",
        "struct CleanImpl; impl CleanImpl { wrap!(struct Clean;); }\n",
        "trait CleanTr { fn f() { let _ = 1; } const C: u8 = 1; wrap!(struct Clean;); }\n",
        "static CLEAN_STATIC: u8 = 1;\n",
        "fn clean_fn(x: Option<()>) { let Some(()) = x else { return; }; wrap!(struct Clean;); }\n",
        "impl<T> schemars::JsonSchema for X<T> {\n",
        "    #[cfg_attr]\n",
        "    #[cfg_attr(feature = \"x\", allow(dead_code))]\n",
        "    fn schema_id() {}\n",
        "}\n",
        "macro_rules! eat { ($x:ident) => { struct $x; }; }\n",
        "wrap!(impl<T> schemars::JsonSchema);\n",
        "wrap!(\n",
        "    let x = 1; eat!(impl<T> schemars::JsonSchema for X<T> {})\n",
        "    other_mac!(struct Z;)\n",
        "    ::eat!(struct A;)\n",
        "    foo:+eat!(struct B;)\n",
        "    foo+:eat!(struct C;)\n",
        "    macro_rules + not_a_macro {}\n",
        "    impl + Foo {}\n",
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
    assert_eq!(super::find_generic_json_schema_impl_missing_schema_id(extra_clean), Ok(None));

    // Recursive module load errors from inside an inline mod and a nested out-of-line mod.
    let nested_err = TempDir::new("json-schema-nested-err")?;
    nested_err.write("crates/demo/src/lib.rs", "mod inline_bad { mod bad_leaf; }\n")?;
    nested_err.write("crates/demo/src/inline_bad/bad_leaf.rs", "struct Broken(")?;
    assert!(check_generic_json_schema_id(&nested_err.path).is_err());

    let deep_err = TempDir::new("json-schema-deep-err")?;
    deep_err.write("crates/demo/src/lib.rs", "mod outer;\n")?;
    deep_err.write("crates/demo/src/outer.rs", "mod inner;\n")?;
    deep_err.write("crates/demo/src/outer/inner.rs", "struct Broken(")?;
    assert!(check_generic_json_schema_id(&deep_err.path).is_err());

    Ok(())
}

#[test]
fn json_schema_scope_overlay_preserves_nested_inheritance_and_sibling_isolation() {
    // Nested blocks inherit outer aliases and mod edges without suffix fallback.
    let nested_inherit = concat!(
        "mod exports { pub use schemars::JsonSchema as OuterJS; }\n",
        "fn f() {\n",
        "    use exports as e;\n",
        "    {\n",
        "        use e::OuterJS as MidJS;\n",
        "        {\n",
        "            use std::fmt;\n",
        "            impl<T> MidJS for DeepWrap<T> {}\n",
        "        }\n",
        "    }\n",
        "}\n",
    );
    assert_eq!(super::find_generic_json_schema_impl_missing_schema_id(nested_inherit), Ok(Some(8)));

    // Violating qualified path inside a nested overlay resolves module alias from enclosing block.
    let nested_qualified = concat!(
        "mod exports { pub use schemars::JsonSchema as OuterJS; }\n",
        "fn f() {\n",
        "    use exports as e;\n",
        "    {\n",
        "        use std::fmt;\n",
        "        impl<T> e::OuterJS for DeepQual<T> {}\n",
        "    }\n",
        "}\n",
    );
    assert_eq!(
        super::find_generic_json_schema_impl_missing_schema_id(nested_qualified),
        Ok(Some(6))
    );

    // Block-local module export via glob reaches an inline child mod via use super::* and fails.
    let block_glob_child_violation = concat!(
        "fn f() {\n",
        "    mod local_exp { pub use schemars::JsonSchema as LocalJS; }\n",
        "    use local_exp::*;\n",
        "    mod inner {\n",
        "        use super::*;\n",
        "        impl<T> LocalJS for BadWrap<T> {}\n",
        "    }\n",
        "}\n",
    );
    assert_eq!(
        super::find_generic_json_schema_impl_missing_schema_id(block_glob_child_violation),
        Ok(Some(6))
    );

    // Block-local alias does not leak into a following sibling function.
    let sibling_isolation = concat!(
        "fn first() {\n",
        "    mod local_exp { pub use schemars::JsonSchema as LocalJS; }\n",
        "    use local_exp::*;\n",
        "    mod inner {\n",
        "        use super::*;\n",
        "        impl<T> LocalJS for OkWrap<T> { fn schema_id() {} }\n",
        "    }\n",
        "}\n",
        "fn second() {\n",
        "    impl<T> LocalJS for Unrelated<T> {}\n",
        "}\n",
    );
    assert_eq!(super::find_generic_json_schema_impl_missing_schema_id(sibling_isolation), Ok(None));

    // Inline child module inside a block overlay detects violations via super::LocalJS.
    let nested_mod_violation = concat!(
        "fn f() {\n",
        "    use schemars::JsonSchema as LocalJS;\n",
        "    mod inner {\n",
        "        impl<T> super::LocalJS for BadWrap<T> {}\n",
        "    }\n",
        "}\n",
    );
    assert_eq!(
        super::find_generic_json_schema_impl_missing_schema_id(nested_mod_violation),
        Ok(Some(4))
    );

    // Macro body resolves public crate:: exports without exposing private root aliases.
    let macro_private_root_alias =
        concat!("use schemars::JsonSchema as J;\n", "sample! { impl<T> crate::J for X<T> {} }\n",);
    assert_eq!(
        super::find_generic_json_schema_impl_missing_schema_id(macro_private_root_alias),
        Ok(None)
    );
    let macro_public_root_alias = concat!(
        "pub use schemars::JsonSchema as J;\n",
        "sample! { impl<T> crate::J for X<T> {} }\n",
    );
    assert_eq!(
        super::find_generic_json_schema_impl_missing_schema_id(macro_public_root_alias),
        Ok(Some(2))
    );
}

#[test]
fn json_schema_scope_overlay_rolls_back_macros() {
    // Block-local non-forwarding macro does not suppress calls in a following sibling block.
    let local_macro_removed = concat!(
        "fn first() {\n",
        "    macro_rules! local_eat { ($x:ident) => { struct $x; }; }\n",
        "    local_eat!(impl<T> schemars::JsonSchema for Ignored<T> {});\n",
        "}\n",
        "fn second() {\n",
        "    local_eat!(impl<T> schemars::JsonSchema for Caught<T> {});\n",
        "}\n",
    );
    assert_eq!(
        super::find_generic_json_schema_impl_missing_schema_id(local_macro_removed),
        Ok(Some(6))
    );

    // Block defining a non-forwarding then forwarding macro does not hide sibling violations.
    let double_transition_removed = concat!(
        "fn first() {\n",
        "    macro_rules! flip { ($x:ident) => { struct $x; }; }\n",
        "    macro_rules! flip { ($($t:tt)*) => { $($t)* }; }\n",
        "    flip!(impl<T> schemars::JsonSchema for OkWrap<T> { fn schema_id() {} });\n",
        "}\n",
        "fn second() {\n",
        "    flip!(impl<T> schemars::JsonSchema for Caught<T> {});\n",
        "}\n",
    );
    assert_eq!(
        super::find_generic_json_schema_impl_missing_schema_id(double_transition_removed),
        Ok(Some(7))
    );

    // Non-forwarding macro inside a block-local inline mod suppresses locally without leaking.
    let nested_mod_macro_local_only = concat!(
        "fn first() {\n",
        "    mod inner {\n",
        "        macro_rules! inner_eat { ($x:ident) => { struct $x; }; }\n",
        "    }\n",
        "    inner_eat!(impl<T> schemars::JsonSchema for Ignored<T> {});\n",
        "}\n",
    );
    assert_eq!(
        super::find_generic_json_schema_impl_missing_schema_id(nested_mod_macro_local_only),
        Ok(None)
    );
    let nested_mod_macro_removed = concat!(
        "fn first() {\n",
        "    mod inner {\n",
        "        macro_rules! inner_eat { ($x:ident) => { struct $x; }; }\n",
        "    }\n",
        "    inner_eat!(impl<T> schemars::JsonSchema for Ignored<T> {});\n",
        "}\n",
        "fn second() {\n",
        "    inner_eat!(impl<T> schemars::JsonSchema for Caught<T> {});\n",
        "}\n",
    );
    assert_eq!(
        super::find_generic_json_schema_impl_missing_schema_id(nested_mod_macro_removed),
        Ok(Some(8))
    );

    // Outer non-forwarding macro shadowed by forwarding macro catches inside block and restores.
    let shadowed_macro_caught = concat!(
        "macro_rules! eat { ($x:ident) => { struct $x; }; }\n",
        "fn first() {\n",
        "    macro_rules! eat { ($($t:tt)*) => { $($t)* }; }\n",
        "    eat!(impl<T> schemars::JsonSchema for CaughtInner<T> {});\n",
        "}\n",
    );
    assert_eq!(
        super::find_generic_json_schema_impl_missing_schema_id(shadowed_macro_caught),
        Ok(Some(4))
    );

    let shadowed_macro_restored = concat!(
        "macro_rules! eat { ($x:ident) => { struct $x; }; }\n",
        "fn first() {\n",
        "    macro_rules! eat { ($($t:tt)*) => { $($t)* }; }\n",
        "    eat!(impl<T> schemars::JsonSchema for OkWrap<T> { fn schema_id() {} });\n",
        "}\n",
        "fn second() {\n",
        "    eat!(impl<T> schemars::JsonSchema for StillIgnored<T> {});\n",
        "}\n",
    );
    assert_eq!(
        super::find_generic_json_schema_impl_missing_schema_id(shadowed_macro_restored),
        Ok(None)
    );

    // Duplicate forwarding macro_rules stays forwarding rather than toggling off.
    let duplicate_forwarding = concat!(
        "macro_rules! fwd_twice { ($($t:tt)*) => { $($t)* }; }\n",
        "macro_rules! fwd_twice { ($($t:tt)*) => { $($t)* }; }\n",
        "fwd_twice!(impl<T> schemars::JsonSchema for CaughtTwice<T> {});\n",
    );
    assert_eq!(
        super::find_generic_json_schema_impl_missing_schema_id(duplicate_forwarding),
        Ok(Some(3))
    );
}

#[test]
fn json_schema_scope_overlay_handles_parent_and_token_bindings() {
    // Nested item and token overlays inherit non-root parent module resolution for super:: paths.
    let item_parent_super = concat!(
        "mod outer {\n",
        "    use schemars::JsonSchema as J;\n",
        "    mod m {\n",
        "        fn f() {\n",
        "            use std::fmt;\n",
        "            impl<T> super::J for X<T> {}\n",
        "        }\n",
        "    }\n",
        "}\n",
    );
    assert_eq!(
        super::find_generic_json_schema_impl_missing_schema_id(item_parent_super),
        Ok(Some(6))
    );
    let token_parent_super = concat!(
        "mod outer {\n",
        "    use schemars::JsonSchema as J;\n",
        "    mod m {\n",
        "        wrap!(use std::fmt; impl<T> super::J for X<T> {} ???);\n",
        "    }\n",
        "}\n",
    );
    assert_eq!(
        super::find_generic_json_schema_impl_missing_schema_id(token_parent_super),
        Ok(Some(4))
    );

    // Token-level local use bindings inherit non-root enclosing function aliases without leaking.
    let token_binding_inherits_fn_scope = concat!(
        "fn f() {\n",
        "    use schemars::JsonSchema as J;\n",
        "    wrap!(use std::fmt; impl<T> J for X<T> {} ???);\n",
        "}\n",
    );
    assert_eq!(
        super::find_generic_json_schema_impl_missing_schema_id(token_binding_inherits_fn_scope),
        Ok(Some(3))
    );
    let token_binding_isolation = concat!(
        "wrap!(use schemars::JsonSchema as TokJS; impl<T> TokJS for OkWrap<T> { fn schema_id() {} } ???);\n",
        "wrap!(impl<T> TokJS for Unrelated<T> {} ???);\n",
    );
    assert_eq!(
        super::find_generic_json_schema_impl_missing_schema_id(token_binding_isolation),
        Ok(None)
    );
}
