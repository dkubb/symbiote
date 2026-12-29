use core::str::FromStr as _;
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use proptest::prelude::*;
use symbiote_adapter_cli::{
    CliTimeoutSecs, CommandArgs, ExitCode, ProcessExit, ProgramName, WorkingDir,
};
use symbiote_kernel::ArtifactDigest;
use symbiote_plan::{MaxTaskTries, TaskAttempt, TaskId, TaskTryNumber};

use super::*;

static PROP_GATES_SEQ: AtomicU64 = AtomicU64::new(0);

struct PropGateDir(PathBuf);

impl PropGateDir {
    fn new(tag: &str) -> io::Result<Self> {
        let seq = PROP_GATES_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir()
            .join(format!("symbiote-gates-prop-{tag}-{}-{seq}", std::process::id()));
        fs::create_dir_all(&dir)?;
        Ok(Self(dir))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for PropGateDir {
    fn drop(&mut self) {
        drop(fs::remove_dir_all(&self.0));
    }
}

struct PropFailingGateReader;

impl io::Read for PropFailingGateReader {
    fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
        Err(io::Error::other("simulated gate spec read error"))
    }
}

fn prop_failing_gate_digest(
    _: &[u8],
) -> Result<ArtifactDigest, symbiote_kernel::ArtifactDigestError> {
    ArtifactDigest::try_new("not-valid-hex".to_owned())
}

fn prop_failing_absolute(_: &Path) -> io::Result<PathBuf> {
    Err(io::Error::other("simulated cwd failure"))
}

proptest! {
    #[test]
    fn bounded_excerpt_limit_never_exceeds_len_or_cap(len in 0usize..=100_000, cap in 0usize..=100_000) {
        let out = bounded_excerpt_limit(len, cap);
        prop_assert!(out <= len);
        prop_assert!(out <= cap);
        if len <= cap {
            prop_assert_eq!(out, len);
        } else {
            prop_assert_eq!(out, cap);
        }
    }

    #[test]
    fn format_gate_failure_context_always_respects_max_feedback_bytes(
        stdout in ".*",
        stderr in ".*",
        code in 1u8..=255u8,
        signaled in any::<bool>(),
        with_args in any::<bool>(),
    ) {
        if let (Ok(tid), Ok(attempt), Ok(prog)) = (
            TaskId::try_new("T-PROP".to_owned()),
            TaskAttempt::try_new(
                TaskTryNumber::const_new::<1>(),
                MaxTaskTries::const_new::<3>(),
            ),
            ProgramName::try_new("cargo".to_owned()),
        ) {
            let args_vec = if with_args { vec!["test".to_owned()] } else { Vec::new() };
            if let Ok(args) = CommandArgs::try_new(args_vec) {
                let cmd = GateCommandSpec { fails_before_work: false, program: prog, args, timeout_secs: None };
                let exit = if signaled {
                    ProcessExit::Signaled
                } else {
                    ProcessExit::Exited(ExitCode::new(code))
                };
                let rendered = format_gate_failure_context(
                    &tid,
                    attempt,
                    &cmd,
                    exit,
                    &stdout,
                    &stderr,
                );
                prop_assert!(rendered.len() <= MAX_GATE_FEEDBACK_BYTES);
                prop_assert!(rendered.starts_with("gate_failed task=T-PROP try=1/3"));
                if signaled {
                    prop_assert!(rendered.contains("exit=terminated_by_signal"));
                }
            }
        }
    }

    #[test]
    fn gate_domain_types_formatters_and_truncation_enforce_bounds(
        raw_ver in prop_oneof![
            Just(0u8),
            Just(GateSpecFormatVersion::CURRENT.as_u8()),
            Just(GateSpecFormatVersion::CURRENT.as_u8() + 1),
            0u8..=4u8,
        ],
        long_pad in 1500usize..=2200usize,
        timeout_secs in 1u16..=3_600u16,
        cmd_count in 1usize..=16usize,
    ) {
        // GateSpecFormatVersion: CURRENT, as_u8, FromStr (valid, parse error, range error), serde
        let current = GateSpecFormatVersion::CURRENT.as_u8();
        for candidate in [raw_ver, current, current + 1] {
            let parsed_ver = GateSpecFormatVersion::from_str(&candidate.to_string());
            prop_assert_eq!(parsed_ver.is_ok(), (1..=current).contains(&candidate));
        }
        prop_assert!(GateSpecFormatVersion::from_str("abc").is_err());

        // GateSpecPath & GateCommandLine domain validation
        prop_assert!(GateSpecPath::try_new("  /ext/gates.json  ".to_owned()).is_ok_and(|p| p.as_str() == "/ext/gates.json"));
        prop_assert!(GateSpecPath::try_new("   ".to_owned()).is_err());
        prop_assert!(GateSpecPath::try_new("bad\npath".to_owned()).is_err());
        prop_assert!(GateCommandLine::try_new("  cargo test  ".to_owned()).is_ok_and(|c| c.as_str() == "cargo test"));
        prop_assert!(GateCommandLine::try_new(String::new()).is_err());
        prop_assert!(GateCommandLine::try_new("bad\ncmd".to_owned()).is_err());

        // GateCommandSpec::parse_command_line: bare, with args, invalid ProgramName, invalid CommandArgs
        if let Ok(bare_line) = GateCommandLine::try_new("true".to_owned()) {
            let bare = GateCommandSpec::parse_command_line(&bare_line);
            prop_assert!(bare.is_ok_and(|c| c.display_command() == "true"));
        }
        if let Ok(args_line) = GateCommandLine::try_new("cargo check --all".to_owned()) {
            let parsed = GateCommandSpec::parse_command_line(&args_line);
            prop_assert!(parsed.is_ok_and(|c| c.display_command() == "cargo check --all"));
        }
        if let Ok(huge_prog) = GateCommandLine::try_new("p".repeat(300)) {
            let prog_err = GateCommandSpec::parse_command_line(&huge_prog);
            let is_cmd_err = matches!(prog_err, Err(AppError::InvalidConfig { field: "gate_cmd", .. }));
            prop_assert!(is_cmd_err);
        }
        if let Ok(too_many_args) = GateCommandLine::try_new(format!("cargo {}", vec!["x"; 300].join(" "))) {
            let args_err = GateCommandSpec::parse_command_line(&too_many_args);
            let is_args_err = matches!(args_err, Err(AppError::InvalidConfig { field: "gate_cmd", .. }));
            prop_assert!(is_args_err);
        }

        // format_gate_pass_context, format_gate_timeout_context, and bound_feedback_text > MAX_GATE_FEEDBACK_BYTES
        if let (Ok(tid), Ok(attempt), Ok(prog), Some(timeout_nz)) = (
            TaskId::try_new("T-LONG".to_owned()),
            TaskAttempt::try_new(TaskTryNumber::const_new::<2>(), MaxTaskTries::const_new::<4>()),
            ProgramName::try_new("cargo".to_owned()),
            core::num::NonZeroU16::new(timeout_secs),
        ) && let Ok(timeout) = CliTimeoutSecs::try_new(timeout_nz) {
            let pass_text = format_gate_pass_context(&tid, attempt, cmd_count);
            prop_assert!(pass_text.contains("gate_passed task=T-LONG try=2/4"));

            let long_args: Vec<String> = (0..12).map(|_| "a".repeat(200)).collect();
            if let Ok(args) = CommandArgs::try_new(long_args) {
                let cmd = GateCommandSpec { fails_before_work: false, program: prog, args, timeout_secs: Some(timeout) };
                let big_err = "e".repeat(long_pad);
                let big_out = "o".repeat(long_pad);
                let fail_text = format_gate_failure_context(
                    &tid,
                    attempt,
                    &cmd,
                    ProcessExit::Signaled,
                    &big_out,
                    &big_err,
                );
                prop_assert!(fail_text.len() <= MAX_GATE_FEEDBACK_BYTES);
                prop_assert_eq!(fail_text.len(), MAX_GATE_FEEDBACK_BYTES);

                let timeout_text = format_gate_timeout_context(&tid, attempt, &cmd, timeout);
                prop_assert!(timeout_text.len() <= MAX_GATE_FEEDBACK_BYTES);
                let limit = symbiote::TaskTimeout::from(timeout);
                let expected = format!("exit=timed_out timeout={limit} cmd=");
                prop_assert!(timeout_text.contains(&expected));
            }
        }
    }

    #[test]
    fn persisted_gate_loop_config_validation_enforces_all_bounds(
        default_len in 0usize..=18usize,
        task_len in 0usize..=18usize,
        include_task in any::<bool>(),
    ) {
        if let (Ok(prog), Ok(args), Ok(tid)) = (
            ProgramName::try_new("cargo".to_owned()),
            CommandArgs::try_new(vec!["test".to_owned()]),
            TaskId::try_new("T-1".to_owned()),
        ) {
            let cmd = GateCommandSpec { fails_before_work: false, program: prog, args, timeout_secs: None };
            let default_gates = vec![cmd.clone(); default_len];
            let mut task_gates = BTreeMap::new();
            if include_task {
                drop(task_gates.insert(tid, vec![cmd; task_len]));
            }
            let cfg = PersistedGateLoopConfig {
                max_tries: MaxTaskTries::const_new::<3>(),
                gate_spec_digest: None,
                default_gates,
                task_gates,
            };
            let res = validate_persisted_gate_loop_config(&cfg);
            let expected_ok = default_len <= MAX_GATE_COMMANDS
                && (default_len > 0 || include_task)
                && (!include_task || (1..=MAX_GATE_COMMANDS).contains(&task_len));
            prop_assert_eq!(res.is_ok(), expected_ok);
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(8))]

    #[test]
    fn resolved_gate_policy_enforces_immutability_manifest_schema_and_io_contracts(
        slug in "[a-z0-9]{2,8}",
        max_tries_raw in 1u8..=4u8,
    ) {
        if let (Ok(root), Some(max_tries_nz), Ok(t1), Ok(t2)) = (
            PropGateDir::new(&slug),
            core::num::NonZeroU8::new(max_tries_raw),
            TaskId::try_new("T-A".to_owned()),
            TaskId::try_new("T-B".to_owned()),
        ) && let Ok(max_tries) = MaxTaskTries::try_new(max_tries_nz) {
            let work_dir = root.path().join("work");
            let ext_dir = root.path().join("ext");
            let missing_protected = root.path().join("not-yet-created");
            prop_assert!(fs::create_dir_all(&work_dir).is_ok());
            prop_assert!(fs::create_dir_all(&ext_dir).is_ok());
            let canon_work = fs::canonicalize(&work_dir).unwrap_or_else(|_| work_dir.clone());
            let canon_ext = fs::canonicalize(&ext_dir).unwrap_or_else(|_| ext_dir.clone());

            // Create a symlink pointing to work_dir to test symlink-canonicalization protection!
            #[cfg(unix)]
            let work_link = ext_dir.join("link_to_work");
            #[cfg(unix)]
            {
                drop(std::os::unix::fs::symlink(&canon_work, &work_link));
            }

            if let (Ok(wd_raw), Ok(wd_canon), Ok(wd_missing)) = (
                WorkingDir::try_new(work_dir.to_string_lossy().into_owned()),
                WorkingDir::try_new(canon_work.to_string_lossy().into_owned()),
                WorkingDir::try_new(missing_protected.to_string_lossy().into_owned()),
            ) {
                let protected = vec![wd_raw, wd_canon, wd_missing];
                let task_ids = vec![t1.clone(), t2.clone()];

                // Helper error paths
                prop_assert!(read_gate_spec_bytes(&mut PropFailingGateReader, Path::new("/ext/g.json")).is_err());
                prop_assert!(digest_gate_spec_with(b"abc", Path::new("/ext/g.json"), prop_failing_gate_digest).is_err());
                prop_assert_eq!(
                    lexical_absolute_with(Path::new("rel/dir"), prop_failing_absolute),
                    PathBuf::from("rel/dir")
                );

                // GateSpecSource::Commands bounds (0 and 17)
                let empty_cfg = GateCliConfig { source: GateSpecSource::Commands(Vec::new()), max_tries };
                prop_assert!(ResolvedGatePolicy::resolve(&empty_cfg, &task_ids, &protected).is_err());
                if let Ok(ok_line) = GateCommandLine::try_new("cargo check".to_owned()) {
                    let over_cfg = GateCliConfig {
                        source: GateSpecSource::Commands(vec![ok_line.clone(); MAX_GATE_COMMANDS + 1]),
                        max_tries,
                    };
                    prop_assert!(ResolvedGatePolicy::resolve(&over_cfg, &task_ids, &protected).is_err());
                    // Valid bare command + absolute external command + absolute external arg
                    let ext_bin = canon_ext.join("run.sh");
                    let ext_arg = canon_ext.join("cfg.toml");
                    prop_assert!(fs::write(&ext_bin, "#!/bin/sh\n").is_ok());
                    prop_assert!(fs::write(&ext_arg, "k=1\n").is_ok());
                    if let Ok(abs_line) = GateCommandLine::try_new(format!(
                        "{} --cfg={}",
                        ext_bin.display(),
                        ext_arg.display()
                    )) {
                        let valid_cfg = GateCliConfig {
                            source: GateSpecSource::Commands(vec![ok_line, abs_line]),
                            max_tries,
                        };
                        let resolved = ResolvedGatePolicy::resolve(&valid_cfg, &task_ids, &protected);
                        prop_assert!(resolved.is_ok());
                        if let Ok(policy) = resolved {
                            prop_assert_eq!(policy.persisted().max_tries, max_tries);
                            prop_assert_eq!(policy.commands_for_task(&t1).len(), 2);
                        }
                    }
                }

                // Invalid command parse inside GateSpecSource::Commands
                if let Ok(bad_parse) = GateCommandLine::try_new("p".repeat(300)) {
                    let bad_parse_cfg = GateCliConfig { source: GateSpecSource::Commands(vec![bad_parse]), max_tries };
                    prop_assert!(ResolvedGatePolicy::resolve(&bad_parse_cfg, &task_ids, &protected).is_err());
                }

                // Authority rejections on executable and arguments
                let mut rejected_cmd_strs = vec![
                    "./script.sh".to_owned(),
                    "sub/script.sh".to_owned(),
                    "sub\\script.sh".to_owned(),
                    format!("{}/../bin/sh", canon_ext.display()),
                    format!("{}/evil.sh", canon_work.display()),
                    "cargo .".to_owned(),
                    "cargo ..".to_owned(),
                    "cargo ./foo".to_owned(),
                    "cargo ../foo".to_owned(),
                    "cargo .\\foo".to_owned(),
                    "cargo ..\\foo".to_owned(),
                    "cargo ~/foo".to_owned(),
                    "cargo ~".to_owned(),
                    "cargo --path=./foo".to_owned(),
                    format!("cargo {}/secret.rs", canon_work.display()),
                    format!("cargo --out={}/secret.rs", canon_work.display()),
                ];
                #[cfg(unix)]
                {
                    let work_file = canon_work.join("inside.sh");
                    prop_assert!(fs::write(&work_file, "x").is_ok());
                    rejected_cmd_strs.push(format!("{}/inside.sh", work_link.display()));
                }
                for bad_str in rejected_cmd_strs {
                    if let Ok(line) = GateCommandLine::try_new(bad_str) {
                        let rej_cfg = GateCliConfig { source: GateSpecSource::Commands(vec![line]), max_tries };
                        prop_assert!(ResolvedGatePolicy::resolve(&rej_cfg, &task_ids, &protected).is_err());
                    }
                }

                // ManifestFile error paths:
                // 1) inside protected dir, 2) .. traversal, 3) missing, 4) directory (NonRegular), 5) dangling symlink
                let mut bad_manifest_paths = vec![
                    canon_work.join("gates.json"),
                    canon_ext.join("../gates.json"),
                    canon_ext.join("missing.json"),
                    canon_ext.clone(),
                ];
                #[cfg(unix)]
                {
                    let dangling = canon_ext.join("dangling.json");
                    drop(std::os::unix::fs::symlink(canon_ext.join("nope.json"), &dangling));
                    bad_manifest_paths.push(dangling);
                }
                for p in bad_manifest_paths {
                    if let Ok(sp) = GateSpecPath::try_new(p.to_string_lossy().into_owned()) {
                        let man_cfg = GateCliConfig { source: GateSpecSource::ManifestFile(sp), max_tries };
                        prop_assert!(ResolvedGatePolicy::resolve(&man_cfg, &task_ids, &protected).is_err());
                    }
                }

                // ManifestFile content errors: oversized, invalid JSON, >16 default gates, bad default gate cmd,
                // empty task_gates entry, >16 task_gates entry, bad task_gates cmd, uncovered compiled task
                let manifest_path = canon_ext.join("gates.json");
                if let Ok(sp) = GateSpecPath::try_new(manifest_path.to_string_lossy().into_owned()) {
                    let man_cfg = GateCliConfig { source: GateSpecSource::ManifestFile(sp.clone()), max_tries };
                    let too_big = vec![b' '; MAX_GATE_SPEC_BYTES + 1];
                    prop_assert!(fs::write(&manifest_path, too_big).is_ok());
                    prop_assert!(ResolvedGatePolicy::resolve(&man_cfg, &task_ids, &protected).is_err());

                    let cmd_ok = "{\"program\":\"cargo\",\"args\":[\"check\"]}";
                    let cmd_bad = "{\"program\":\"./evil.sh\",\"args\":[]}";
                    let seventeen_cmds = vec![cmd_ok; MAX_GATE_COMMANDS + 1].join(",");
                    let invalid_manifests = vec![
                        "{not-json".to_owned(),
                        format!("{{\"format_version\":1,\"gates\":[{seventeen_cmds}]}}"),
                        format!("{{\"format_version\":1,\"gates\":[{cmd_bad}]}}"),
                        "{\"format_version\":1,\"gates\":[],\"task_gates\":{\"T-A\":[]}}".to_owned(),
                        format!("{{\"format_version\":1,\"gates\":[],\"task_gates\":{{\"T-A\":[{seventeen_cmds}]}}}}"),
                        format!("{{\"format_version\":1,\"gates\":[],\"task_gates\":{{\"T-A\":[{cmd_bad}]}}}}"),
                        format!("{{\"format_version\":1,\"gates\":[],\"task_gates\":{{\"T-A\":[{cmd_ok}]}}}}"),
                    ];
                    for body in invalid_manifests {
                        prop_assert!(fs::write(&manifest_path, body).is_ok());
                        prop_assert!(ResolvedGatePolicy::resolve(&man_cfg, &task_ids, &protected).is_err());
                    }

                    // Valid manifest with both default gates and task_gates override!
                    let valid_body = format!(
                        "{{\"format_version\":1,\"gates\":[{cmd_ok}],\"task_gates\":{{\"T-A\":[{cmd_ok},{cmd_ok}]}}}}"
                    );
                    prop_assert!(fs::write(&manifest_path, valid_body).is_ok());
                    let ok_manifest = ResolvedGatePolicy::resolve(&man_cfg, &task_ids, &protected);
                    prop_assert!(ok_manifest.is_ok());
                    if let Ok(policy) = ok_manifest {
                        prop_assert!(policy.persisted().gate_spec_digest.is_some());
                        prop_assert_eq!(policy.commands_for_task(&t1).len(), 2);
                        prop_assert_eq!(policy.commands_for_task(&t2).len(), 1);
                    }

                    // resolve_manifest_file_with failing digester path + symlinked protected dir canonicalization
                    #[cfg(unix)]
                    {
                        let prot_alias = canon_ext.join("protected-alias");
                        drop(fs::remove_file(&prot_alias));
                        if std::os::unix::fs::symlink(&canon_work, &prot_alias).is_ok()
                            && let Ok(alias_wd) =
                                WorkingDir::try_new(prot_alias.to_string_lossy().into_owned())
                        {
                            let alias_paths = canonical_protected_paths(&[alias_wd]);
                            prop_assert_eq!(alias_paths.len(), 2);
                            prop_assert!(alias_paths.contains(&canon_work));
                        }
                    }
                    let prot_paths = canonical_protected_paths(&protected);
                    prop_assert!(
                        resolve_manifest_file_with(
                            &sp,
                            max_tries,
                            &task_ids,
                            &prot_paths,
                            prop_failing_gate_digest,
                        )
                        .is_err()
                    );
                }
            }
        }
    }
}
