//! Isolated process-CWD regression tests for `run-plan` canonical base directory
//! pinning on `--resume` and unrouted splice containment under `WorkspaceWrite`.

#![forbid(unsafe_code)]

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{Value, json};
use symbiote::{
    AppError, CliCommand, CliExecutionMode, HaltKind, MaxTicks, PlanExecutionOutput, ResumeMode,
    RunPlanOptions, StatusDisposition, execute_plan_with_spawner, inspect_session_status,
    parse_cli_args,
};
use symbiote_adapter_cli::{
    CommandSpec, ProcessError, ProcessExit, ProcessOutput, ProcessSpawner, SpawnedProcess,
};
use symbiote_kernel::{CapabilityId, JobPhase};
use symbiote_petri::{
    GuardTag, InputPort, PetriNet, PlaceId, Transition, TransitionId, WorkflowNet,
};

static CWD_LOCK: Mutex<()> = Mutex::new(());
static DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

struct OwnedTempDir {
    path: PathBuf,
}

impl OwnedTempDir {
    fn new(label: &str) -> io::Result<Self> {
        let base = std::env::temp_dir();
        let pid = std::process::id();
        for _ in 0..64 {
            let seq = DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = base.join(format!("symbiote-resume-base-{label}-{pid}-{seq}"));
            match fs::create_dir(&path) {
                Ok(()) => return Ok(Self { path }),
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                Err(err) => return Err(err),
            }
        }
        Err(io::Error::new(io::ErrorKind::AlreadyExists, "failed to allocate exclusive temp dir"))
    }
}

impl Drop for OwnedTempDir {
    fn drop(&mut self) {
        drop(fs::remove_dir_all(&self.path));
    }
}

struct RestoreCwd(PathBuf);

impl Drop for RestoreCwd {
    fn drop(&mut self) {
        drop(std::env::set_current_dir(&self.0));
    }
}

struct ReadyHandle(Option<ProcessOutput>);

impl SpawnedProcess for ReadyHandle {
    fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
        Ok(self.0.take())
    }

    fn kill(&mut self) -> Result<(), ProcessError> {
        Ok(())
    }
}

fn success_handle(expansion: &Value) -> ReadyHandle {
    ReadyHandle(Some(ProcessOutput::new(
        ProcessExit::SUCCESS,
        json!({
            "status": "SUCCESS",
            "structured_output": {
                "outcome": 1,
                "context_delta": ["ok"],
                "expansion": expansion,
            }
        })
        .to_string(),
        String::new(),
    )))
}

struct RecordingSpawner<'a> {
    recorded_dirs: &'a mut Vec<Option<PathBuf>>,
    expansion_on_first: Option<Value>,
}

impl ProcessSpawner for RecordingSpawner<'_> {
    type Handle = ReadyHandle;

    fn spawn(&mut self, spec: &CommandSpec) -> Result<Self::Handle, ProcessError> {
        let dir = spec.working_dir.as_ref().map(|d| Path::new(d.as_str()).to_path_buf());
        self.recorded_dirs.push(dir);
        let expansion = self.expansion_on_first.take().unwrap_or(Value::Null);
        Ok(success_handle(&expansion))
    }
}

fn single_child_splice() -> Option<WorkflowNet<CapabilityId, GuardTag>> {
    let a = PlaceId::const_new::<1>();
    let b = PlaceId::const_new::<2>();
    let child_tr = Transition::try_atomic(
        TransitionId::const_new::<1>(),
        vec![InputPort::dependency(a, None)],
        vec![b],
        CapabilityId::const_new::<45>(),
    )
    .ok()?;
    let child_wf =
        WorkflowNet::try_new(PetriNet::try_new(vec![a, b], vec![child_tr]).ok()?, a, b, Vec::new())
            .ok()?;
    let comp = Transition::try_composite(
        TransitionId::const_new::<1>(),
        vec![InputPort::dependency(a, None)],
        vec![b],
        child_wf,
    )
    .ok()?;
    WorkflowNet::try_new(PetriNet::try_new(vec![a, b], vec![comp]).ok()?, a, b, Vec::new()).ok()
}

fn parse_run_plan_opts(args: &[&str]) -> Option<RunPlanOptions> {
    match parse_cli_args(args).ok()? {
        CliCommand::RunPlan(opts) => Some(opts),
        _ => None,
    }
}

fn legacy_relative_bindings(persisted: &Value) -> Option<Vec<u8>> {
    let mut legacy_val = persisted.clone();
    if let Some(obj) = legacy_val.as_object_mut() {
        drop(obj.remove("base_dir"));
        if let Some(arr) = obj.get_mut("bindings").and_then(Value::as_array_mut) {
            for entry in arr {
                if let Some(entry_obj) = entry.as_object_mut() {
                    drop(entry_obj.insert("working_dir".to_owned(), Value::String(".".to_owned())));
                }
            }
        }
    }
    serde_json::to_vec(&legacy_val).ok()
}

#[test]
fn resuming_relative_plan_from_different_directory_fails_closed_while_same_dir_succeeds() {
    let _guard = CWD_LOCK.lock().ok();
    let checked = (|| -> Option<()> {
        let _restore = RestoreCwd(std::env::current_dir().ok()?);
        let root = OwnedTempDir::new("rel-resume").ok()?;
        let (dir_a, dir_b, state_dir) =
            (root.path.join("dir-a"), root.path.join("dir-b"), root.path.join("state"));
        fs::create_dir(&dir_a).ok()?;
        fs::create_dir(&dir_b).ok()?;

        let plan_yaml = "tasks:\n- id: T-A\n  title: Alpha\n  status: pending\n- id: T-B\n  title: Bravo\n  status: pending\n  depends_on:\n  - T-A\n";
        fs::write(dir_a.join("plan.yaml"), plan_yaml).ok()?;
        fs::write(dir_b.join("plan.yaml"), plan_yaml).ok()?;
        let canon_a = fs::canonicalize(&dir_a).ok()?;

        std::env::set_current_dir(&dir_a).ok()?;
        let mut opts = parse_run_plan_opts(&[
            "run-plan",
            "plan.yaml",
            "--state-dir",
            state_dir.to_str()?,
            "--capacity",
            "1",
            "--max-ticks",
            "5",
        ])?;
        let mut dirs = Vec::new();
        let first = execute_plan_with_spawner(
            &opts,
            RecordingSpawner { recorded_dirs: &mut dirs, expansion_on_first: None },
            |_| {},
            |_| {},
        );
        assert_eq!(
            first,
            Err(AppError::TickBudgetExceeded {
                limit: MaxTicks::const_new::<5>(),
                resumability: symbiote::BudgetStopResumability::Resumable,
            })
        );
        assert_eq!(dirs, vec![Some(canon_a.clone())]);

        let bindings_path = state_dir.join("plan_bindings.json");
        let saved_bindings = fs::read(&bindings_path).ok()?;
        let persisted: Value = serde_json::from_slice(&saved_bindings).ok()?;
        assert_eq!(persisted["base_dir"], canon_a.to_str()?);
        assert_eq!(persisted["bindings"][0]["working_dir"], canon_a.to_str()?);
        assert_eq!(persisted["bindings"][1]["working_dir"], canon_a.to_str()?);

        let before = inspect_session_status(opts.state_dir.as_ref()?).ok()?;
        assert_eq!(before.jobs[0].phase, JobPhase::Succeeded);
        assert_eq!(before.jobs[1].phase, JobPhase::Created);

        // Switching CWD to dir-b and resuming relative `plan.yaml` fails closed with zero dispatches.
        std::env::set_current_dir(&dir_b).ok()?;
        opts.resume = ResumeMode::Resume;
        opts.max_ticks = MaxTicks::const_new::<32>();
        let wrong_dir_res = execute_plan_with_spawner(
            &opts,
            RecordingSpawner { recorded_dirs: &mut dirs, expansion_on_first: None },
            |_| {},
            |_| {},
        );
        assert!(matches!(
            wrong_dir_res,
            Err(AppError::InvalidConfig { field: "plan_path", ref detail })
                if detail.contains("plan_bindings.json")
        ));
        assert_eq!(dirs.len(), 1);

        // Legacy relative `.` state without base_dir also fails closed.
        fs::write(&bindings_path, legacy_relative_bindings(&persisted)?).ok()?;
        let legacy_res = execute_plan_with_spawner(
            &opts,
            RecordingSpawner { recorded_dirs: &mut dirs, expansion_on_first: None },
            |_| {},
            |_| {},
        );
        assert!(matches!(
            legacy_res,
            Err(AppError::InvalidConfig { field: "plan_path", ref detail })
                if detail.contains("plan_bindings.json")
        ));
        assert_eq!(dirs.len(), 1);
        fs::write(&bindings_path, saved_bindings).ok()?;

        // Resuming with explicit path back to dir-a/plan.yaml completes cleanly.
        let abs_a_opts = RunPlanOptions {
            plan_path: dir_a.join("plan.yaml").to_str()?.parse().ok()?,
            ..opts.clone()
        };
        let resumed = execute_plan_with_spawner(
            &abs_a_opts,
            RecordingSpawner { recorded_dirs: &mut dirs, expansion_on_first: None },
            |_| {},
            |_| {},
        );
        assert!(matches!(resumed, Ok(PlanExecutionOutput::Executed(_))));
        assert_eq!(dirs, vec![Some(canon_a.clone()), Some(canon_a)]);
        let after = inspect_session_status(opts.state_dir.as_ref()?).ok()?;
        assert_eq!(after.disposition, StatusDisposition::Completed);
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn unmatched_spliced_child_pins_base_in_read_only_and_fails_closed_in_workspace_write() {
    let _guard = CWD_LOCK.lock().ok();
    let checked = (|| -> Option<()> {
        let original_cwd = std::env::current_dir().ok()?;
        let _restore = RestoreCwd(original_cwd);

        let root = OwnedTempDir::new("splice-isolation").ok()?;
        let plan_dir = root.path.join("repo");
        let wt_a = plan_dir.join("wt-a");
        let wt_b = plan_dir.join("wt-b");
        fs::create_dir_all(&wt_a).ok()?;
        fs::create_dir_all(&wt_b).ok()?;

        let plan_yaml = "\
tasks:
- id: T-A
  title: Task A
  status: pending
  git_worktree_path: wt-a
- id: T-B
  title: Task B
  status: pending
  git_worktree_path: wt-b
  depends_on:
  - T-A
";
        let plan_file = plan_dir.join("plan.yaml");
        fs::write(&plan_file, plan_yaml).ok()?;

        let canon_plan_dir = fs::canonicalize(&plan_dir).ok()?;
        let canon_wt_a = fs::canonicalize(&wt_a).ok()?;
        let canon_wt_b = fs::canonicalize(&wt_b).ok()?;
        let splice_json = json!({ "InlineWorkflow": single_child_splice()? });

        // Launch from Task B's worktree directory!
        std::env::set_current_dir(&wt_b).ok()?;

        // 1. Under ReadOnly, Task A's unmatched spliced child uses canonical plan_dir, NEVER wt_b (process CWD).
        let ro_opts = parse_run_plan_opts(&[
            "run-plan",
            "../plan.yaml",
            "--worker-mode",
            "read-only",
            "--capacity",
            "1",
        ])?;
        let mut ro_dirs = Vec::new();
        let ro_res = execute_plan_with_spawner(
            &ro_opts,
            RecordingSpawner {
                recorded_dirs: &mut ro_dirs,
                expansion_on_first: Some(splice_json.clone()),
            },
            |_| {},
            |_| {},
        );
        assert!(matches!(ro_res, Ok(PlanExecutionOutput::Executed(_))));
        assert_eq!(ro_dirs, vec![Some(canon_wt_a.clone()), Some(canon_plan_dir), Some(canon_wt_b)]);

        // 2. Under WorkspaceWrite, Task A's unmatched spliced child fails closed with zero subprocess spawns.
        let mut ww_opts = ro_opts;
        ww_opts.worker_mode = CliExecutionMode::WorkspaceWrite;
        let mut ww_dirs = Vec::new();
        let mut ww_events = Vec::new();
        let ww_res = execute_plan_with_spawner(
            &ww_opts,
            RecordingSpawner { recorded_dirs: &mut ww_dirs, expansion_on_first: Some(splice_json) },
            |_| {},
            |line| {
                if let Ok(val) = serde_json::from_str::<Value>(line) {
                    ww_events.push(val);
                }
            },
        );
        assert_eq!(ww_res, Err(AppError::SessionHalted(HaltKind::Idle)));
        // Only Task A spawned; the unmatched spliced child never spawned (especially never in wt-b!).
        assert_eq!(ww_dirs, vec![Some(canon_wt_a)]);
        let failed = ww_events.iter().find(|ev| ev["event"] == "job_failed")?;
        assert_eq!(failed["reason"], "validation_rejected");
        assert_eq!(failed["failure_class"], "unrouted_job");
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

/// Known flaw: `T-BUG-WRITERS-SHARE-NESTED-DIRECTORIES`. Remove `should_panic` with the fix.
#[test]
#[should_panic(expected = "parallel writers can edit the same file from nested directories")]
fn rejects_concurrent_writers_at_the_plan_root_and_in_a_subdirectory() {
    let _guard = CWD_LOCK.lock().ok();
    let checked = (|| -> Option<()> {
        let root = OwnedTempDir::new("nested-writers").ok()?;
        let src = root.path.join("src");
        fs::create_dir(&src).ok()?;
        fs::write(src.join("lib.rs"), "// original\n").ok()?;
        let plan = root.path.join("tasks.yaml");
        fs::write(
            &plan,
            "tasks:
- id: T-ROOT
  title: Format src/lib.rs
  status: pending
- id: T-SRC
  title: Edit lib.rs
  status: pending
  git_worktree_path: src
",
        )
        .ok()?;
        let opts = parse_run_plan_opts(&[
            "run-plan",
            plan.to_str()?,
            "--worker-mode",
            "workspace-write",
            "--capacity",
            "2",
        ])?;
        let mut dirs = Vec::new();
        let result = execute_plan_with_spawner(
            &opts,
            RecordingSpawner { recorded_dirs: &mut dirs, expansion_on_first: None },
            |_| {},
            |_| {},
        );
        if result.is_ok() {
            let root_dir = fs::canonicalize(&root.path).ok()?;
            let src_dir = fs::canonicalize(src).ok()?;
            assert_eq!(dirs.len(), 2);
            assert!(dirs.contains(&Some(root_dir)));
            assert!(dirs.contains(&Some(src_dir)));
        }
        assert!(result.is_err(), "parallel writers can edit the same file from nested directories");
        assert!(matches!(
            result,
            Err(AppError::InvalidConfig { field: "working_dir", detail })
                if detail.contains("T-ROOT") && detail.contains("T-SRC")
        ));
        assert_eq!(dirs, Vec::<Option<PathBuf>>::new());
        Some(())
    })();
    assert_eq!(checked, Some(()));
}
