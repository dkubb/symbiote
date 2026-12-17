Feature: Constrained Colored PetriNet and Hierarchical WorkflowNet

  Rule: PetriNet enforces structural bounds and ConflictsResolved

    @PETRI-01
    Scenario: Valid PetriNet accepts declared places and guarded conflicting transitions
      Given places P1, P2, and P3
      And transition T1 reads P1 with Dependency port and guard G1 and writes P2
      And transition T2 reads P1 with Control port and guard G2 and writes P3
      When PetriNet construction runs
      Then PetriNet construction succeeds
      And PetriNet exposes T1 and T2 reading P1

    @PETRI-02
    Scenario: PetriNet rejects conflicting transitions when an input arc has no guard
      Given places P1, P2, and P3
      And transition T1 reads P1 with Dependency port and no guard and writes P2
      And transition T2 reads P1 with Dependency port and guard G2 and writes P3
      When PetriNet construction runs
      Then PetriNet construction fails with an unguarded-conflict rejection on P1

    @PETRI-03
    Scenario: PetriNet rejects conflicting transitions with identical guards
      Given places P1, P2, and P3
      And transition T1 reads P1 with Dependency port and guard G1 and writes P2
      And transition T2 reads P1 with Dependency port and guard G1 and writes P3
      When PetriNet construction runs
      Then PetriNet construction fails with a duplicate-conflict-guard rejection on P1

    @PETRI-04
    Scenario: PetriNet rejects undeclared places, duplicate identifiers, and bound violations
      Given invalid Transition and PetriNet inputs with empty sets, duplicate IDs, undeclared places, and excess counts
      When Transition and PetriNet construction runs
      Then construction returns the matching typed rejection for each violation

  Rule: WorkflowNet enforces entry, exit, Terminal, reachability, and nesting invariants

    @PETRI-05
    Scenario: Valid WorkflowNet accepts unique unwritten entry, unread exit, and single-predecessor Terminal
      Given a valid PetriNet with entry P1, exit P2, and side-branch Terminal P3
      And transition T1 reads P1 with guard G1 and writes P2
      And transition T2 reads P1 with guard G2 and writes P3
      When WorkflowNet construction runs
      Then WorkflowNet construction succeeds
      And WorkflowNet records P1 as entry, P2 as exit, and P3 as Terminal

    @PETRI-06
    Scenario: WorkflowNet rejects invalid entry, exit, Terminal, and reachability structures
      Given PetriNet inputs that violate endpoint uniqueness, unwritten entry, unread exit, Terminal degree, or path reachability
      When WorkflowNet construction runs
      Then construction returns the matching typed WorkflowNet rejection for each violation

    @PETRI-07
    Scenario: Composite Transition nests a validated child WorkflowNet
      Given a validated child WorkflowNet
      And a parent WorkflowNet containing a Composite Transition that wraps the child WorkflowNet
      When parent WorkflowNet construction runs
      Then parent WorkflowNet construction succeeds
      And the Composite Transition exposes the nested WorkflowNet body

  Rule: Colored Marking firing preserves multiset counts and declared port order

    @PETRI-08
    Scenario: Firing consumes non-FIFO colored tokens in declared input-port order and emits outputs
      Given a valid WorkflowNet with a multi-input guarded Transition
      And a Marking containing multiple tokens at each input Place
      When the Transition fires with non-FIFO selected indices
      Then the returned consumed tokens match the declared input-port order
      And the post-firing Marking removes only the selected tokens and inserts one output Token per output Place in canonical ascending order

    @PETRI-09
    Scenario: Enablement and firing reject unknown transitions, wrong arity, invalid indices, duplicates, and guard mismatch
      Given a valid PetriNet and a Marking
      When enablement checks and firing run with each invalid selection
      Then enablement returns false and firing returns the matching typed firing rejection

    @PETRI-10
    Scenario: Independent transitions commute with fixed indices and input-disjoint transitions commute by token value
      Given a valid PetriNet with two enabled transitions reading disjoint input places
      When neither transition writes to the other transition's input places and both fire with fixed indices in either order
      Then both orders produce identical canonical Markings and token counts at every Place
      When one transition writes a smaller Token to the other transition's input Place
      Then fixed-index firing can diverge on Token identity or fail guard matching at index 0 when the smaller Token carries a different GuardTag
      And value-selected firing and multiset counts still commute to identical canonical Markings in either order

  Rule: Splice immutably installs a validated child WorkflowNet with fresh identifiers

    @PETRI-11
    Scenario: Splice installs a child WorkflowNet into target continuation and preserves invariants
      Given a valid parent WorkflowNet with target Transition T1 and sibling Transition T2
      And a valid child WorkflowNet with internal places, guarded branches, and a Terminal
      When Splice installs the child WorkflowNet on target T1
      Then Splice allocates fresh non-colliding PlaceId and TransitionId values
      And T1 writes to the remapped child entry Place
      And child exit writers forward onto T1's original output places
      And sibling Transition T2 remains untouched
      And the resulting WorkflowNet preserves ConflictsResolved and all WorkflowNet invariants

    @PETRI-12
    Scenario: Splice rejects unknown targets, bound overflows, and Terminal in-degree violations
      Given parent and child WorkflowNets that trigger unknown target, place limit, transition limit, output limit, or Terminal in-degree violations
      When Splice runs on each invalid case
      Then Splice returns the matching typed Splice rejection

    # Bounds Policy (1x expected worst case -> 2x hard ceiling):
    # - Transition output places are held in a bounded collection:
    #   expected worst case 32 output places -> hard ceiling 64 output places.

    @PETRI-13
    Scenario: Isolated continuation splice preserves parent and continuation WorkflowNet invariants across repeated and Terminal-target splices
      Given a validated parent WorkflowNet with target Transition T outputting to an output Place or a Terminal Place and two child WorkflowNets C1 and C2
      When isolated continuation Splice prepares C1 for target T and then prepares C2 for target T with C1's identifiers reserved
      Then the parent WorkflowNet remains unchanged with T outputting to its original outputs and every Terminal at exact in-degree 1
      And C1 and C2 each return an independently validated continuation WorkflowNet with disjoint fresh PlaceIds and TransitionIds targeting T's declared outputs
      And both parent and continuation WorkflowNets pass WorkflowNet validation and JSON round-trip validation while invalid bounds or Terminal in-degree violations return matching typed Splice rejections

  Rule: Generic Petri JSON Schema identifiers prevent parameter delimiter collisions

    @PETRI-14
    Scenario: Length-prefixed schema identifier stays disjoint for delimiter types
      Given generic Petri types with comma-bearing and colon-bearing type identifiers
      When JSON Schema identifier generation runs on PetriNet, WorkflowNet, and Token types
      Then each parameter schema identifier uses the <len>:<id> length-prefixed form
      And distinct parameter combinations produce distinct schema identifier values
      And combined tuple schemas keep separate definitions that validate

  Rule: Colored Token JSON Schema matches JSON deserialization required keys for optional fields

    @PETRI-15
    Scenario: Colored Token JSON Schema requires origin, data, and tag keys
      Given a colored Token with optional "origin", "data", and "tag" fields
      When JSON Schema validation and JSON deserialization validate JSON objects
      Then the schema requires "origin", "data", and "tag" and rejects extra keys
      And explicit null values for all three keys pass schema validation and JSON deserialization
      And missing keys or unknown keys fail both schema validation and JSON deserialization
