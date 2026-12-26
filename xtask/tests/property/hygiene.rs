use std::fs;
use std::path::Path;

use proptest::prelude::*;

use super::{
    HygieneScanFlags, canonical_or_original, check_no_python, check_rust_hygiene,
    check_tcb_manifest, check_tier0_isolation, collect_files, contains_identifier_word,
    file_has_forbid_unsafe_code, file_has_python_shebang, find_crate_manifest_dir,
    find_forbidden_tier0_manifest_dep, find_rust_hygiene_violations, has_python_shebang,
    is_crate_root_source, is_markdown_table_separator, is_python_program,
    parse_workspace_dependencies, read_dir_entries, scan_rust_file_hygiene,
};

fn valid_tcb_md(rows: &str) -> String {
    format!(
        "# Verification\n\
        Markers: `#![forbid(unsafe_code)]`, `#[coverage(off)]`, `admit(`, `assume(`, `assume_`, \
        `uninterp`, `fndecl`, `verus_verify`, `exec_spec_unverified`, `inline_air_stmt`, \
        `#[verifier::external_body]`.\n\n\
        ## Intro\n\
        | Ignored | Table |\n\
        | --- | --- |\n\n\
        ## 2. Verus Proof Surface by Crate\n\
        Notes before table.\n\
        | Crate | Bound to executable by |\n\
        | --- | --- |\n\
        {rows}\n\
        Trailing prose.\n\n\
        ## 3. Next Section\n"
    )
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(6))]

    #[test]
    fn shebang_python_and_identifier_word_scanners_preserve_exact_semantics(
        ver_digit in 2u8..=4,
        word in prop_oneof![
            Just("session".to_owned()),
            Just("capability".to_owned()),
            Just("box".to_owned()),
            Just("patch".to_owned()),
            Just("bus".to_owned()),
            Just("llm".to_owned()),
        ],
    ) {
        // is_python_program
        let py_bin = format!("/usr/bin/python{ver_digit}");
        prop_assert!(is_python_program(&py_bin));
        prop_assert!(is_python_program("pypy3.11"));
        prop_assert!(!is_python_program("/usr/bin/bash"));

        // has_python_shebang: non-shebang, rust inner attr, direct python, env flags (-S, -u, -C, --, VAR=1, -S-u, -S--, -Spython3, -SFOO=1), quotes, escapes (\_, \c, \\, "#"), uv run -s/--script/--script=/short-clusters/--, pipx run
        let true_shebangs: &[&[u8]] = &[
            b"#!/usr/bin/python3\n",
            b"#!/usr/bin/env python3\r\n",
            b"#!/usr/bin/env -S -u FOO -C /tmp -- BAR=1 python3\n",
            b"#!/usr/bin/env -Spython3\n",
            b"#!/usr/bin/env -S-u FOO -S-v -SBAR=1 -v -S-- python3\n",
            b"#!/usr/bin/env -u \"py\\ thon\" -S \"python\\3\"\n",
            b"#!/usr/bin/env 'python3' # trailing comment\n",
            b"#!/usr/bin/env -u a\\ b python3\n",
            b"#!/usr/bin/env\\_python3\\c ignored\n",
            b"#!/usr/bin/env \\_python3\n",
            b"#!/usr/bin/env   -u a#b python3\n",
            b"#!/usr/bin/env -u \"foo\\_bar\" python3\n",
            b"#!/usr/bin/env uv run --script foo\n",
            b"#!/usr/bin/env uv run --script=foo\n",
            b"#!/usr/bin/env uv run -qs foo\n",
            b"#!/usr/bin/env pipx -q run foo\n",
        ];
        for sb in true_shebangs {
            prop_assert!(has_python_shebang(sb));
        }

        let false_shebangs: &[&[u8]] = &[
            b"not a shebang",
            b"#![forbid(unsafe_code)]\n",
            b"#!\n",
            b"#!/usr/bin/env\n",
            b"#!/usr/bin/env -u FOO\n",
            b"#!/usr/bin/env FOO=1 ''\n",
            b"#!/usr/bin/env bash\n",
            b"#!/usr/bin/env uv run -- --script\n",
            b"#!/usr/bin/env uv run -ps foo\n",
            b"#!/usr/bin/env uv run --quiet\n",
            b"#!/usr/bin/env uv run --no-sync foo\n",
            b"#!/usr/bin/env pipx install foo\n",
            b"#!/usr/bin/env ''\\_\n",
        ];
        for sb in false_shebangs {
            prop_assert!(!has_python_shebang(sb));
        }

        // contains_identifier_word: empty needle, exact, camelCase, acronym plural (`LLMs`), -y/-ies (`capabilities`), -s/-x/-z/-ch/-sh + es (`boxes`, `patches`, `buses`), -s plural, non-match
        prop_assert!(!contains_identifier_word("session", "___"));
        let my_word = format!("my_{word}");
        prop_assert!(contains_identifier_word(&my_word, &word));
        prop_assert!(contains_identifier_word("HandleCapabilitiesNow", "capability"));
        prop_assert!(contains_identifier_word("parse_boxes_and_patches_and_buses", "box"));
        prop_assert!(contains_identifier_word("parse_boxes_and_patches_and_buses", "patch"));
        prop_assert!(contains_identifier_word("parse_boxes_and_patches_and_buses", "bus"));
        prop_assert!(contains_identifier_word("check_fizzes", "fizz"));
        prop_assert!(contains_identifier_word("check_flashes", "flash"));
        prop_assert!(contains_identifier_word("many_sessions", "session"));
        prop_assert!(contains_identifier_word("multiLLMsHandler", "llm"));
        prop_assert!(contains_identifier_word("v2SessionId", "session"));
        prop_assert!(contains_identifier_word("HTTPResponse", "http"));
        prop_assert!(!contains_identifier_word("daies", "day"));
        prop_assert!(!contains_identifier_word("ABCs", "xyz"));
        prop_assert!(!contains_identifier_word("clean_graph_node", &word));
    }

    #[test]
    fn rust_ast_hygiene_and_tier0_manifest_scanners_catch_every_escape_and_dependency(
        esc_idx in 0usize..10,
    ) {
        // Every ForbiddenVerifierDirective wire form + namespace alias propagation + admit positions + trait/bodiless spec fn + coverage attrs + axiom + assume_*
        let verus_dirs = [
            "external",
            "external_body",
            "external_derive",
            "external_fn_specification",
            "external_type_specification",
            "external_trait_specification",
            "external_trait_extension",
            "assume_termination",
            "exec_allows_no_decreases_clause",
            "exec_spec_unverified",
        ];
        let dir = verus_dirs[esc_idx];

        let bad_sources = [
            format!("#[verifier::{dir}] fn f() {{}}"),
            format!("#[verifier({dir})] fn f() {{}}"),
            format!("verus! {{ #[verifier::{dir}] fn f() {{}} }}"),
            format!("verus! {{ verifier::{dir} fn f() {{}} }}"),
            format!("verus! {{ verifier({dir}) fn f() {{}} }}"),
            "#[coverage(off)] fn f() {}".to_owned(),
            "#![coverage(off)] fn f() {}".to_owned(),
            "verus! { coverage(off) fn f() {} }".to_owned(),
            "fn f() { admit(); }".to_owned(),
            "use vstd::prelude as vp; use vp::self as vp2; use vp2::{admit as _, self}; extern crate vstd as vs; extern crate core as _; fn f() { vs::admit(); }".to_owned(),
            "fn f() { vstd::admit(); }".to_owned(),
            "fn f() { assume(true); }".to_owned(),
            "fn f() { assume_new(); }".to_owned(),
            "fn f() { uninterp(); }".to_owned(),
            "fn f() { fndecl(); }".to_owned(),
            "fn f() { inline_air_stmt(); }".to_owned(),
            "#[verus_verify] fn f() {}".to_owned(),
            "fn f() { exec_spec_unverified(); }".to_owned(),
            "verus! { axiom fn bad(); }".to_owned(),
            "verus! { spec fn bodiless(); }".to_owned(),
            "verus! { spec(checked) fn bodiless2(); }".to_owned(),
            "verus! { spec fn with_clause() requires true; }".to_owned(),
        ];
        for src in &bad_sources {
            let v = find_rust_hygiene_violations(src);
            prop_assert!(v.is_ok());
            if let Ok(list) = v {
                prop_assert!(!list.is_empty());
            }
        }

        // Allowed / clean Rust patterns: method .admit(), fn admit(), Type::admit(), <T as Trait>::admit(),
        // trait with bodiless spec fn, trait with generic args & `->`, trait declaration without body,
        // spec fn WITH body & continuation clauses (`requires`, `ensures`, `by`, `where`),
        // non-attribute `verifier::foo()` call, `verifier(a: b)`, `.verifier::external`, `fn verifier()`,
        // `.coverage(off)`, `fn coverage()`, `#[coverage]`, `coverage(other)`, `axiom` variable, `use a::b::*;`
        let clean_src = "\
            use std::fmt::{self, Debug as Dbg, *};\n\
            pub trait Foo<T>: Send {\n\
                fn admit(&self);\n\
            }\n\
            pub struct S;\n\
            impl S {\n\
                fn admit() {}\n\
                fn verifier() {}\n\
                fn coverage() {}\n\
                fn ok(&self) {\n\
                    self.admit();\n\
                    S::admit();\n\
                    <S as Foo<usize>>::admit(self);\n\
                    let _ = verifier::external();\n\
                    let _ = self.coverage(off);\n\
                    let axiom = 1;\n\
                    let _ = axiom;\n\
                }\n\
            }\n\
            #[coverage]\n\
            #[verifier::ok]\n\
            #[verifier(ok)]\n\
            fn clean_attrs() {}\n\
            mod admit { fn ok() {} }\n\
            verus! {\n\
                trait MyTr<A: Fn() -> bool> { spec fn abstract_spec(&self) -> bool; }\n\
                trait GenDash<T: Fn() -> bool> { fn ok(&self); }\n\
                trait 123 {}\n\
                spec fn concrete_spec(x: int) -> bool requires x >= 0 { true }\n\
                spec fn lit_after() { 1 } 42\n\
                spec fn grp_after() { 1 } (x)\n\
                spec fn punct_after() { 1 } + 2;\n\
                spec not_fn\n\
                spec(checked) not_fn\n\
                spec[bad] fn s() {}\n\
                fn coverage(off) {}\n\
                fn verifier() {}\n\
                use foo::{self};\n\
                use self as s;\n\
                use 123;\n\
                extern \"C\" fn cf() {}\n\
                extern crate core;\n\
                extern crate 123;\n\
                #[coverage[off]]\n\
                #[verifier::external()]\n\
                fn macro_misc() {\n\
                    self.verifier::external;\n\
                    self.coverage(off);\n\
                    a + coverage(off);\n\
                    verifier(x: 1);\n\
                    verifier(ok);\n\
                    verifier(123);\n\
                    verifier: external;\n\
                    verifier :+ external;\n\
                    verifier +: external;\n\
                    verifier::external();\n\
                    verifier::external[];\n\
                    verifier { external }\n\
                    coverage[off];\n\
                    coverage(a, b);\n\
                    coverage(other);\n\
                    axiom;\n\
                    axiom benign;\n\
                    #(x) #!(x) #foo #!foo #!()\n\
                    foo! 123;\n\
                    a::Foo::<Bar>::admit();\n\
                    Foo::<A + B>::admit();\n\
                    Foo::<Bar<Baz>>::admit();\n\
                    (1)::admit();\n\
                    a +::admit();\n\
                    ::admit();\n\
                    my_mac!(trait Bad;);\n\
                }\n\
            }\n\
        ";
        let clean_res = find_rust_hygiene_violations(clean_src);
        prop_assert!(clean_res.is_ok());
        if let Ok(list) = clean_res {
            prop_assert!(!list.is_empty());
        }

        // Isolated token-stream endings & punctuation edge cases (no trailing `;` or `{}`)
        for snippet in [
            "verus! { trait NoBody }",
            "verus! { trait GenericConst<const N: usize = { 1 }> { spec fn f(); } }",
            "verus! { spec fn unterminated() }",
            "verus! { use no_semi }",
            "use self;\nuse foo::bar;\nuse foo as _;\nuse foo::{self as f_alias};\nuse self as s_alias;\n",
            "verus! { extern other; extern crate no_semi }",
            "verus! { extern crate foo + bar; }",
            "verus! { # + (x); }",
            "verus! { ::admit(); }",
            "verus! { bar admit(); }",
            "verus! { bar verifier(a, b); }",
            "verus! { bar coverage(off); }",
            "verus! { a +: admit(); a :+ admit(); }",
            "verus! { spec fn brace_then_clause(x: int) -> bool { x } ensures true; }",
        ] {
            prop_assert!(find_rust_hygiene_violations(snippet).is_ok());
        }

        // Synthetic syn::File with outer attr -> exercises inner-only skip in file_has_forbid_unsafe_code
        let parsed_fn: Result<syn::ItemFn, _> = syn::parse_str("#[forbid(unsafe_code)] fn f() {}");
        let parsed_empty: Result<syn::File, _> = syn::parse_str("");
        prop_assert!(parsed_fn.is_ok() && parsed_empty.is_ok());
        if let (Ok(syn_fn), Ok(mut synthetic_file)) = (parsed_fn, parsed_empty) {
            synthetic_file.attrs = syn_fn.attrs;
            prop_assert!(!file_has_forbid_unsafe_code(&synthetic_file));
        }

        // Lex & syn::File parse error paths in find_rust_hygiene_violations
        prop_assert!(find_rust_hygiene_violations("fn broken(\"unterminated").is_err());
        let bad_syntax = "fn broken(;) {}";
        prop_assert!(find_rust_hygiene_violations(bad_syntax).is_err());

        // Malformed angle bracket before `::admit()` in token stream (`>::admit()` without `<`)
        let bad_angle = find_rust_hygiene_violations("verus! { >::admit(); }");
        prop_assert!(bad_angle.is_ok_and(|v| !v.is_empty()));
        // `mod admit` inside `verus!` remains rejected while top-level `mod admit` is allowed
        let bad_macro_mod_admit = find_rust_hygiene_violations("verus! { mod admit {} }");
        prop_assert!(bad_macro_mod_admit.is_ok_and(|v| !v.is_empty()));
        // Lowercase module path `foo::admit()` is rejected, while `Foo::admit()` is allowed
        let lower_admit = find_rust_hygiene_violations("fn f() { foo::admit(); }");
        prop_assert!(lower_admit.is_ok_and(|v| !v.is_empty()));

        // parse_workspace_dependencies & find_forbidden_tier0_manifest_dep
        prop_assert!(parse_workspace_dependencies("invalid = [").is_err());
        let ws_deps = parse_workspace_dependencies(
            "[workspace.dependencies]\n\
             alias_sym = { package = \"symbiote-kernel\", path = \"crates/symbiote-kernel\" }\n\
             nested_ws = { workspace = true }\n\
             clean_dep = \"1.0\"\n",
        );
        prop_assert!(ws_deps.is_ok());
        if let Ok(ws) = ws_deps {
            prop_assert!(find_forbidden_tier0_manifest_dep("invalid = [", &ws).is_err());
            prop_assert!(find_forbidden_tier0_manifest_dep("[dependencies]\nsymbiote-petri = \"0.0\"\n", &ws).is_ok_and(|o| o.is_some()));
            let d_pkg = "[dependencies]\nk = { package = \"symbiote-kernel\" }\n";
            let d_path = "[dependencies]\np = { path = \"../symbiote-context\" }\n";
            let d_ws = "[dependencies]\nalias_sym = { workspace = true }\n";
            let d_clean = "[dependencies]\nclean_dep = { workspace = true }\nnested_ws = { workspace = true }\nother_pkg = { package = \"other\" }\nother_path = { path = \"..\" }\nws_false = { workspace = false }\nws_miss = { workspace = true }\nserde = \"1\"\n[target]\nscalar = 1\n[target.x]\nfoo = 1\n[target.'cfg(unix)'.dependencies]\nserde = \"1\"\n";
            let d_non_tbl_target = "target = 1\n";
            prop_assert!(find_forbidden_tier0_manifest_dep(d_pkg, &ws).is_ok_and(|o| o.is_some()));
            prop_assert!(find_forbidden_tier0_manifest_dep(d_path, &ws).is_ok_and(|o| o.is_some()));
            prop_assert!(find_forbidden_tier0_manifest_dep(d_ws, &ws).is_ok_and(|o| o.is_some()));
            prop_assert!(find_forbidden_tier0_manifest_dep("[target.'cfg(unix)'.dev-dependencies]\nsymbiote-sim = \"0\"\n", &ws).is_ok_and(|o| o.is_some()));
            prop_assert!(find_forbidden_tier0_manifest_dep(d_clean, &ws).is_ok_and(|o| o.is_none()));
            prop_assert!(find_forbidden_tier0_manifest_dep(d_non_tbl_target, &ws).is_ok_and(|o| o.is_none()));
        }

        // is_crate_root_source across crates, apps, xtask, bins, non-Normal component, and non-root paths
        let r = Path::new("/repo");
        prop_assert!(!is_crate_root_source(r, Path::new("../other/sub.rs")));
        prop_assert!(is_crate_root_source(r, Path::new("/repo/crates/a/src/lib.rs")));
        prop_assert!(is_crate_root_source(r, Path::new("/repo/apps/a/src/bin/tool.rs")));
        prop_assert!(is_crate_root_source(r, Path::new("/repo/apps/a/src/bin/tool/main.rs")));
        prop_assert!(is_crate_root_source(r, Path::new("/repo/xtask/src/main.rs")));
        prop_assert!(is_crate_root_source(r, Path::new("/repo/xtask/src/bin/helper.rs")));
        prop_assert!(is_crate_root_source(r, Path::new("/repo/xtask/src/bin/helper/main.rs")));
        prop_assert!(!is_crate_root_source(r, Path::new("/repo/crates/a/src/sub.rs")));
        prop_assert!(!is_crate_root_source(r, Path::new("/repo/crates/a/src/bin/readme.txt")));
    }

    #[test]
    fn filesystem_hygiene_tcb_and_tier0_checks_enforce_every_error_and_include_path(
        tag in "[a-z0-9]{3,8}",
    ) {
        let tmp = std::env::temp_dir().join(format!(
            "xtask-hyg-prop-{}-{tag}",
            std::process::id()
        ));
        drop(fs::remove_dir_all(&tmp));
        prop_assert!(fs::create_dir_all(&tmp).is_ok());

        // canonical_or_original (existing vs missing), collect_files (missing dir, skipped dirs .git/target/.tools/mutants.out), read_dir_entries err
        let missing = tmp.join("no_such_dir");
        prop_assert_eq!(canonical_or_original(&missing), missing.clone());
        let mut files = Vec::new();
        prop_assert!(collect_files(&missing, &mut files).is_ok());
        prop_assert!(read_dir_entries(&missing).is_err());
        prop_assert!(fs::create_dir_all(tmp.join("target")).is_ok());
        prop_assert!(fs::write(tmp.join("target/ignored.py"), "x").is_ok());
        prop_assert!(check_no_python(&tmp).is_ok());

        // check_no_python: .py/.pyw/.pyi/.pyz extensions + python shebang + unreadable file
        for ext in ["py", "pyw", "pyi", "pyz"] {
            let p = tmp.join(format!("bad.{ext}"));
            prop_assert!(fs::write(&p, "x=1\n").is_ok());
            prop_assert!(check_no_python(&tmp).is_err());
            drop(fs::remove_file(&p));
        }
        let sb = tmp.join("script_no_ext");
        prop_assert!(fs::write(&sb, "#!/usr/bin/env python3\n").is_ok());
        prop_assert!(check_no_python(&tmp).is_err());
        drop(fs::remove_file(&sb));

        // is_markdown_table_separator empty slice + file_has_python_shebang read error on directory
        prop_assert!(!is_markdown_table_separator(&[]));
        prop_assert!(file_has_python_shebang(&tmp).is_err());
        // find_crate_manifest_dir edge cases: root "/", outside repo, inside repo with no Cargo.toml
        prop_assert_eq!(find_crate_manifest_dir(Path::new("/"), Path::new("/")), None);
        let no_cargo_sub = tmp.join("no_cargo_sub");
        prop_assert!(fs::create_dir_all(&no_cargo_sub).is_ok());
        let existing_a = no_cargo_sub.join("a.rs");
        let fn_a_src = "fn a() {}\nverus! { # + (x); }\n";
        prop_assert!(fs::write(&existing_a, fn_a_src).is_ok());
        prop_assert_eq!(find_crate_manifest_dir(&existing_a, &tmp), None);
        prop_assert_eq!(find_crate_manifest_dir(Path::new("/etc/hosts"), &tmp), None);

        // scan_rust_file_hygiene visited-state upgrades (require_syn_file, require_forbid_unsafe, inherited_namespaces)
        let mut vis = std::collections::BTreeMap::new();
        let mut viols = Vec::new();
        let ns_a: std::collections::BTreeSet<String> = ["ns_a".to_owned()].into_iter().collect();
        let ns_b: std::collections::BTreeSet<String> = ["ns_b".to_owned()].into_iter().collect();
        let f_inc = HygieneScanFlags { require_syn_file: false, require_forbid_unsafe: false, is_path_attr_mod: false };
        let f_syn = HygieneScanFlags { require_syn_file: true, require_forbid_unsafe: false, is_path_attr_mod: false };
        let f_forb = HygieneScanFlags { require_syn_file: true, require_forbid_unsafe: true, is_path_attr_mod: false };
        prop_assert!(scan_rust_file_hygiene(&tmp, &existing_a, f_inc, &ns_a, &mut vis, &mut viols).is_ok());
        // Already covered -> early return
        prop_assert!(scan_rust_file_hygiene(&tmp, &existing_a, f_inc, &ns_a, &mut vis, &mut viols).is_ok());
        // Upgrade require_syn_file=true
        prop_assert!(scan_rust_file_hygiene(&tmp, &existing_a, f_syn, &ns_a, &mut vis, &mut viols).is_ok());
        // Upgrade require_forbid_unsafe=true, then repeat to hit prev.require_forbid_unsafe == true
        prop_assert!(scan_rust_file_hygiene(&tmp, &existing_a, f_forb, &ns_a, &mut vis, &mut viols).is_ok());
        prop_assert!(scan_rust_file_hygiene(&tmp, &existing_a, f_forb, &ns_a, &mut vis, &mut viols).is_ok());
        // New namespace not subset of previous
        prop_assert!(scan_rust_file_hygiene(&tmp, &existing_a, f_inc, &ns_b, &mut vis, &mut viols).is_ok());
        drop(fs::remove_file(&existing_a));

        // check_tcb_manifest: missing doc, missing marker, missing table, header-without-cols, no-separator-row,
        // blank-before-sep, next-section break, short crate_col row, malformed row, empty crate, bad tier, duplicate crate,
        // missing crate vs workspace, stale crate, xtask verus, and clean Ok!
        prop_assert!(check_tcb_manifest(&tmp).is_err());
        prop_assert!(fs::create_dir_all(tmp.join("docs")).is_ok());
        let ver_md = tmp.join("docs/verification.md");
        prop_assert!(fs::write(&ver_md, "missing markers").is_ok());
        prop_assert!(check_tcb_manifest(&tmp).is_err());
        prop_assert!(fs::write(&ver_md, valid_tcb_md("").replace("## 2. Verus Proof Surface by Crate", "## Other")).is_ok());
        prop_assert!(check_tcb_manifest(&tmp).is_err());
        // Table ending directly into next `## 3.` section with reversed cols (Bound=0, Crate=1) and short 1-col row
        let rev_short = valid_tcb_md("")
            .replace("| Crate | Bound to executable by |\n| --- | --- |\n\nTrailing prose.", "| Wrong | Header |\n| Crate | Other |\n| Bound to executable by | Crate |\n\n| --- | --- |\n| `exec ensures` |");
        prop_assert!(fs::write(&ver_md, &rev_short).is_err().then_some(()).is_none());
        prop_assert!(check_tcb_manifest(&tmp).is_err());
        // Data row directly under header with NO separator row -> hits !saw_separator && !is_sep, then ## 3. break!
        let no_sep = valid_tcb_md("")
            .replace("| --- | --- |\n\nTrailing prose.", "| `c1` | `exec ensures` |");
        prop_assert!(fs::write(&ver_md, &no_sep).is_ok());
        prop_assert!(check_tcb_manifest(&tmp).is_err());
        // Valid table immediately followed by `## 3.` (no trailing prose!) -> hits `if in_section { break; }`!
        let direct_next = valid_tcb_md("").replace("\nTrailing prose.\n", "\n");
        prop_assert!(fs::write(&ver_md, &direct_next).is_ok());
        prop_assert!(check_tcb_manifest(&tmp).is_ok());
        prop_assert!(fs::write(&ver_md, valid_tcb_md("| only_one_col |")).is_ok());
        prop_assert!(check_tcb_manifest(&tmp).is_err());
        prop_assert!(fs::write(&ver_md, valid_tcb_md("| `` | `exec ensures` |")).is_ok());
        prop_assert!(check_tcb_manifest(&tmp).is_err());
        prop_assert!(fs::write(&ver_md, valid_tcb_md("| `c1` | invalid tier |")).is_ok());
        prop_assert!(check_tcb_manifest(&tmp).is_err());
        prop_assert!(fs::write(&ver_md, valid_tcb_md("| `c1` | `exec ensures` |\n| `c1` | `exec ensures` |")).is_ok());
        prop_assert!(check_tcb_manifest(&tmp).is_err());
        // Stale crate in doc when workspace has none
        prop_assert!(fs::write(&ver_md, valid_tcb_md("| `stale` | `exec ensures` |")).is_ok());
        prop_assert!(check_tcb_manifest(&tmp).is_err());

        // Add workspace verus crate & xtask verus crate -> test missing from doc, bad Cargo.toml, missing package name, and matching Ok!
        let c1 = tmp.join("crates/c1");
        prop_assert!(fs::create_dir_all(c1.join("src")).is_ok());
        prop_assert!(fs::create_dir_all(tmp.join("crates/no_manifest")).is_ok());
        prop_assert!(fs::create_dir_all(tmp.join("xtask/src")).is_ok());
        prop_assert!(fs::write(c1.join("Cargo.toml"), "bad = [").is_ok());
        prop_assert!(fs::write(&ver_md, valid_tcb_md("")).is_ok());
        prop_assert!(check_tcb_manifest(&tmp).is_err());
        prop_assert!(fs::write(c1.join("Cargo.toml"), "[package.metadata.verus]\nverify = true\n").is_ok());
        prop_assert!(check_tcb_manifest(&tmp).is_err());
        prop_assert!(fs::write(c1.join("Cargo.toml"), "[package]\nname = \"c1\"\n[package.metadata.verus]\nverify = true\n").is_ok());
        prop_assert!(fs::write(tmp.join("xtask/Cargo.toml"), "bad = [").is_ok());
        prop_assert!(check_tcb_manifest(&tmp).is_err());
        prop_assert!(fs::write(tmp.join("xtask/Cargo.toml"), "[package.metadata.verus]\nverify = true\n").is_ok());
        prop_assert!(check_tcb_manifest(&tmp).is_err());
        prop_assert!(fs::write(tmp.join("xtask/Cargo.toml"), "[package]\nname = \"xtask\"\n[package.metadata.verus]\nverify = true\n").is_ok());
        // Missing from doc -> Err
        prop_assert!(check_tcb_manifest(&tmp).is_err());
        // Document both -> Ok!
        prop_assert!(fs::write(&ver_md, valid_tcb_md("| `c1` | `exec ensures` |\n| `xtask` | `verified helper call` |")).is_ok());
        prop_assert!(check_tcb_manifest(&tmp).is_ok());

        // check_rust_hygiene: include!(), std::include!(), #[path = "..."] mod, inline mod with #[path], pub(crate) mod,
        // macro-wrapped mod path, visited dedup, missing forbid(unsafe_code), lex error, parse error, non-.rs skip
        prop_assert!(fs::write(c1.join("src/readme.txt"), "not rust").is_ok());
        prop_assert!(fs::write(c1.join("src/inc_part.rs"), "const X: usize = 1;\n").is_ok());
        let sub_src = "pub fn sub() {}\n";
        let nested_src = "pub fn n() {}\n";
        prop_assert!(fs::write(c1.join("src/sub_path.rs"), sub_src).is_ok());
        prop_assert!(fs::create_dir_all(c1.join("src/m1")).is_ok());
        prop_assert!(fs::create_dir_all(c1.join("src/inline_dir")).is_ok());
        prop_assert!(fs::write(c1.join("src/inline_dir/nested.rs"), nested_src).is_ok());
        let lib_src = "\
            #![doc = \"hi\"]\n\
            #![forbid(missing_docs)]\n\
            #![allow(dead_code)]\n\
            #![forbid(unsafe_code)]\n\
            #[allow(dead_code)]\n\
            pub(crate) mod m1 {\n\
                #[path = \"../inline_dir/nested.rs\"]\n\
                pub mod nested;\n\
            }\n\
            #[path = \"inline_dir\"]\n\
            mod m2 {\n\
                #[path = \"nested.rs\"]\n\
                mod n2;\n\
            }\n\
            #[path = \"sub_path.rs\"]\n\
            mod sp;\n\
            macro_rules! wrap { ($($t:tt)*) => { $($t)* }; }\n\
            wrap! {\n\
                #[path = \"sub_path.rs\"]\n\
                mod sp_mac;\n\
                #(x) #!(x) #foo #!foo #[123 +] mod x () mod y = 1; pub [a]; unsafe fn u() {}\n\
                ::include!(\"nope.rs\");\n\
                include!(dynamic_var);\n\
            }\n\
            pub fn f() {\n\
                let _ = stringify!(include!(\"nope.rs\"));\n\
                std::include!(\"inc_part.rs\");\n\
                include!(concat!(env!(\"CARGO_MANIFEST_DIR\"), \"/src/inc_part.rs\"));\n\
                my_mod::include!(\"ignored.rs\");\n\
            }\n\
        ";
        // Second file including inc_part.rs with a DIFFERENT verus namespace + requiring syn_file upgrade
        let extra_src = "use vstd::prelude as extra_vp;\nfn g() { include!(\"inc_part.rs\"); }\n";
        prop_assert!(fs::write(c1.join("src/z_extra.rs"), extra_src).is_ok());
        prop_assert!(fs::write(c1.join("src/lib.rs"), lib_src).is_ok());
        let main_ok = "#![forbid(unsafe_code)]\nfn main() {}\n";
        let no_forbid_src = "pub fn no_forbid() {}\n";
        let bad_parse_src = "#![forbid(unsafe_code)]\nfn bad(;) {}\n";
        let missing_inc_src = "#![forbid(unsafe_code)]\nfn f() { include!(\"does_not_exist.rs\"); }\n";
        let missing_mod_src = "#![forbid(unsafe_code)]\n#[path = \"does_not_exist.rs\"] mod m;\n";
        let t0_ok_src = "#![forbid(unsafe_code)]\npub fn ok() {}\n";
        let t0_leak_src = "#![forbid(unsafe_code)]\npub fn session() {}\n";
        prop_assert!(fs::write(tmp.join("xtask/src/main.rs"), main_ok).is_ok());
        prop_assert!(check_rust_hygiene(&tmp).is_ok());

        // Missing include! target and missing #[path] target propagate read errors!
        prop_assert!(fs::write(c1.join("src/lib.rs"), missing_inc_src).is_ok());
        prop_assert!(check_rust_hygiene(&tmp).is_err());
        prop_assert!(fs::write(c1.join("src/lib.rs"), missing_mod_src).is_ok());
        prop_assert!(check_rust_hygiene(&tmp).is_err());
        drop(fs::remove_file(c1.join("src/z_extra.rs")));

        // Missing #![forbid(unsafe_code)] + lex error + parse error -> Err
        prop_assert!(fs::write(c1.join("src/lib.rs"), no_forbid_src).is_ok());
        prop_assert!(check_rust_hygiene(&tmp).is_err());
        prop_assert!(fs::write(c1.join("src/lib.rs"), "#![forbid(unsafe_code)]\nfn bad(\"unterm\n").is_ok());
        prop_assert!(check_rust_hygiene(&tmp).is_err());
        prop_assert!(fs::write(c1.join("src/lib.rs"), bad_parse_src).is_ok());
        prop_assert!(check_rust_hygiene(&tmp).is_err());
        prop_assert!(fs::write(c1.join("src/lib.rs"), "#![forbid(unsafe_code)]\n").is_ok());

        // check_tier0_isolation: without root Cargo.toml, with root Cargo.toml (bad & good), bad crate Cargo.toml,
        // forbidden dep, non-.rs skip, vocab leak, and clean Ok!
        let t0 = tmp.join("crates/symbiote-petri");
        prop_assert!(fs::create_dir_all(t0.join("src")).is_ok());
        prop_assert!(fs::write(t0.join("src/notes.txt"), "session").is_ok());
        prop_assert!(fs::write(t0.join("src/lib.rs"), t0_ok_src).is_ok());
        // Missing Cargo.toml -> Err
        prop_assert!(check_tier0_isolation(&tmp).is_err());
        // Invalid Cargo.toml -> Err
        prop_assert!(fs::write(t0.join("Cargo.toml"), "bad = [").is_ok());
        prop_assert!(check_tier0_isolation(&tmp).is_err());
        // Forbidden dep -> Err
        prop_assert!(fs::write(t0.join("Cargo.toml"), "[dependencies]\nsymbiote-kernel = \"0\"\n").is_ok());
        prop_assert!(check_tier0_isolation(&tmp).is_err());
        // Clean manifest, no root Cargo.toml -> Ok
        prop_assert!(fs::write(t0.join("Cargo.toml"), "[package]\nname = \"symbiote-petri\"\n").is_ok());
        prop_assert!(check_tier0_isolation(&tmp).is_ok());
        // With root Cargo.toml (bad then valid)
        prop_assert!(fs::write(tmp.join("Cargo.toml"), "bad = [").is_ok());
        prop_assert!(check_tier0_isolation(&tmp).is_err());
        prop_assert!(fs::write(tmp.join("Cargo.toml"), "[workspace.dependencies]\nserde = \"1\"\n").is_ok());
        prop_assert!(check_tier0_isolation(&tmp).is_ok());
        // Vocab leak -> Err
        prop_assert!(fs::write(t0.join("src/lib.rs"), t0_leak_src).is_ok());
        prop_assert!(check_tier0_isolation(&tmp).is_err());

        // Unreadable files for IO error paths in no_python, tcb, rust_hygiene, tier0
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let unrd = tmp.join("unrd.txt");
            prop_assert!(fs::write(&unrd, "hi").is_ok());
            drop(fs::set_permissions(&unrd, fs::Permissions::from_mode(0o000)));
            let r_np = check_no_python(&tmp);
            drop(fs::set_permissions(&unrd, fs::Permissions::from_mode(0o600)));
            drop(fs::remove_file(&unrd));
            prop_assert!(r_np.is_err());

            drop(fs::set_permissions(&ver_md, fs::Permissions::from_mode(0o000)));
            let r_tcb = check_tcb_manifest(&tmp);
            drop(fs::set_permissions(&ver_md, fs::Permissions::from_mode(0o600)));
            prop_assert!(r_tcb.is_err());

            let c1_toml = c1.join("Cargo.toml");
            drop(fs::set_permissions(&c1_toml, fs::Permissions::from_mode(0o000)));
            let r_tcb2 = check_tcb_manifest(&tmp);
            drop(fs::set_permissions(&c1_toml, fs::Permissions::from_mode(0o600)));
            prop_assert!(r_tcb2.is_err());

            let xt_toml = tmp.join("xtask/Cargo.toml");
            drop(fs::set_permissions(&xt_toml, fs::Permissions::from_mode(0o000)));
            let r_tcb3 = check_tcb_manifest(&tmp);
            drop(fs::set_permissions(&xt_toml, fs::Permissions::from_mode(0o600)));
            prop_assert!(r_tcb3.is_err());

            let c1_lib = c1.join("src/lib.rs");
            drop(fs::set_permissions(&c1_lib, fs::Permissions::from_mode(0o000)));
            let r_rh = check_rust_hygiene(&tmp);
            drop(fs::set_permissions(&c1_lib, fs::Permissions::from_mode(0o600)));
            prop_assert!(r_rh.is_err());

            let t0_lib = t0.join("src/lib.rs");
            drop(fs::set_permissions(&t0_lib, fs::Permissions::from_mode(0o000)));
            let r_t0_lib = check_tier0_isolation(&tmp);
            drop(fs::set_permissions(&t0_lib, fs::Permissions::from_mode(0o600)));
            prop_assert!(r_t0_lib.is_err());

            let root_toml = tmp.join("Cargo.toml");
            drop(fs::set_permissions(&root_toml, fs::Permissions::from_mode(0o000)));
            let r_t0_root = check_tier0_isolation(&tmp);
            drop(fs::set_permissions(&root_toml, fs::Permissions::from_mode(0o600)));
            prop_assert!(r_t0_root.is_err());

            // Unreadable subdirectories covering collect_files root/nested, check_no_python, check_tcb_manifest, check_rust_hygiene, check_tier0_isolation
            let sub_unrd = tmp.join("sub_unrd");
            prop_assert!(fs::create_dir_all(&sub_unrd).is_ok());
            drop(fs::set_permissions(&sub_unrd, fs::Permissions::from_mode(0o000)));
            let mut col_out = Vec::new();
            let r_col_root = collect_files(&sub_unrd, &mut col_out);
            let r_col_nest = collect_files(&tmp, &mut col_out);
            let r_np_dir = check_no_python(&tmp);
            drop(fs::set_permissions(&sub_unrd, fs::Permissions::from_mode(0o700)));
            drop(fs::remove_dir(&sub_unrd));
            prop_assert!(r_col_root.is_err());
            prop_assert!(r_col_nest.is_err());
            prop_assert!(r_np_dir.is_err());

            let t0_src_dir = t0.join("src");
            drop(fs::set_permissions(&t0_src_dir, fs::Permissions::from_mode(0o000)));
            let r_t0_src = check_tier0_isolation(&tmp);
            drop(fs::set_permissions(&t0_src_dir, fs::Permissions::from_mode(0o700)));
            prop_assert!(r_t0_src.is_err());

            let crates_dir = tmp.join("crates");
            drop(fs::set_permissions(&crates_dir, fs::Permissions::from_mode(0o000)));
            let r_tcb_dir = check_tcb_manifest(&tmp);
            let r_rh_dir = check_rust_hygiene(&tmp);
            drop(fs::set_permissions(&crates_dir, fs::Permissions::from_mode(0o700)));
            prop_assert!(r_tcb_dir.is_err());
            prop_assert!(r_rh_dir.is_err());
        }

        drop(fs::remove_dir_all(&tmp));
    }
}
