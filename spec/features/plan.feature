Feature: Plan YAML to Validated WorkflowNet Compilation

  Rule: Plan domain types and closed sets enforce bounded invariants

    @PLAN-01
    Scenario: Plan domain wrappers and closed sets enforce bounds and wire values
      Given bounded plan YAML, TaskId, title, description, branch, worktree path, and assignee inputs
      And closed sets TaskStatus, PlanFilter, and PlanStepKind
      When domain construction and closed-set parsing run
      Then valid inputs normalize and succeed within byte and alphabet bounds
      And empty, oversized, or disallowed inputs fail closed
      And every closed-set variant round-trips across wire strings and indices

  Rule: TaskGraph enforces strict acyclic task invariants and subgraph filtering

    @PLAN-02
    Scenario: TaskGraph rejects duplicate IDs, self-dependencies, unknown dependencies, and cycles
      Given task lists containing duplicate TaskId values, self-dependencies, duplicate dependencies, unknown dependencies, or a dependency cycle
      When TaskGraph validation runs on each task list
      Then validation fails closed with the matching typed TaskGraph rejection

    @PLAN-03
    Scenario: TaskGraph filtering extracts deterministic All, Runnable, and PendingOnly subgraphs
      Given a validated TaskGraph with Completed, Active, Pending, and Error tasks connected by dependencies
      When TaskGraph filtering runs for All, Runnable, and PendingOnly
      Then All retains every PlanTask and every dependency
      And Runnable retains Active and Pending tasks whose prerequisites are Completed or Runnable while excluding Error-blocked tasks
      And PendingOnly retains Pending tasks whose prerequisites are Completed or PendingOnly while excluding Active-blocked and Error-blocked tasks

  Rule: Pure-Rust YAML parsing enforces the strict dag-chart plan schema

    @PLAN-04
    Scenario: Plan YAML parsing parses valid dag-chart YAML and fails closed on invalid input
      Given valid YAML containing an optional single leading UTF-8 BOM, plain, single-quoted, double-quoted, block, and optional null scalars plus trailing-comma and multi-line inline "depends_on", "decision", "error", "evidence", Git revisions, and "git_prerequisites"
      And invalid YAML missing "tasks" or containing duplicate top-level "tasks" keys, raw Unicode line separators, null required fields, unknown fields, duplicate fields, malformed nested decision or prerequisite blocks, or syntax errors
      When plan YAML parsing runs on each document
      Then valid YAML produces a topologically ordered TaskGraph preserving all PlanTask execution fields while mapping optional YAML null tokens to absence and validating auxiliary dag-chart metadata
      And every malformed or unknown-field YAML document fails closed with a plan parse error

  Rule: CompiledPlan produces a conflict-resolved WorkflowNet and complete TaskBinding catalog

    @PLAN-05
    Scenario: Single-root single-leaf diamond TaskGraph compiles with zero synthetic transitions
      Given a diamond TaskGraph with one root, two parallel middle tasks, and one join leaf
      When TaskGraph compilation runs with PlanFilter All
      Then CompiledPlan builds a validated WorkflowNet with 6 places, 4 transitions, and zero synthetic fork or join transitions
      And every internal dependency edge owns a dedicated Place guaranteeing ConflictsResolved
      And the join leaf reads its Dependency input ports in declared "depends_on" order

    @PLAN-06
    Scenario: Multi-root multi-leaf TaskGraph inserts PlanFork and PlanJoin with deterministic bindings
      Given a TaskGraph with multiple roots and multiple leaves
      When TaskGraph compilation runs with PlanFilter All
      Then CompiledPlan inserts a synthetic PlanFork and a synthetic PlanJoin on their reserved capability identifiers
      And every atomic Transition CapabilityId maps 1:1 to a TaskBinding with deterministic canonical topological IDs
      And each TaskBinding PlanStepKind distinguishes synthetic PlanFork and PlanJoin transitions from Task transitions

    @PLAN-07
    Scenario: Compilation rejects empty subgraphs and Petri capacity overflows fail-closed
      Given a TaskGraph with zero matching tasks under PlanFilter Runnable and oversized task inputs exceeding PetriNet capacity bounds
      When TaskGraph compilation runs on each case
      Then empty subgraphs fail with an empty-subgraph rejection
      And oversized inputs fail closed with place, transition, input-port, or output-port limit rejections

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
      When TaskGraph compilation runs in GateLoop CompileMode
      Then each PlanTask compiles into strictly acyclic statically unrolled tries from 1 up to MaxTaskTries
      And each try assigns disjoint CapabilityIds across work (1001..=2024), external gate (2025..=3048), and synthetic gate-pass (3049..=4072) bindings
      And each work Transition routes outcome 1 to its try's external gate Transition while unmatched outcomes never enable the gate or dependent PlanTasks
      And each external gate Transition routes outcome 1 through its synthetic gate-pass Transition to the task exit Place and routes outcome 2 to the next try's work Transition when tries remain
      And exhausting MaxTaskTries without a gate pass leaves no retry arc so execution halts without unblocking dependent PlanTasks
