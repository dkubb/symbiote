Feature: Read-Only Foreign Cross-Review Runner

  Rule: Pack manifest validation fails closed on malformed, escaping, or non-read-only packs

    @REVIEW-01
    Scenario: Manifest parser rejects missing fields, invalid strata, escaping rubric paths, missing rubrics, duplicate detectors, bad pack tags, and writable modes
      Given a foreign pack manifest supplied to the review subcommand
      When the manifest omits required keys, declares an unknown WorkStratum, escapes the pack root via parent traversal or symlink, omits an active rubric file, duplicates a detector identifier, supplies a non-read-only cross_review mode, or carries an invalid pack_version
      Then pack validation fails closed before executing any Git inspection or writing any SignalEvent

  Rule: Selective WorkStratum loading restricts context to active rubrics and compact hard constraints

    @REVIEW-02
    Scenario: Active WorkStratum review loads only active rubrics plus compact hard constraints and skips unrelated strata
      Given a valid foreign pack declaring distinct stratified_rubrics across L4, L3, L2, and L1
      When review executes for one selected WorkStratum against a pinned revision range
      Then only the selected WorkStratum rubric files and compact hard constraints are loaded
      And unrelated WorkStratum rubric files are skipped without reading them from disk

  Rule: Read-only pinned revision inspection emits Observed and Inferred cross-review signals with pack provenance

    @REVIEW-03
    Scenario: Read-only review inspects a pinned revision range and appends CrossReview SignalEvents carrying pack provenance
      Given a valid foreign pack, a pinned base-to-head revision range, and an append-only output log path
      When review inspects the pinned diff through the read-only command seam
      Then Observed and Inferred SignalEvents with SignalSource CrossReview and source_pack provenance append to the JSONL signal log
      And no workspace source file or plan file is modified

  Rule: Conflicts between foreign pack rules and local preferences emit Contested PreferenceTension signals

    @REVIEW-04
    Scenario: Foreign rule conflicting with a local preference emits a Contested PreferenceTension without mutating local policy
      Given a local preferences document whose L4 preference retires a tool and a foreign L4 pack recommending that tool
      When review evaluates the foreign pack at L4 against the local preferences document
      Then review emits a SignalEvent with ClaimStatus Contested and a PreferenceTension body linking local and foreign RuleId values
      And the local preferences document remains byte-identical on disk

  Rule: Structured review JSON output and persisted JSONL signal logs uphold explicit FormatVersion 1 compatibility

    @REVIEW-05
    Scenario: Review JSON output and persisted JSONL signal log match checked-in FormatVersion 1 golden fixtures
      Given deterministic review inputs producing Observed, Inferred, and Contested CrossReview SignalEvents
      When review formats JSON output and writes the append-only JSONL signal log
      Then both the review JSON output and every JSONL line carry explicit format_version 1
      And every output matches the checked-in golden fixtures and decodes cleanly into SignalEvent values

  Rule: Pinned diff inspection resolves both endpoints before diffing, resists Git diff configuration overrides, quoted paths, and header-like added lines, and enforces bidirectional patch parity

    @REVIEW-06
    Scenario: Review pins resolved base and head commit identifiers before diffing, records the base identifier, observes added lines under diff overrides, and rejects missing or unexpected patch files
      Given a pinned revision range whose head or base reference may move after resolution, with diff configuration overrides, a Git-quoted non-ASCII path, or an added line that starts with a diff file header prefix
      When review resolves both base and head commit identifiers before running canonical diff commands against only the resolved commit identifiers using hunk line counts
      Then review describes the exact commits that it names even when the head or base reference moves afterward
      And review records both resolved base and head commit identifiers in the review summary and in emitted CrossReview SignalEvents
      And review attributes every added line to its actual file and emits Observed SignalEvents with printable ASCII summary text
      And review fails closed when the unified diff patch omits a changed file from the revision file list or contains an unexpected file absent from the revision file list

  Rule: Added-line observation catches every syntactic form of unsafe Rust, panic shortcuts, and proof escapes outside line comments

    @REVIEW-07
    Scenario: Review observes all unsafe keyword forms, panic macro delimiters, and proof escape directives outside line comments without flagging identifier substrings or lint attributes
      Given a pinned revision range whose added Rust source lines introduce unsafe traits, unsafe foreign blocks, tightly braced or multi-line unsafe blocks, panic shortcuts with any bracket delimiter, or proof escape directives
      When review evaluates added Rust lines outside line comments at whole-word identifier boundaries
      Then review emits Observed SignalEvents for every added unsafe form, panic shortcut, and proof escape directive
      And review ignores line comments, identifier substrings such as lint attributes, and ordinary method or function names

  Rule: Deleted files are excluded from the Python file constraint while remaining visible to separation and crate attribution

    @REVIEW-08
    Scenario: Deleting or renaming away a Python file avoids a Python finding while deleted and renamed paths still count for separation and affected crates
      Given a pinned revision range that deletes a Python file, renames a Python file to a non-Python path, deletes a product source file alongside an SDLC edit, or renames a source file across crates
      When review inspects the pinned revision range with file change statuses preserved
      Then review emits no Python file finding for a deleted Python file or for a Python file renamed to a non-Python path
      And review emits an Observed Python file finding when a file is added, modified, or renamed to a Python path
      And deleted files and both paths of a renamed file remain visible to product-versus-SDLC separation and affected crate attribution

  Rule: Bounded signal metadata never aborts cross-review, scopes file findings to file tags, and reports omissions and oversized diff guidance

    @REVIEW-09
    Scenario: Review caps affected crates and linked tags with omission counts, scopes file findings to file tags, and guides splitting oversized diffs
      Given a pinned revision range whose added lines contain more than 64 distinct requirement tags or touch more than 64 distinct workspace crates
      When review inspects the pinned revision range and formats text and JSON summaries
      Then review completes and emits every finding instead of aborting on metadata caps
      And each file-specific finding carries only bounded linked tags from its own file while range-level findings carry bounded range tags
      And the review summary reports exact omitted affected crate and omitted linked tag counts in both text and JSON output
      And when git diff exceeds the 4 MiB output limit review returns a clear error naming the option to review smaller revision ranges

  Rule: Review resolves diff headers for folders whose names start with a space and b and rejects unresolved ambiguous headers

    @REVIEW-10
    Scenario: Review reads renames, copies, edits, and deletions for a folder named space and b and rejects unresolved ambiguous headers
      Given a pinned revision range that moves, copies, edits, or deletes files in a folder named space and b
      When review reads each diff file block from authoritative rename, copy, or target headers and fallback header splits
      Then review accepts each valid rename, copy, edit, and deletion for that folder
      And review assigns each added line to the correct target file path
      And review rejects an ambiguous diff file header when no authoritative target path arrives before the block ends
