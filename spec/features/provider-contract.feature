Feature: Shared provider wire contract, strict JSON Schemas, instruction rendering, and ACL validation
  The symbiote-provider-contract Tier 2 leaf crate defines the bounded
  instruction text domain, closed response schema dialect profiles, standard
  and OpenAI strict JSON Schema exports, deterministic job instruction
  rendering, strict duplicate-key-free JSON parsing, and fail-closed redacting
  ACL validation shared by local CLI and HTTP provider adapters.

  Rule: Instruction text enforces the 1..=131072 NUL-free byte bound and schema profiles form a closed wire set

    @PC-01
    Scenario: PromptText enforces NUL-free byte bounds and ResponseSchemaProfile exposes closed wire names
      Given boundary UTF-8 instruction byte lengths (0, 1, 131072, and 131073), embedded NUL payloads in Rust and JSON, and candidate schema profile strings
      When PromptText construction, JSON decoding, and ResponseSchemaProfile wire parsing validate each input
      Then PromptText rejects empty, 131073-byte, and NUL-bearing payloads without echoing instruction text while accepting 1-byte and 131072-byte NUL-free payloads
      And ResponseSchemaProfile accepts only "standard" and "openai-strict" and rejects unknown wire strings

  Rule: Standard and OpenAI strict JSON Schemas satisfy strict structured-output invariants including recursive references

    @PC-02
    Scenario: OpenAI strict schema strips forbidden keywords, closes all objects, and resolves every $ref under $defs
      Given the standard and OpenAI strict provider response JSON Schema exports
      When a black-box validator inspects every object, array, and reference node recursively
      Then the standard schema exposes root type "object" with "outcome", "context_delta", "expansion", "WorkflowNet", and "Pattern" definitions
      And the OpenAI strict schema omits "$schema", "default", "minLength", "maxLength", "minItems", "maxItems", "minimum", "maximum", "pattern", "oneOf", and nested "$defs"
      And every object node in the OpenAI strict schema declares "additionalProperties" false and lists every property key in "required"
      And every "$ref" pointer in the OpenAI strict schema resolves to an existing entry under "#/$defs/" with zero dangling self-referential "#" pointers

  Rule: Deterministic instruction rendering embeds verbatim job headers, JSON-escaped untrusted Context, catalog entries, and dialect schema

    @PC-03
    Scenario: Instruction rendering emits verbatim headers, untrusted Context framing, catalog listing, and matching schema dialect
      Given a dispatched job with untrusted Context lines containing quotes and injection text alongside empty and populated pattern catalogs
      When job instructions are rendered for both standard and OpenAI strict schema profiles
      Then each rendered instruction starts with the verbatim job, scope, transition, and capability header lines
      And the Context block serializes items as a JSON string array under the untrusted-data framing banner
      And an empty catalog renders "- (none)" while a populated catalog lists each pattern identifier in order
      And the embedded JSON Schema matches the selected standard or OpenAI strict schema profile exactly

  Rule: Provider response parsing accepts raw or single JSON code-fenced payloads and rejects duplicate keys or unknown fields

    @PC-04
    Scenario: Strict JSON and fence extraction accept raw, json-fenced, and bare-fenced responses while rejecting malformed fences and duplicate keys
      Given raw JSON, raw JSON preceded by prose lines, json-fenced, bare-fenced, indented or CRLF/CR fenced JSON with optional preceding prose lines and string values embedding triple-backtick code blocks, same-line prose before an opening fence, non-JSON-fenced, unclosed, trailing-text, multi-fenced, empty, duplicate-key, unknown-field, and multi-variant payloads
      When strict JSON parsing and provider response parsing evaluate each payload
      Then raw JSON, json-fenced, and bare-fenced valid responses decode cleanly into typed provider outputs even when JSON string values contain triple backticks and escaped newlines
      And separate preceding prose lines are accepted only before a line-starting opening code fence while raw JSON preceded by prose fails closed
      And both the opening json or bare triple-backtick fence and the closing bare triple-backtick fence must start their own line after optional whitespace
      And same-line prose before an opening fence, empty text, empty fences, non-JSON language fences, unclosed fences, trailing text on the closing-fence line, trailing non-whitespace content after the closing fence, and multiple fences fail closed
      And duplicate keys at top level, inside pattern references, or inside inline workflows fail closed along with unknown fields and multi-variant expansions

  Rule: Anti-Corruption Layer enforces domain bounds and normalizes strict-mode null guards in inline workflows

    @PC-05
    Scenario: ACL validates guard tags, Context delta limits, pattern references, and inline workflow net object shapes
      Given provider responses exercising boundary guard tags, Context delta item counts and payload byte sizes, pattern reference versions and identifiers, and inline workflow nets
      When provider response parsing validates each response
      Then guard tags outside 1..=1024, Context deltas exceeding 256 items, Context deltas exceeding 2097152 raw payload bytes, whitespace-padded or invalid pattern identifiers, and zero pattern versions fail closed with distinct typed errors
      And when a Context delta exceeds both 256 items and 2097152 raw payload bytes, item-count rejection takes precedence
      And valid inline workflow nets with explicit null input-port guards normalize cleanly into valid WorkflowNet expansions
      And non-object WorkflowNet, PetriNet, Transition, InputPort, and TransitionBody nodes fail closed with structural shape errors

  Rule: Parse error summaries follow a strict allowlist redaction grammar without echoing untrusted payloads

    @PC-06
    Scenario: Redacted parse error summaries preserve safe diagnostics and strip arbitrary untrusted payload text
      Given parse failures constructed from untrusted secret-bearing payloads, oversized Context delta item counts and byte totals, syntax/data/EOF JSON errors, invalid pattern identifiers, and inline workflow shape errors
      When redacted summaries and JSON error summaries are formatted
      Then safe JSON category and line/column summaries, safe numeric Context delta limit errors, and safe structural object-shape errors are preserved verbatim without echoing untrusted item text
      And arbitrary untrusted text in JSON or inline workflow errors is stripped to the generic category prefix
      And invalid pattern identifier errors always emit "provider response contains an invalid pattern identifier" without echoing the raw identifier

  Rule: Control character quoting encodes unsafe controls losslessly and leaves plain text unchanged

    @PC-07
    Scenario: Control character quoting distinguishes NUL bytes from literal escapes losslessly
      Given plain text, standalone literal backslash-zero text, text with newlines and tabs, and text with control characters or Unicode line separators
      When control character quoting formats each text value
      Then plain text, standalone literal backslash-zero text, and text with only ordinary newlines or tabs remain unquoted
      And text with NUL bytes, other control characters, or Unicode line separators produces a NUL-free double-quoted string
      And quoted control-bearing text escapes literal backslashes so raw NUL bytes and literal backslash-zero sequences stay distinct and reversible
