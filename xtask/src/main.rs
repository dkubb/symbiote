//! Self-hosted repository automation for `symbiote`.

#![forbid(unsafe_code)]

mod primitive_audit;
mod verify_checks;

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};

/// Supported `cargo xtask` subcommands.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TaskCommand {
    /// Type-check workspace and `xtask`.
    #[verin(wire = "check")]
    Check,
    /// Check formatting across workspace and `xtask`.
    #[verin(wire = "fmt-check")]
    FmtCheck,
    /// Run Clippy across workspace and `xtask`.
    #[verin(wire = "lint")]
    Lint,
    /// Run unit, integration, and doc tests.
    #[verin(wire = "test")]
    Test,
    /// Check Markdown files with `mado`.
    #[verin(wire = "docs")]
    Docs,
    /// Build rustdoc with warnings denied.
    #[verin(wire = "doc-build")]
    DocBuild,
    /// Verify AST hygiene, layer isolation, and TCB manifest.
    #[verin(wire = "verify")]
    Verify,
    /// Run Verus formal verification on Verus-enabled crates.
    #[verin(wire = "verus")]
    Verus,
    /// Run LLVM-cov coverage summary across the workspace.
    #[verin(wire = "coverage")]
    Coverage,
    /// Run `cargo-deny` supply-chain checks.
    #[verin(wire = "deny")]
    Deny,
    /// Run diff-scoped RTI isolated coverage and mutation gate.
    #[verin(wire = "rti")]
    Rti,
    /// Run full-workspace RTI isolated coverage and mutation audit.
    #[verin(wire = "rti-all")]
    RtiAll,
    /// Run `ast-grep` primitive-obsession audit across crates and apps.
    #[verin(wire = "primitive-audit")]
    PrimitiveAudit,
    /// Run the full PR verification gate.
    #[verin(wire = "ci")]
    Ci,
}

fn main() -> ExitCode {
    let mut args = env::args().skip(1);
    let Some(raw_cmd) = args.next() else {
        print_usage();
        return ExitCode::FAILURE;
    };
    let extra_args: Vec<String> = args.collect();

    let Ok(cmd) = TaskCommand::parse(&raw_cmd) else {
        eprintln!("unknown xtask command: `{raw_cmd}`");
        print_usage();
        return ExitCode::FAILURE;
    };

    let repo_root = match resolve_repo_root() {
        Ok(path) => path,
        Err(err) => {
            eprintln!("error: {err}");
            return ExitCode::FAILURE;
        }
    };

    match dispatch(cmd, &repo_root, &extra_args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("xtask `{}` failed: {err}", cmd.as_str());
            ExitCode::FAILURE
        }
    }
}

fn print_usage() {
    eprintln!("Usage: cargo xtask <command>");
    eprintln!("Commands:");
    for variant in TaskCommand::members() {
        eprintln!("  {}", variant.as_str());
    }
}

fn resolve_repo_root() -> Result<PathBuf, String> {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    manifest_dir
        .parent()
        .map(Path::to_path_buf)
        .ok_or_else(|| "xtask manifest has no parent repository directory".to_owned())
}

fn dispatch(cmd: TaskCommand, repo_root: &Path, extra_args: &[String]) -> Result<(), String> {
    match cmd {
        TaskCommand::Check => run_check(repo_root),
        TaskCommand::FmtCheck => run_fmt_check(repo_root),
        TaskCommand::Lint => run_lint(repo_root),
        TaskCommand::Test => run_test(repo_root),
        TaskCommand::Docs => run_docs(repo_root),
        TaskCommand::DocBuild => run_doc_build(repo_root),
        TaskCommand::Verify => run_verify(repo_root),
        TaskCommand::Verus => run_verus(repo_root),
        TaskCommand::Coverage => run_coverage(repo_root),
        TaskCommand::Deny => run_deny(repo_root),
        TaskCommand::Rti => run_rti(repo_root, false, extra_args),
        TaskCommand::RtiAll => run_rti(repo_root, true, extra_args),
        TaskCommand::PrimitiveAudit => primitive_audit::run(repo_root, extra_args),
        TaskCommand::Ci => {
            run_fmt_check(repo_root)?;
            run_check(repo_root)?;
            run_lint(repo_root)?;
            run_test(repo_root)?;
            run_docs(repo_root)?;
            run_doc_build(repo_root)?;
            run_verify(repo_root)?;
            run_verus(repo_root)
        }
    }
}

fn run_rti(repo_root: &Path, all_functions: bool, extra_args: &[String]) -> Result<(), String> {
    let rti_bin = env::var("RTI_BIN").unwrap_or_else(|_| "rti".to_owned());
    let mut owned_args = vec!["--coverage".to_owned(), "--mutate".to_owned()];
    if all_functions {
        owned_args.push("--all-functions".to_owned());
    }
    owned_args.extend(extra_args.iter().cloned());
    let arg_refs: Vec<&str> = owned_args.iter().map(String::as_str).collect();
    run_status(repo_root, &rti_bin, &arg_refs, &[])
}

fn run_status(
    repo_root: &Path,
    program: &str,
    args: &[&str],
    envs: &[(&str, String)],
) -> Result<(), String> {
    let mut command = Command::new(program);
    command.current_dir(repo_root).args(args).stdin(Stdio::inherit());
    for (k, v) in envs {
        command.env(k, v);
    }
    let status = command.status().map_err(|err| format!("failed to spawn `{program}`: {err}"))?;
    if !status.success() {
        return Err(format!("`{program} {}` exited with {status}", args.join(" ")));
    }
    Ok(())
}

fn run_check(repo_root: &Path) -> Result<(), String> {
    run_status(repo_root, "cargo", &["check", "--workspace", "--all-targets"], &[])?;
    run_status(
        repo_root,
        "cargo",
        &["check", "--manifest-path", "xtask/Cargo.toml", "--all-targets"],
        &[],
    )
}

fn run_fmt_check(repo_root: &Path) -> Result<(), String> {
    run_status(repo_root, "cargo", &["fmt", "--all", "--", "--check"], &[])?;
    run_status(
        repo_root,
        "cargo",
        &["fmt", "--manifest-path", "xtask/Cargo.toml", "--", "--check"],
        &[],
    )
}

fn run_lint(repo_root: &Path) -> Result<(), String> {
    run_status(
        repo_root,
        "cargo",
        &["clippy", "--workspace", "--all-targets", "--", "-D", "warnings"],
        &[],
    )?;
    run_status(
        repo_root,
        "cargo",
        &["clippy", "--manifest-path", "xtask/Cargo.toml", "--all-targets", "--", "-D", "warnings"],
        &[],
    )
}

fn has_library_crates(repo_root: &Path) -> bool {
    let crates_dir = repo_root.join("crates");
    fs::read_dir(&crates_dir).is_ok_and(|entries| {
        entries.flatten().any(|entry| entry.path().join("src/lib.rs").is_file())
    })
}

fn run_test(repo_root: &Path) -> Result<(), String> {
    run_status(repo_root, "cargo", &["test", "--workspace", "--all-targets"], &[])?;
    if has_library_crates(repo_root) {
        run_status(repo_root, "cargo", &["test", "--workspace", "--doc"], &[])?;
    }
    run_status(repo_root, "cargo", &["test", "--manifest-path", "xtask/Cargo.toml"], &[])
}

fn run_docs(repo_root: &Path) -> Result<(), String> {
    run_status(repo_root, "mado", &["check", "."], &[])
}

fn run_doc_build(repo_root: &Path) -> Result<(), String> {
    run_status(
        repo_root,
        "cargo",
        &["doc", "--no-deps", "--workspace"],
        &[("RUSTDOCFLAGS", "-D warnings".to_owned())],
    )
}

fn run_coverage(repo_root: &Path) -> Result<(), String> {
    run_status(
        repo_root,
        "cargo",
        &["llvm-cov", "--workspace", "--all-targets", "--summary-only"],
        &[],
    )
}

fn run_deny(repo_root: &Path) -> Result<(), String> {
    run_status(repo_root, "cargo", &["deny", "check"], &[])
}

fn run_verify(repo_root: &Path) -> Result<(), String> {
    check_no_python(repo_root)?;
    check_tcb_manifest(repo_root)?;
    check_rust_hygiene(repo_root)?;
    check_tier0_isolation(repo_root)?;
    verify_checks::run_all(repo_root)?;
    println!(
        "verify: passed no-Python, TCB manifest, AST hygiene, Tier 0 isolation, and SDLC ratchets"
    );
    Ok(())
}

pub(crate) fn collect_files(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), String> {
    if !dir.exists() {
        return Ok(());
    }
    let entries = fs::read_dir(dir)
        .map_err(|err| format!("failed to read directory `{}`: {err}", dir.display()))?;
    for entry in entries {
        let entry = entry.map_err(|err| format!("failed to read entry: {err}"))?;
        let path = entry.path();
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if matches!(name_str.as_ref(), ".git" | "target" | ".tools" | "mutants.out") {
            continue;
        }
        if path.is_dir() {
            collect_files(&path, out)?;
        } else {
            out.push(path);
        }
    }
    Ok(())
}

fn check_no_python(repo_root: &Path) -> Result<(), String> {
    let mut files = Vec::new();
    collect_files(repo_root, &mut files)?;
    for file in files {
        if file.extension().and_then(|e| e.to_str()) == Some("py") {
            return Err(format!("Python script forbidden: `{}`", file.display()));
        }
    }
    Ok(())
}

fn check_tcb_manifest(repo_root: &Path) -> Result<(), String> {
    let manifest = repo_root.join("docs/verification.md");
    if !manifest.is_file() {
        return Err(format!("missing TCB manifest `{}`", manifest.display()));
    }
    Ok(())
}

fn check_rust_hygiene(repo_root: &Path) -> Result<(), String> {
    for root in ["crates", "apps"] {
        let mut files = Vec::new();
        collect_files(&repo_root.join(root), &mut files)?;
        for file in files {
            if file.extension().and_then(|e| e.to_str()) != Some("rs") {
                continue;
            }
            let content = fs::read_to_string(&file)
                .map_err(|err| format!("failed to read `{}`: {err}", file.display()))?;
            if let Some(pattern) = find_forbidden_rust_pattern(&content) {
                return Err(format!("forbidden pattern `{pattern}` found in `{}`", file.display()));
            }
        }
    }
    Ok(())
}

fn find_forbidden_rust_pattern(content: &str) -> Option<&'static str> {
    const ALWAYS_FORBIDDEN: &[&str] = &[
        "#[coverage(off)]",
        "assume_",
        "exec_spec_unverified",
        "inline_air_stmt",
        "#[verifier::external_body]",
        "pervasive::admit(",
        "pervasive::assume(",
    ];

    for &pattern in ALWAYS_FORBIDDEN {
        if content.contains(pattern) {
            return Some(pattern);
        }
    }

    ["admit(", "assume("].into_iter().find(|&call| contains_free_verus_call(content, call))
}

fn contains_free_verus_call(content: &str, call: &str) -> bool {
    let bytes = content.as_bytes();
    for (idx, _) in content.match_indices(call) {
        let prefix = content[..idx].trim_end();
        // Skip method calls (`.admit(`), qualified non-pervasive paths (`EventLog::admit(`),
        // definitions (`fn admit(`), or identifiers ending with `admit` (`re_admit(`).
        if idx > 0 && is_ident_char(bytes[idx - 1]) {
            continue;
        }
        if prefix.ends_with('.') || prefix.ends_with("::") || prefix.ends_with("fn") {
            continue;
        }
        return true;
    }
    false
}

fn check_tier0_isolation(repo_root: &Path) -> Result<(), String> {
    const TIER0_CRATES: &[(&str, &[&str])] = &[
        (
            "symbiote-petri",
            &["session", "revision", "context", "capability", "executor", "scheduler", "llm"],
        ),
        (
            "symbiote-event-log",
            &[
                "petri",
                "workflow",
                "session",
                "revision",
                "context",
                "capability",
                "executor",
                "scheduler",
                "llm",
            ],
        ),
        (
            "symbiote-context",
            &[
                "petri",
                "workflow",
                "session",
                "revision",
                "executor",
                "scheduler",
                "event_log",
                "llm",
            ],
        ),
    ];

    for (crate_name, banned_words) in TIER0_CRATES {
        let crate_dir = repo_root.join("crates").join(crate_name);
        if !crate_dir.is_dir() {
            continue;
        }
        let cargo_toml = fs::read_to_string(crate_dir.join("Cargo.toml"))
            .map_err(|err| format!("failed to read Cargo.toml for `{crate_name}`: {err}"))?;
        for line in cargo_toml.lines() {
            let trimmed = line.trim();
            if trimmed.starts_with("symbiote-") {
                return Err(format!("Tier 0 crate `{crate_name}` must not depend on `{trimmed}`"));
            }
        }

        let mut src_files = Vec::new();
        collect_files(&crate_dir.join("src"), &mut src_files)?;
        for file in src_files {
            if file.extension().and_then(|e| e.to_str()) != Some("rs") {
                continue;
            }
            let content = fs::read_to_string(&file)
                .map_err(|err| format!("failed to read `{}`: {err}", file.display()))?;
            let lower = content.to_ascii_lowercase();
            for word in *banned_words {
                if contains_identifier_word(&lower, word) {
                    return Err(format!(
                        "Tier 0 vocabulary leak: `{word}` found in `{}`",
                        file.display()
                    ));
                }
            }
        }
    }
    Ok(())
}

fn contains_identifier_word(haystack: &str, needle: &str) -> bool {
    let bytes = haystack.as_bytes();
    let nlen = needle.len();
    for (idx, _) in haystack.match_indices(needle) {
        let prev_ok = idx == 0 || !is_ident_char(bytes[idx - 1]);
        let next_idx = idx + nlen;
        let next_ok = next_idx == bytes.len() || !is_ident_char(bytes[next_idx]);
        if prev_ok && next_ok {
            return true;
        }
    }
    false
}

const fn is_ident_char(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

fn find_verus_dir(repo_root: &Path) -> Option<PathBuf> {
    if let Ok(custom) = env::var("VERUS_BIN_DIR") {
        let dir = PathBuf::from(custom);
        if dir.join("cargo-verus").is_file() {
            return Some(dir);
        }
    }
    let candidates = [
        repo_root.join(".tools/verus-arm64-macos"),
        repo_root.join("../vs-next/.tools/verus-arm64-macos"),
    ];
    candidates.into_iter().find(|p| p.join("cargo-verus").is_file())
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct VerusPackage {
    name: String,
    has_serde: bool,
}

fn discover_verus_packages(repo_root: &Path) -> Result<Vec<VerusPackage>, String> {
    let crates_dir = repo_root.join("crates");
    if !crates_dir.is_dir() {
        return Ok(Vec::new());
    }
    let mut packages = Vec::new();
    let entries = fs::read_dir(&crates_dir)
        .map_err(|err| format!("failed to read `{}`: {err}", crates_dir.display()))?;
    for entry in entries {
        let entry = entry.map_err(|err| format!("failed to read crate entry: {err}"))?;
        let manifest_path = entry.path().join("Cargo.toml");
        if !manifest_path.is_file() {
            continue;
        }
        let content = fs::read_to_string(&manifest_path)
            .map_err(|err| format!("failed to read `{}`: {err}", manifest_path.display()))?;
        if content.contains("[package.metadata.verus]") && content.contains("verify = true") {
            let name = parse_package_name(&content)
                .ok_or_else(|| format!("missing package name in `{}`", manifest_path.display()))?;
            let has_serde = has_manifest_feature(&content, "serde");
            packages.push(VerusPackage { name, has_serde });
        }
    }
    packages.sort();
    Ok(packages)
}

fn has_manifest_feature(cargo_toml: &str, feature_name: &str) -> bool {
    let mut in_features = false;
    for line in cargo_toml.lines() {
        let stripped = line.split('#').next().unwrap_or("").trim();
        if stripped.is_empty() {
            continue;
        }
        if stripped.starts_with('[') {
            in_features = stripped == "[features]";
            continue;
        }
        if in_features && let Some((raw_key, _)) = stripped.split_once('=') {
            let key = raw_key.trim().trim_matches('"').trim_matches('\'');
            if key == feature_name {
                return true;
            }
        }
    }
    false
}

fn parse_package_name(cargo_toml: &str) -> Option<String> {
    let mut in_package = false;
    for line in cargo_toml.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            in_package = trimmed == "[package]";
            continue;
        }
        if in_package && trimmed.starts_with("name") {
            let (_, rhs) = trimmed.split_once('=')?;
            let value = rhs.trim().trim_matches('"');
            if !value.is_empty() {
                return Some(value.to_owned());
            }
        }
    }
    None
}

fn run_verus(repo_root: &Path) -> Result<(), String> {
    let packages = discover_verus_packages(repo_root)?;
    if packages.is_empty() {
        println!("verus: no crates with `[package.metadata.verus] verify = true` yet");
        return Ok(());
    }

    let mut envs = Vec::new();
    let program = if let Some(dir) = find_verus_dir(repo_root) {
        let existing_path = env::var("PATH").unwrap_or_default();
        envs.push(("PATH", format!("{}:{existing_path}", dir.display())));
        envs.push(("VERUS_Z3_PATH", dir.join("z3").display().to_string()));
        dir.join("cargo-verus").display().to_string()
    } else {
        "cargo-verus".to_owned()
    };

    for pkg in packages {
        run_verus_for_features(repo_root, &program, &envs, &pkg.name, "verus")?;
        if pkg.has_serde {
            run_verus_for_features(repo_root, &program, &envs, &pkg.name, "verus,serde")?;
        }
    }
    Ok(())
}

fn run_verus_for_features(
    repo_root: &Path,
    program: &str,
    envs: &[(&str, String)],
    pkg: &str,
    features: &str,
) -> Result<(), String> {
    let mut command = Command::new(program);
    command.current_dir(repo_root).args([
        "verify",
        "--features",
        features,
        "--no-default-features",
        "--package",
        pkg,
    ]);
    for (k, v) in envs {
        command.env(k, v);
    }
    let output = command
        .output()
        .map_err(|err| format!("failed to run `{program}` for `{pkg}` ({features}): {err}"))?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    print!("{stdout}");
    eprint!("{stderr}");
    if !output.status.success() {
        return Err(format!("cargo-verus failed for `{pkg}` with `--features {features}`"));
    }
    if stdout.contains("automatically chose triggers")
        || stderr.contains("automatically chose triggers")
    {
        return Err(format!(
            "`{pkg}` emitted Verus auto-chosen trigger notes with `--features {features}`"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        TaskCommand, contains_identifier_word, find_forbidden_rust_pattern, has_manifest_feature,
        parse_package_name,
    };

    #[test]
    fn command_wire_round_trip() {
        for &cmd in TaskCommand::members() {
            assert_eq!(TaskCommand::parse(cmd.as_str()), Ok(cmd));
        }
    }

    #[test]
    fn identifier_word_boundary_matching() {
        assert!(contains_identifier_word("let session_id = 1;", "session_id"));
        assert!(contains_identifier_word("fn run(session: u64)", "session"));
        assert!(!contains_identifier_word("let obsession = 1;", "session"));
    }

    #[test]
    fn parses_package_name_from_manifest() {
        let toml = "[package]\nname = \"symbiote-petri\"\nversion = \"0.0.0\"\n";
        assert_eq!(parse_package_name(toml).as_deref(), Some("symbiote-petri"));
    }

    #[test]
    fn detects_manifest_features_only_in_features_section() {
        let with_serde = "[package]\nname = \"a\"\n[features]\nverus = []\nserde = [\"dep:serde\"]\n[dependencies]\nserde = \"1.0\"\n";
        assert!(has_manifest_feature(with_serde, "serde"));
        assert!(has_manifest_feature(with_serde, "verus"));
        assert!(!has_manifest_feature(with_serde, "schemars"));

        let dep_only = "[package]\nname = \"b\"\n[features]\n# serde = []\nverus = []\n[dependencies]\nserde = \"1.0\"\n";
        assert!(!has_manifest_feature(dep_only, "serde"));
        assert!(has_manifest_feature(dep_only, "verus"));
    }

    #[test]
    fn hygiene_catches_verus_escapes_without_blocking_event_log_admit() {
        assert_eq!(find_forbidden_rust_pattern("proof { admit(); }"), Some("admit("));
        assert_eq!(find_forbidden_rust_pattern("proof { assume(x > 0); }"), Some("assume("));
        assert_eq!(
            find_forbidden_rust_pattern("proof { vstd::pervasive::admit(); }"),
            Some("pervasive::admit(")
        );
        assert_eq!(find_forbidden_rust_pattern("pub fn admit(&mut self) {}"), None);
        assert_eq!(find_forbidden_rust_pattern("let r = log.admit(p, check);"), None);
        assert_eq!(find_forbidden_rust_pattern("EventLog::admit(&mut log, p)"), None);
    }
}
