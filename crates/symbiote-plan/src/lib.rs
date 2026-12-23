//! Pure `dag-chart` `plan.yaml` parser, acyclic `TaskGraph` validator, and
//! `WorkflowNet` compiler for Symbiote.
//!
//! This Tier 2 library translates bounded `dag-chart` task plans into
//! validated `symbiote-petri` `WorkflowNet`s paired with deterministic
//! `CapabilityId`-to-`TaskBinding` catalogs so Symbiote can execute task DAGs
//! through its core `Runtime`.

#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

mod compile;
mod domain;
mod graph;
mod net_size;
mod parser;
mod proofs;

pub use crate::compile::{
    BoundTask, CompileError, CompiledPlan, JoinedLeaves, TaskBinding, TaskBindingBody,
    TaskBindingError,
};
pub use crate::domain::{
    CAP_PLAN_FORK, CAP_PLAN_JOIN, FIRST_TASK_CAPABILITY_ID, LAST_TASK_CAPABILITY_ID,
    MAX_DEPENDS_PER_TASK, MAX_PLAN_TASKS, MAX_PLAN_YAML_BYTES, PlanFilter, PlanStepKind, PlanTask,
    PlanYaml, TaskAssignee, TaskBranch, TaskDescription, TaskId, TaskStatus, TaskTitle,
    TaskWorktreePath,
};
pub use crate::graph::{TaskGraph, TaskGraphError};
#[cfg(any(test, feature = "proptest"))]
pub use crate::graph::{arb_plan_filter, arb_task_graph, arb_task_status};
pub use crate::parser::{PlanParseError, parse_plan_yaml};
pub use crate::proofs::{
    CompiledBudget, CompiledBudgetError, MAX_COMPILED_PLAN_TICKS, PETRI_MAX_INPUT_PORTS,
    PETRI_MAX_OUTPUT_PLACES, PETRI_MAX_PLACES, PETRI_MAX_TRANSITIONS, PLAN_COMPLETION_TICKS,
    PLAN_FIRST_TASK_CAP, PLAN_FORK_CAP_RAW, PLAN_JOIN_CAP_RAW, PLAN_LAST_TASK_CAP,
    PLAN_TRANSITION_LIFECYCLE_TICKS, classify_dependency_ports, is_topologically_ordered,
    task_capability_raw,
};
