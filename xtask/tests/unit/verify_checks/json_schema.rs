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
