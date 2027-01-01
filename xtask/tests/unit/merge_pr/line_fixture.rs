use std::collections::{BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Value, json};

use crate::merge_line::BuildState;
use crate::merge_pr::test_runner::TestRunner;
use crate::merge_pr::{
    CommandOutput, CommandRunner, LINE_HEAD_FORMAT, LineCommit, summarize_line_build,
};

pub(crate) const REPO: &str = "dkubb/symbiote";
pub(crate) const REMOTE: &str = "https://github.com/dkubb/symbiote.git";
pub(crate) const RULES: &str = r#"[{"type":"required_status_checks","parameters":{"required_status_checks":[{"context":" CI Gate "}]}}]"#;
pub(crate) const GREEN: &str = r#"{"total_count":1,"check_runs":[{"id":1,"name":"CI Gate","status":"completed","conclusion":"success"}]}"#;
pub(crate) const NO_STATUS: &str = r#"{"total_count":0,"statuses":[]}"#;
pub(crate) const OBJECTS: &str = "/tmp/fake-git/objects";

struct Command {
    program: String,
    args: Vec<String>,
    result: CommandOutput,
}

#[derive(Default)]
pub(crate) struct LineScript {
    commands: VecDeque<Command>,
    pub(crate) scratch: Option<PathBuf>,
}

pub(crate) fn output(status_code: i32, stdout: &str) -> CommandOutput {
    CommandOutput {
        status_code: Some(status_code),
        stdout: stdout.to_owned(),
        stderr: String::new(),
    }
}

pub(crate) fn pull(number: u32, head: &str, draft: bool) -> Value {
    json!({
        "number": number, "state": "open", "draft": draft,
        "head": {"ref": format!("feature-{number}"), "sha": head, "repo": {"full_name": REPO}},
        "base": {"ref": "main", "sha": head, "repo": {"full_name": REPO}}
    })
}

impl LineScript {
    pub(crate) fn add(&mut self, program: &str, args: &[&str], result: CommandOutput) {
        self.commands.push_back(Command {
            program: program.to_owned(),
            args: args.iter().map(|arg| (*arg).to_owned()).collect(),
            result,
        });
    }

    pub(crate) fn new() -> Self {
        let mut script = Self::default();
        script.shallow("false");
        script.add("git", &["remote", "get-url", "--all", "origin"], output(0, REMOTE));
        script
    }

    pub(crate) fn shallow(&mut self, state: &str) {
        self.add("git", &["rev-parse", "--is-shallow-repository"], output(0, state));
    }

    pub(crate) fn gh(&mut self, endpoint: &str, page: bool, result: CommandOutput) {
        let mut args = vec!["api"];
        if page {
            args.push("--paginate");
        }
        args.extend(["--hostname", "github.com", endpoint]);
        self.add("gh", &args, result);
    }

    pub(crate) fn base(&mut self, sha: &str) {
        self.gh(
            "repos/dkubb/symbiote/branches/main",
            false,
            output(
                0,
                &json!({
                    "commit": {"sha": sha}
                })
                .to_string(),
            ),
        );
    }

    pub(crate) fn scan(&mut self, base: &str, pulls: &[Value], rules: &str) {
        self.base(base);
        self.gh(
            "repos/dkubb/symbiote/pulls?state=open&base=main&per_page=100",
            true,
            output(0, &json!(pulls).to_string()),
        );
        self.gh("repos/dkubb/symbiote/rules/branches/main?per_page=100", true, output(0, rules));
    }

    pub(crate) fn fetch(&mut self, shas: &[&str], status: i32) {
        let mut args = vec![
            "fetch",
            "--no-tags",
            "--no-prune",
            "--no-prune-tags",
            "--no-auto-maintenance",
            "--no-recurse-submodules",
            "--no-write-fetch-head",
            "--no-write-commit-graph",
            "--refmap=",
            "__symbiote_verified",
        ];
        let mut unique = shas.to_vec();
        unique.sort_unstable();
        unique.dedup();
        args.extend(unique);
        self.add("git", &args, output(status, if status == 0 { "" } else { "head unavailable" }));
    }

    pub(crate) fn head(&mut self, head: &str, metadata: &str) {
        self.add(
            "git",
            &["--no-replace-objects", "show", "-s", "--no-show-signature", LINE_HEAD_FORMAT, head],
            output(0, metadata),
        );
    }

    pub(crate) fn inspect(&mut self, base: &str, head: &str, metadata: &str) {
        self.contains(base, head, 1);
        self.head(head, metadata);
    }

    pub(crate) fn contains(&mut self, base: &str, feature: &str, status: i32) {
        self.add(
            "git",
            &["--no-replace-objects", "merge-base", "--is-ancestor", feature, base],
            output(status, ""),
        );
    }

    pub(crate) fn checks(&mut self, sha: &str, runs: &str, statuses: &str) {
        self.gh(
            &format!("repos/{REPO}/commits/{sha}/check-runs?per_page=100"),
            true,
            output(0, runs),
        );
        self.gh(
            &format!("repos/{REPO}/commits/{sha}/status?per_page=100"),
            true,
            output(0, statuses),
        );
    }

    pub(crate) fn objects(&mut self, path: &str) {
        self.add(
            "git",
            &["rev-parse", "--path-format=absolute", "--git-path", "objects"],
            output(0, path),
        );
    }

    pub(crate) fn common_history(&mut self, target: &str, feature: &str, code: i32) {
        self.add("git", &["--no-replace-objects", "merge-base", target, feature], output(code, ""));
    }

    pub(crate) fn tree(&mut self, target: &str, feature: &str, result: CommandOutput) {
        self.common_history(target, feature, 0);
        self.add(
            "git",
            &[
                "--no-replace-objects",
                "merge-tree",
                "--write-tree",
                "--name-only",
                "-z",
                target,
                feature,
            ],
            result,
        );
    }

    pub(crate) fn commit(
        &mut self,
        target: &str,
        feature: &str,
        tree: &str,
        result: CommandOutput,
    ) {
        self.add(
            "git",
            &[
                "commit-tree",
                tree,
                "-p",
                target,
                "-p",
                feature,
                "-m",
                "Test merge for merge-pr --show-line",
            ],
            result,
        );
    }

    pub(crate) fn finished(&self) -> bool {
        self.commands.is_empty() && self.scratch.as_ref().is_none_or(|path| !path.exists())
    }
}

impl CommandRunner for LineScript {
    fn run(&mut self, program: &str, args: &[&str], _cwd: &Path) -> Result<CommandOutput, String> {
        let actual: Vec<_> =
            args.iter()
                .map(|arg| {
                    if arg.starts_with("__symbiote_verified_") {
                        "__symbiote_verified"
                    } else {
                        arg
                    }
                })
                .collect();
        let next =
            self.commands.pop_front().ok_or_else(|| format!("unexpected {program} {args:?}"))?;
        assert_eq!(
            (program, actual),
            (next.program.as_str(), next.args.iter().map(String::as_str).collect())
        );
        if next.result.status_code.is_none() {
            return Err(format!("could not start {program}"));
        }
        Ok(next.result)
    }

    fn run_with_timeout(
        &mut self,
        program: &str,
        args: &[&str],
        cwd: &Path,
        _timeout: Duration,
    ) -> Result<CommandOutput, String> {
        self.run(program, args, cwd)
    }

    fn run_with_env(
        &mut self,
        program: &str,
        args: &[&str],
        cwd: &Path,
        envs: &[(&str, &str)],
    ) -> Result<CommandOutput, String> {
        if args.contains(&"merge-tree")
            || args.contains(&"commit-tree")
            || args.get(1) == Some(&"merge-base")
        {
            let dir = envs
                .iter()
                .find(|(key, _)| *key == "GIT_OBJECT_DIRECTORY")
                .map(|(_, path)| Path::new(path))
                .ok_or("missing scratch object directory")?;
            if let Some(previous) = &self.scratch {
                assert_eq!(previous, dir);
            }
            assert!(dir.is_dir());
            let alternates = std::fs::read_to_string(dir.join("info/alternates"))
                .map_err(|err| err.to_string())?;
            assert_eq!(alternates.trim(), OBJECTS);
            self.scratch = Some(dir.to_owned());
        }
        self.run(program, args, cwd)
    }
}

/// Faults in the scan and the two Git commands that use the scratch store.
pub(crate) const FAULTS: [(&str, usize, &str); 28] = [
    ("shallow lookup", 0, ""),
    ("shallow repository", 0, "true"),
    ("unexpected shallow state", 0, "unknown"),
    ("remote lookup", 1, ""),
    ("empty remote", 1, " "),
    ("foreign host", 1, "https://example.org/repo.git"),
    ("base lookup", 2, ""),
    ("bad branch JSON", 2, "["),
    ("pull listing", 3, ""),
    ("bad pull JSON", 3, "["),
    ("base repository", 3, "foreign-base"),
    ("branch rules", 4, ""),
    ("bad head SHA", 3, "bad-sha"),
    ("ancestry lookup", 6, ""),
    ("head lookup", 7, ""),
    ("bad parent SHA", 7, "bad-parent\0Merge\0\0"),
    ("zero PR number", 3, "zero-number"),
    ("feature ancestry lookup", 8, ""),
    ("feature checks", 9, ""),
    ("bad feature runs JSON", 9, "bad-runs"),
    ("bad feature status JSON", 10, "["),
    ("merge checks", 11, ""),
    ("base refresh", 13, ""),
    ("object lookup", 14, ""),
    ("common history lookup", 15, ""),
    ("common history transport", 15, "transport"),
    ("trial merge transport", 16, "transport"),
    ("trial commit transport", 17, "transport"),
];

pub(crate) fn broken_scan(fault: usize, number: u32) -> LineScript {
    let base = format!("{:040x}", 1000u32);
    let head = format!("{:040x}", 1001u32);
    let feature = format!("{:040x}", 1002u32);
    let mut script = LineScript::new();
    script.scan(&base, &[pull(number, &head, false)], RULES);
    script.fetch(&[&base, &head], 0);
    script.inspect(
        &base,
        &head,
        &format!("{feature} {feature}\0Merge feature-{number} onto main\x001\0T-APP"),
    );
    script.contains(&base, &feature, 1);
    script.checks(&feature, GREEN, NO_STATUS);
    script.checks(&head, GREEN, NO_STATUS);
    script.base(&base);
    script.objects(OBJECTS);
    script.tree(&base, &feature, output(0, &format!("{feature}\0")));
    script.commit(&base, &feature, &feature, output(0, &head));
    let (_, at, payload) = FAULTS[fault];
    let used_commands =
        if matches!(payload, "bad-sha" | "zero-number" | "bad-runs") { at + 2 } else { at + 1 };
    script.commands.truncate(used_commands);
    let response = match payload {
        "bad-sha" => output(0, &json!([pull(number, "bad", false)]).to_string()),
        "bad-runs" => output(0, "["),
        "foreign-base" => {
            let mut row = pull(number, &head, false);
            row["base"]["repo"]["full_name"] = json!("foreign/repo");
            output(0, &json!([row]).to_string())
        }
        "zero-number" => {
            script.commands[at].result = output(0, &json!([pull(0, &head, false)]).to_string());
            script.fetch(&[&base, &head], 0);
            script.inspect(&base, &head, "\0Feature\0\0");
            return script;
        }
        "" => output(127, "unavailable"),
        "transport" => {
            CommandOutput { status_code: None, stdout: String::new(), stderr: String::new() }
        }
        other => output(0, other),
    };
    script.commands[at].result = response;
    script
}

#[cfg(unix)]
pub(crate) const SCRATCH_ERRORS: [&str; 6] = [
    "failed to read 16 random bytes",
    "create merge-tree scratch directory",
    "merge-tree scratch directory must be UTF-8",
    "os error",
    "os error",
    "remove merge-tree scratch directory",
];

#[cfg(unix)]
pub(crate) fn scratch_error(fault: usize, number: u32) -> Result<String, String> {
    use std::ffi::OsStr;
    use std::fs;
    use std::os::unix::ffi::OsStrExt as _;

    use crate::domain::PullRequestNumber;
    use crate::merge_line::{BuildState, LineObservation, LinePull};
    use crate::merge_pr::{
        create_line_scratch, finish_line_trial, init_line_scratch, parse_fetched_sha,
        trial_line_steps,
    };

    let entropy = Path::new("/dev/urandom");
    let root = create_line_scratch(&std::env::temp_dir(), entropy)?;
    let root = Path::new(&root);
    let result = (|| {
        if fault == 5 {
            return finish_line_trial(&root.join("missing"), Ok(Vec::new()));
        }
        let base = parse_fetched_sha(&format!("{:040x}", 1000u32), "fixture base")?;
        let feature = parse_fetched_sha(&format!("{number:040x}"), "fixture feature")?;
        let number = PullRequestNumber::from_u32(number).ok_or("invalid PR number")?;
        let observation = LineObservation {
            base,
            pulls: vec![LinePull {
                number,
                feature_head: feature,
                ready: true,
                feature_build: BuildState::Passed,
                queued: None,
            }],
        };
        let mut script = LineScript::default();
        if fault >= 3 {
            script.objects(OBJECTS);
        }
        let mut script = TestRunner(&mut script);
        let cwd = Path::new(".");
        match fault {
            0 => trial_line_steps(&mut script, cwd, &observation, root, Path::new("/dev/null")),
            1 => trial_line_steps(&mut script, cwd, &observation, &root.join("missing"), entropy),
            2 => trial_line_steps(
                &mut script,
                cwd,
                &observation,
                &root.join(OsStr::from_bytes(b"bad-\xff")),
                entropy,
            ),
            3 => {
                fs::write(root.join("info"), "").map_err(|err| err.to_string())?;
                init_line_scratch(&mut script, cwd, root).map(|()| Vec::new())
            }
            _ => {
                fs::create_dir_all(root.join("info/alternates")).map_err(|err| err.to_string())?;
                init_line_scratch(&mut script, cwd, root).map(|()| Vec::new())
            }
        }
    })();
    fs::remove_dir_all(root).map_err(|err| err.to_string())?;
    result.err().ok_or_else(|| "expected a scratch filesystem error".to_owned())
}

/// What the line shows for an optional check run with this status and conclusion.
pub(super) const RUN_STATES: [(&str, &str, BuildState); 16] = [
    ("queued", "", BuildState::Running),
    ("in_progress", "", BuildState::Running),
    ("requested", "", BuildState::Running),
    ("waiting", "", BuildState::Running),
    ("pending", "", BuildState::Running),
    ("future", "", BuildState::Missing),
    ("completed", "success", BuildState::Passed),
    ("completed", "failure", BuildState::Failed),
    ("completed", "timed_out", BuildState::Failed),
    ("completed", "action_required", BuildState::Failed),
    ("completed", "startup_failure", BuildState::Failed),
    ("completed", "stale", BuildState::Failed),
    ("completed", "neutral", BuildState::Failed),
    ("completed", "cancelled", BuildState::Cancelled),
    ("completed", "skipped", BuildState::Cancelled),
    ("completed", "future", BuildState::Missing),
];

/// Summarize a passed required check next to one optional run.
pub(super) fn optional_run_state(
    status: &str,
    conclusion: &str,
    kind: LineCommit,
) -> Result<BuildState, String> {
    let runs: Vec<_> = serde_json::from_value(json!([
        {"id":1,"name":"CI Gate","status":"completed","conclusion":"success"},
        {"id":2,"name":"optional","status":status,"conclusion":conclusion},
    ]))
    .map_err(|err| err.to_string())?;
    Ok(summarize_line_build(&BTreeSet::from(["CI Gate".to_owned()]), &runs, &[], kind))
}
