Feature: Plan YAML to Validated WorkflowNet Compilation

  Rule: Plan domain types and closed sets enforce bounded invariants

    @PLAN-01
    Scenario: Plan domain wrappers and closed sets enforce bounds and wire values
      Given bounded PlanYaml (1..=1_048_576 untrimmed UTF-8 bytes), TaskId (1..=128 trimmed ASCII letters, digits, "-", "_", ".", "/"), TaskTitle, TaskBranch, and TaskAssignee (1..=256 trimmed UTF-8 bytes of safe single-line Unicode text accepting Unicode letters of every language while rejecting Unicode control characters U+0000..=U+001F and U+007F..=U+009F including U+0085, line and paragraph separators U+2028 and U+2029, and bidirectional controls U+061C, U+200E, U+200F, U+202A..=U+202E, and U+2066..=U+2069), TaskWorktreePath (1..=1024 trimmed UTF-8 bytes with the same safe single-line Unicode text rule), TaskDescription (1..=16_384 trimmed UTF-8 bytes permitting escaped control characters), MaxTaskTries (1..=8, default 3), and TaskAttempt (map-only JSON)
      And closed sets TaskStatus (pending, active, completed, error), PlanFilter (all, runnable, pending_only), and PlanStepKind (plan_fork, task, gate, gate_pass, plan_join, gate_trial)
      When domain construction, JSON decoding, and closed-set parsing run
      Then valid inputs normalize and succeed within byte and alphabet bounds
      And empty, oversized, control-character, line-separator, bidirectional-control, disallowed, or positional-array TaskAttempt inputs fail closed
      And every closed-set variant round-trips across wire strings and indices

  Rule: TaskGraph enforces strict acyclic task invariants and subgraph filtering

    @PLAN-02
    Scenario: TaskGraph rejects duplicate IDs, self-dependencies, unknown dependencies, and cycles
      Given task lists containing duplicate TaskId values, self-dependencies, duplicate dependencies, unknown dependencies, or a dependency cycle
      When TaskGraph validation runs on each task list
      Then validation fails closed with the matching typed TaskGraph rejection
      And cycle rejections report the TaskId of every task that participates in at least one dependency cycle, exactly once, in sorted lexicographical order, excluding tasks that belong to no cycle (including those that only depend on a cycle or lie on a one-way path between cycles)

    @PLAN-03
    Scenario: TaskGraph filtering extracts deterministic All, Runnable, and PendingOnly subgraphs
      Given a validated TaskGraph with Completed, Active, Pending, and Error tasks connected by dependencies
      When TaskGraph filtering runs for All, Runnable, and PendingOnly
      Then All retains every PlanTask and every dependency in Kahn lexicographical TaskId min-heap topological order
      And Runnable retains Active and Pending tasks whose prerequisites are Completed or Runnable while stripping Completed prerequisites and excluding Error-blocked tasks
      And PendingOnly retains Pending tasks whose prerequisites are Completed or PendingOnly while stripping Completed prerequisites and excluding Active-blocked and Error-blocked tasks

  Rule: Pure-Rust YAML parsing enforces the strict dag-chart plan schema

    @PLAN-04
    Scenario: Plan YAML parsing accepts valid dag-chart plans and rejects invalid input
      Given valid PlanYaml documents with an optional UTF-8 BOM, plain scalars, single-quoted scalars, block scalars, and next-line indented scalars or sequences
      And valid PlanYaml documents with literal horizontal tab whitespace, LF or CR line breaks, and EOF block scalars without a trailing line break
      And valid PlanYaml documents with double-quoted escapes (quote, backslash, slash, "\0", "\a", "\b", "\t", escaped tab, "\n", "\v", "\f", "\r", "\e", escaped space)
      And valid PlanYaml documents with double-quoted Unicode and hex escapes ("\N", "\_", "\L", "\P", "\xNN", "\uNNNN", and "\UNNNNNNNN")
      And valid PlanYaml documents with optional null tokens, block or trailing-comma multi-line flow "depends_on" sequences, 40-hex or 64-hex Git revisions, and "git_prerequisites"
      And valid PlanYaml documents with "decision", "error", "evidence", "evidence_waived", "qualification_evidence", and bounded "gh_pull_request" references ("owner/repository#number" with a positive decimal number)
      And invalid PlanYaml documents with missing or duplicate "tasks" keys, or unsupported task fields ("baseline_gates", "functional_checkpoint", "edge_decision", or "provisional_prerequisite")
      And invalid PlanYaml documents with unsupported top-level keys ("baseline", "scope", "instructions", "working_rules", "evidence_policy", "title", "status", "status_vocabulary", "pull_requests", "conditional_scenarios", "open_dependency_questions", "resolved_dependency_questions", "presentation_links", or "baseline_links")
      And invalid PlanYaml documents with prohibited raw C0 controls outside HT, LF, and CR, raw DEL, raw C1 controls, or raw U+2028 and U+2029
      And invalid PlanYaml documents with unknown or malformed double-quoted escapes ("\q", or truncated or non-hex "\x", "\u", or "\U")
      And invalid PlanYaml documents with null required fields, invalid "gh_pull_request" values, unknown keys or fields, duplicate fields, malformed nested blocks, or syntax errors
      When plan YAML parsing runs on each document
      Then the parser accepts valid PlanYaml documents and returns a topologically ordered TaskGraph
      And the parser preserves all PlanTask execution fields and maps optional null tokens to absence
      And the parser accepts escaped C0, DEL, C1, and Unicode line separators in "description", "error", "evidence", "evidence_waived", "qualification_evidence", and "decision" fields
      And the parser rejects decoded controls, line separators, and bidirectional controls at leading, interior, or trailing positions in "title", "git_branch", "assignee", and "git_worktree_path"
      And the parser rejects every known unsupported dag-chart key or task field with an unsupported-field error naming that key or field
      And the parser rejects every malformed, invalid-value, or unknown-field document with a parse error

  Rule: CompiledPlan produces a conflict-resolved WorkflowNet and complete TaskBinding catalog

    @PLAN-05
    Scenario: Single-root single-leaf diamond TaskGraph compiles with zero synthetic transitions
      Given a diamond TaskGraph with one root, two parallel middle tasks, and one join leaf
      When TaskGraph compilation runs with PlanFilter All
      Then CompiledPlan builds a validated WorkflowNet with 6 places, 4 transitions in topological order, and zero synthetic fork or join transitions
      And every internal dependency edge owns a dedicated Place guaranteeing ConflictsResolved
      And the join leaf reads its Dependency input ports in declared "depends_on" order

    @PLAN-06
    Scenario: Multi-root multi-leaf TaskGraph inserts PlanFork and PlanJoin with deterministic bindings
      Given a TaskGraph with multiple roots and multiple leaves
      When TaskGraph compilation runs with PlanFilter All
      Then CompiledPlan records its PlanFilter and inserts synthetic PlanFork (capability 1) and PlanJoin (capability 2)
      And every atomic Transition CapabilityId and TransitionId maps 1:1 to a role-discriminated TaskBindingBody (PlanFork, Task(BoundTask), GateTrial(TaskId), Gate(BoundGate), GatePass(BoundGatePass), PlanJoin(JoinedLeaves)) in canonical Kahn lexicographical TaskId topological order
      And each TaskBinding PlanStepKind distinguishes synthetic PlanFork and PlanJoin transitions from Task transitions

    @PLAN-07
    Scenario: Compilation rejects empty subgraphs and Petri capacity overflows fail-closed
      Given a TaskGraph with zero matching tasks under PlanFilter Runnable and oversized task inputs exceeding PetriNet capacity bounds (1024 plan tasks, 1024 transitions, and 4097 compiled plan ticks)
      When TaskGraph compilation runs on each case
      Then empty subgraphs fail with an empty-subgraph rejection
      And oversized inputs fail closed across the closed 8-variant CompileError with port limits validated in topological emission order (PlanFork, then tasks, then PlanJoin)
      And reporting only the first overflow, a PlanFork overflow reports how many tasks can start at once, the maximum, and advice to add a dependency, while a task output-port overflow names the task, its direct-dependent count, and the maximum

  Rule: Live repository plan.yaml compiles and executes end-to-end

    @PLAN-08
    Scenario: Repository plan.yaml parses, compiles, and fires from entry to exit
      Given the repository live plan.yaml document
      When plan YAML parsing parses plan.yaml and TaskGraph compilation compiles Runnable and All subgraphs
      Then both compiled WorkflowNets pass WorkflowNet validation with complete TaskBinding catalogs
      And firing every Transition in topological order delivers one Token to exit with zero residual Tokens elsewhere

  Rule: Compiled budget validation enforces PetriNet bounds and compiled WorkflowNet count invariants

    @PLAN-09
    Scenario: Compiled budget validation rejects missing task transitions and structurally impossible count tuples
      Given compiled budget counts within Place, Transition, and synthetic fork or join bounds
      When compiled budget validation checks each count tuple
      Then tuples satisfying task presence and compiled WorkflowNet place and transition lower and upper bounds succeed
      And tuples with zero remaining PlanTask Transitions fail closed with a missing-task rejection
      And tuples violating compiled WorkflowNet place or transition lower and upper bounds fail closed with an inconsistent-counts rejection

  Rule: Declared dependency edges stay Dependency ports to preserve ancestor data across dynamic splices

    @PLAN-10
    Scenario: Transitive dependency edges stay Dependency ports while redundancy classification identifies redundant edges
      Given a TaskGraph containing a transitive dependency edge alongside an intermediate dependency path
      When TaskGraph compilation runs with PlanFilter All
      Then every declared dependency edge stays a Dependency PortKind so dynamic splices on intermediate transitions retain direct ancestor Context
      And dependency-port classification identifies the transitively redundant edge as a Control PortKind
      And firing the compiled WorkflowNet preserves declared "depends_on" order and causal blocking across all declared dependencies

  Rule: TaskBinding constrains PlanTask CapabilityIds to 1001..=2024

    @PLAN-11
    Scenario: TaskBinding accepts 1001..=2024 and rejects out-of-range task IDs
      Given a valid PlanTask and CapabilityIds 1000, 1001, 2024, and 2025
      When bound-task construction and TaskBinding decoding run
      Then CapabilityIds 1001 and 2024 succeed within 1001..=2024
      And CapabilityId 1000 fails closed with a reserved-task-capability rejection
      And CapabilityId 2025 fails closed with an out-of-range task-capability rejection
      And raw task capability indexing maps 0..=1023 to 1001..=2024 and rejects 1024

  Rule: Gate-loop compilation unrolls each PlanTask as a bounded acyclic work-gates-feedback chain

    @PLAN-12
    Scenario: Gate-loop compilation unrolls each PlanTask into bounded acyclic work, external gate, and gate-pass Transitions
      Given an acyclic TaskGraph with dependent PlanTasks and a bounded MaxTaskTries ceiling
      When TaskGraph compilation runs with GateLoop CompileMode carrying MaxTaskTries and no marked gates
      Then each PlanTask compiles into 3 * MaxTaskTries transitions and 2 * MaxTaskTries internal places across strictly acyclic statically unrolled tries from 1 up to MaxTaskTries
      And each try assigns disjoint CapabilityIds across work (1001..=2024), external gate (2025..=3048), and synthetic gate-pass (3049..=4072) bindings carrying TaskAttempt metadata distinguishing the first try from retries
      And each work Transition routes guard 1 (work done) to its try's external gate Transition while unmatched outcomes never enable the gate or dependent PlanTasks
      And each external gate Transition writes to a shared per-try gate-output Place feeding both its synthetic gate-pass Transition (guard 1) to the task exit Place and the next try's work Transition (guard 2) when tries remain
      And exhausting MaxTaskTries without a gate pass leaves no retry arc so execution halts without unblocking dependent PlanTasks

    @PLAN-13
    Scenario: Each marked gate adds one GateTrial before the first TaskAttempt
      Given a TaskGraph with marked gates for some PlanTasks
      When Symbiote compiles the gate loop
      Then each marked command adds one Transition and one Place after the task prerequisites in command order
      And each GateTrial has a distinct CapabilityId above 4072 and no TaskAttempt
      And only guard 2 carries the trial Context to the next GateTrial or the first work Transition
      And a retry bypasses all trials
