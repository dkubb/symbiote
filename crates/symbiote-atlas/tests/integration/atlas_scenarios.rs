//! Behavioral scenario tests bound 1:1 to `spec/features/atlas.feature`.

#![forbid(unsafe_code)]

#[cfg(feature = "serde")]
use core::str::FromStr;
use std::error::Error;

#[cfg(feature = "serde")]
use symbiote_atlas::PatternJson;
#[cfg(feature = "schemars")]
use symbiote_atlas::pattern_json_schema;
#[cfg(feature = "routing")]
use symbiote_atlas::{
    ActionExecutionPlan, CapabilityClass, GUARD_PIPELINE_APPROVED, GUARD_PIPELINE_REVISE,
    GUARD_REVIEW_CLEAN, GUARD_REVIEW_FINDINGS, ModelName, ModelRoute, NativeOperation,
    ProviderFamily, RoutingPolicy, StepLabel, TokenBudget, WorkflowAction, builtin_sdlc_patterns,
    register_builtin_sdlc_patterns, sdlc_full_pipeline_pattern, sdlc_implement_and_gate_pattern,
    sdlc_integrate_pattern, sdlc_review_and_fixup_pattern,
};
use symbiote_atlas::{
    CatalogError, CombinatorError, InMemoryPatternCatalog, JoinerMode, MAX_FAN_OUT_BRANCHES,
    Pattern, PatternCatalog, PatternId, PatternVersion, composite_step, fan_out_join,
    fan_out_join_place_count, guarded_branch, guarded_branch_place_count, sequence,
    sequence_place_count, with_terminal_branch,
};
use symbiote_petri::{
    ColoredToken, GuardTag, MAX_PLACES, PlaceId, PortKind, TransitionBody, TransitionId,
};
#[cfg(feature = "serde")]
use symbiote_petri::{InputPort, PetriNet, Transition, WorkflowNet};

type TestResult = Result<(), Box<dyn Error>>;

/// Scenario `@ATLAS-01`: `PatternId` trims ASCII whitespace and accepts valid lowercase identifiers.
#[test]
fn atlas_01_pattern_id_trims_and_accepts_valid_identifiers() -> TestResult {
    let trimmed = PatternId::try_new(" \tcore/review_loop-1\n ".to_owned())?;
    assert_eq!(trimmed.as_str(), "core/review_loop-1");

    let max_raw = "a".repeat(64);
    let max_id = PatternId::try_new(max_raw.clone())?;
    assert_eq!(max_id.as_str(), max_raw.as_str());
    Ok(())
}

/// Scenario `@ATLAS-02`: `PatternId` rejects empty, oversized, uppercase, and non-ASCII identifiers.
#[test]
fn atlas_02_pattern_id_rejects_invalid_identifiers() {
    assert!(PatternId::try_new(String::new()).is_err());
    assert!(PatternId::try_new("   \t\r\n ".to_owned()).is_err());
    assert!(PatternId::try_new("a".repeat(65)).is_err());
    assert!(PatternId::try_new("Invalid/Upper".to_owned()).is_err());
    assert!(PatternId::try_new("bad.char".to_owned()).is_err());
    assert!(PatternId::try_new("caf\u{00e9}".to_owned()).is_err());
}

/// Scenario `@ATLAS-03`: `PatternVersion` enforces positive bounds and overflow-safe incrementing.
#[test]
fn atlas_03_pattern_version_bounds_and_next_version() -> TestResult {
    assert!(PatternVersion::try_from_u16(0).is_none());

    let v1 = PatternVersion::try_from_u16(1).ok_or("expected PatternVersion(1)")?;
    let v2 = PatternVersion::try_from_u16(2).ok_or("expected PatternVersion(2)")?;
    let max = PatternVersion::try_from_u16(65535).ok_or("expected PatternVersion(65535)")?;

    assert_eq!(v1.next_version(), Some(v2));
    assert_eq!(max.next_version(), None);
    Ok(())
}

/// Scenario `@ATLAS-04`: `Pattern` round-trips through JSON and preserves identity, version, and `WorkflowNet`.
#[cfg(feature = "serde")]
#[test]
fn atlas_04_pattern_json_round_trip() -> TestResult {
    let p1 = PlaceId::const_new::<1>();
    let p2 = PlaceId::const_new::<2>();
    let tr = Transition::try_atomic(
        TransitionId::const_new::<1>(),
        vec![InputPort::dependency(p1, None)],
        vec![p2],
        "analyze".to_owned(),
    )?;
    let net = PetriNet::try_new(vec![p1, p2], vec![tr])?;
    let wf = WorkflowNet::try_new(net, p1, p2, Vec::new())?;
    let pattern = Pattern::new(
        PatternId::try_new("core/analyze".to_owned())?,
        PatternVersion::const_new::<1>(),
        wf,
    );

    let json = pattern.to_json()?;
    let decoded = Pattern::<String>::from_json(&json)?;
    assert_eq!(decoded, pattern);

    // 96-composite x 100-atomic pattern round-trips cleanly within PatternJson's 1 MiB cap.
    let child = sequence(vec![1001u16; 100])?;
    let n = 96u16;
    let ps: Vec<PlaceId> = (1..=n + 1)
        .map(|i| PlaceId::try_from_u16(i).ok_or("invalid PlaceId"))
        .collect::<Result<Vec<_>, _>>()?;
    let steps: Vec<Transition<u16>> = (1..=n)
        .map(|i| {
            Transition::try_composite(
                TransitionId::try_from_u16(i).ok_or("invalid TransitionId")?,
                vec![InputPort::dependency(ps[usize::from(i - 1)], None)],
                vec![ps[usize::from(i)]],
                child.clone(),
            )
            .map_err(Box::<dyn Error>::from)
        })
        .collect::<Result<Vec<_>, _>>()?;
    let large_wf = WorkflowNet::try_new(
        PetriNet::try_new(ps.clone(), steps)?,
        ps[0],
        ps[usize::from(n)],
        Vec::new(),
    )?;
    let large_pattern = Pattern::new(
        PatternId::try_new("core/large_composite".to_owned())?,
        PatternVersion::const_new::<1>(),
        large_wf,
    );
    let large_json = large_pattern.to_json()?;
    let large_decoded = Pattern::<u16>::from_json(&large_json)?;
    assert_eq!(large_decoded, large_pattern);
    assert_eq!(large_decoded.to_json()?, large_json);
    Ok(())
}

/// Scenario `@ATLAS-05`: `Pattern` JSON deserialization rejects unknown fields and invalid `WorkflowNet` payloads.
#[cfg(feature = "serde")]
#[test]
fn atlas_05_pattern_json_rejects_unknown_fields_and_invalid_workflows() {
    let unknown_field = r#"{
        "id": "core/analyze",
        "version": 1,
        "unexpected": 42,
        "workflow": {
            "net": {
                "places": [1, 2],
                "transitions": [{
                    "id": 1,
                    "inputs": [{"place": 1, "kind": "dependency"}],
                    "outputs": [2],
                    "body": {"Atomic": "analyze"}
                }]
            },
            "entry": 1,
            "exit": 2,
            "terminals": []
        }
    }"#;
    assert!(
        PatternJson::from_str(unknown_field)
            .is_ok_and(|pj| Pattern::<String>::from_json(&pj).is_err())
    );

    let unguarded_conflict = r#"{
        "id": "core/conflict",
        "version": 1,
        "workflow": {
            "net": {
                "places": [1, 2],
                "transitions": [
                    {
                        "id": 1,
                        "inputs": [{"place": 1, "kind": "dependency"}],
                        "outputs": [2],
                        "body": {"Atomic": "a"}
                    },
                    {
                        "id": 2,
                        "inputs": [{"place": 1, "kind": "dependency"}],
                        "outputs": [2],
                        "body": {"Atomic": "b"}
                    }
                ]
            },
            "entry": 1,
            "exit": 2,
            "terminals": []
        }
    }"#;
    assert!(
        PatternJson::from_str(unguarded_conflict)
            .is_ok_and(|pj| Pattern::<String>::from_json(&pj).is_err())
    );
}

/// Scenario `@ATLAS-06`: `pattern_json_schema` exports a closed JSON Schema for `Pattern`.
#[cfg(feature = "schemars")]
#[test]
fn atlas_06_pattern_json_schema_exports_closed_object() {
    let schema = pattern_json_schema::<String, GuardTag>();
    let value = schema.as_value();
    assert_eq!(value.get("title").and_then(serde_json::Value::as_str), Some("Pattern"));
    assert_eq!(value.get("additionalProperties").and_then(serde_json::Value::as_bool), Some(false));
    let props = value.get("properties").and_then(serde_json::Value::as_object);
    assert!(props.is_some_and(|map| {
        map.contains_key("id") && map.contains_key("version") && map.contains_key("workflow")
    }));
}

/// Scenario `@ATLAS-07`: `sequence` builds a linear `WorkflowNet` and rejects empty or oversized inputs.
#[test]
fn atlas_07_sequence_combinator_and_bounds() -> TestResult {
    assert_eq!(sequence::<&str>(Vec::new()), Err(CombinatorError::EmptySteps));
    assert_eq!(sequence_place_count(3), Some(4));

    let linear = sequence(vec!["plan", "build", "check"])?;
    assert_eq!(linear.net().places().len(), 4);
    assert_eq!(linear.net().transitions().len(), 3);
    assert_eq!(linear.entry(), PlaceId::const_new::<1>());
    assert_eq!(linear.exit(), PlaceId::const_new::<4>());

    let max_linear = sequence((0..(MAX_PLACES - 1)).collect())?;
    assert_eq!(max_linear.net().places().len(), MAX_PLACES);

    assert_eq!(
        sequence((0..MAX_PLACES).collect()),
        Err(CombinatorError::PlaceLimitExceeded { required: MAX_PLACES + 1, max: MAX_PLACES })
    );
    Ok(())
}

/// Scenario `@ATLAS-08`: `fan_out_join` forks parallel branches and rejoins in declared branch order.
#[test]
fn atlas_08_fan_out_join_combinator_and_order() -> TestResult {
    assert_eq!(fan_out_join_place_count(3), Some(8));
    assert_eq!(
        fan_out_join("start", Vec::<&str>::new(), "join"),
        Err(CombinatorError::EmptyBranches)
    );
    assert_eq!(
        fan_out_join(0usize, (0..=MAX_FAN_OUT_BRANCHES).collect(), 1usize),
        Err(CombinatorError::BranchLimitExceeded {
            count: MAX_FAN_OUT_BRANCHES + 1,
            max: MAX_FAN_OUT_BRANCHES,
        })
    );

    let wf = fan_out_join("dispatch", vec!["a", "b", "c"], "combine")?;
    assert_eq!(wf.net().places().len(), 8);
    assert_eq!(wf.net().transitions().len(), 5);

    let join_tr = wf.net().transition(TransitionId::const_new::<5>()).ok_or("missing joiner")?;
    assert!(join_tr.inputs().iter().all(|p| p.kind() == PortKind::Dependency));

    let g = GuardTag::const_new::<1>();
    let t0 = ColoredToken::new(1u64, 0u64, g);
    let ta = ColoredToken::new(2u64, 10u64, g);
    let tb = ColoredToken::new(3u64, 20u64, g);
    let tc = ColoredToken::new(4u64, 30u64, g);
    let tout = ColoredToken::new(5u64, 40u64, g);

    let m1 = wf.fire(&wf.initial_marking(t0), TransitionId::const_new::<1>(), &[0], &t0)?;
    let m2 = wf.fire(m1.marking(), TransitionId::const_new::<4>(), &[0], &tc)?;
    let m3 = wf.fire(m2.marking(), TransitionId::const_new::<2>(), &[0], &ta)?;
    let m4 = wf.fire(m3.marking(), TransitionId::const_new::<3>(), &[0], &tb)?;
    let m5 = wf.fire(m4.marking(), TransitionId::const_new::<5>(), &[0, 0, 0], &tout)?;
    assert_eq!(m5.consumed(), &[ta, tb, tc]);
    assert_eq!(m5.marking().count_at(wf.exit()), 1);
    Ok(())
}

/// Scenario `@ATLAS-09`: `guarded_branch` builds conflict-resolved decisions with or without a joiner.
#[test]
fn atlas_09_guarded_branch_combinator() -> TestResult {
    let g1 = GuardTag::const_new::<1>();
    let g2 = GuardTag::const_new::<2>();
    assert_eq!(guarded_branch_place_count(2, JoinerMode::DirectExit), Some(3));
    assert_eq!(guarded_branch_place_count(2, JoinerMode::MergedJoiner), Some(4));

    assert_eq!(
        guarded_branch("router", Vec::<(GuardTag, &str)>::new(), None),
        Err(CombinatorError::EmptyBranches)
    );
    assert_eq!(
        guarded_branch("router", vec![(g1, "a"), (g1, "b")], None),
        Err(CombinatorError::DuplicateGuard(g1))
    );

    let direct = guarded_branch("router", vec![(g1, "pass"), (g2, "fail")], None)?;
    assert_eq!(direct.net().places().len(), 3);
    assert_eq!(direct.net().transitions().len(), 3);

    let joined = guarded_branch("router", vec![(g1, "pass"), (g2, "fail")], Some("report"))?;
    assert_eq!(joined.net().places().len(), 4);
    assert_eq!(joined.net().transitions().len(), 4);

    let tok = ColoredToken::new(1u64, 10u64, g2);
    let m1 =
        joined.fire(&joined.initial_marking(tok), TransitionId::const_new::<1>(), &[0], &tok)?;
    assert!(!joined.is_enabled(m1.marking(), TransitionId::const_new::<2>(), &[0]));
    let m2 = joined.fire(m1.marking(), TransitionId::const_new::<3>(), &[0], &tok)?;
    let m3 = joined.fire(m2.marking(), TransitionId::const_new::<4>(), &[0], &tok)?;
    assert_eq!(m3.marking().count_at(joined.exit()), 1);
    Ok(())
}

/// Scenario `@ATLAS-10`: `composite_step` nests a child `WorkflowNet` inside a `Composite` `Transition`.
#[test]
fn atlas_10_composite_step_combinator() -> TestResult {
    let child = sequence(vec!["draft".to_owned(), "polish".to_owned()])?;
    let outer = composite_step(child.clone())?;
    assert_eq!(outer.net().places().len(), 2);
    assert_eq!(outer.net().transitions().len(), 1);
    let tr = &outer.net().transitions()[0];
    assert!(tr.is_composite());
    assert_eq!(tr.body(), &TransitionBody::Composite(Box::new(child)));

    let pattern = Pattern::new(
        PatternId::try_new("core/nested_review".to_owned())?,
        PatternVersion::const_new::<1>(),
        outer,
    );
    assert_eq!(pattern.id().as_str(), "core/nested_review");
    #[cfg(feature = "serde")]
    {
        let json = pattern.to_json()?;
        assert_eq!(Pattern::<String>::from_json(&json)?, pattern);
    }
    Ok(())
}

/// Scenario `@ATLAS-11`: `with_terminal_branch` forks a non-returning `Terminal` side-branch alongside `exit`.
#[test]
fn atlas_11_with_terminal_branch_combinator() -> TestResult {
    let wf = with_terminal_branch("publish", "emit_telemetry")?;
    assert_eq!(wf.terminals().len(), 1);
    let term = wf.terminals()[0];

    let g = GuardTag::const_new::<1>();
    let tok = ColoredToken::new(1u64, 1u64, g);
    let m1 = wf.fire(&wf.initial_marking(tok), TransitionId::const_new::<1>(), &[0], &tok)?;
    assert_eq!(m1.marking().count_at(wf.exit()), 1);
    assert_eq!(m1.marking().count_at(term), 0);

    let m2 = wf.fire(m1.marking(), TransitionId::const_new::<2>(), &[0], &tok)?;
    assert_eq!(m2.marking().count_at(wf.exit()), 1);
    assert_eq!(m2.marking().count_at(term), 1);
    Ok(())
}

/// Scenario `@ATLAS-12`: `InMemoryPatternCatalog` registers versions, resolves `get` and `latest`, and lists sorted IDs.
#[test]
fn atlas_12_in_memory_catalog_versions_latest_and_list_ids() -> TestResult {
    let mut catalog: InMemoryPatternCatalog<String> = InMemoryPatternCatalog::new();
    let zeta = PatternId::try_new("zeta/plan".to_owned())?;
    let alpha = PatternId::try_new("alpha/plan".to_owned())?;

    let z1 = Pattern::new(
        zeta.clone(),
        PatternVersion::const_new::<1>(),
        sequence(vec!["z1".to_owned()])?,
    );
    let a3 = Pattern::new(
        alpha.clone(),
        PatternVersion::const_new::<3>(),
        sequence(vec!["a3".to_owned()])?,
    );
    let a1 = Pattern::new(
        alpha.clone(),
        PatternVersion::const_new::<1>(),
        sequence(vec!["a1".to_owned()])?,
    );
    let a2 = Pattern::new(
        alpha.clone(),
        PatternVersion::const_new::<2>(),
        sequence(vec!["a2".to_owned()])?,
    );

    catalog.register(z1.clone())?;
    catalog.register(a3.clone())?;
    catalog.register(a1.clone())?;
    catalog.register(a2.clone())?;

    assert_eq!(catalog.get(&alpha, PatternVersion::const_new::<1>()), Some(&a1));
    assert_eq!(catalog.get(&alpha, PatternVersion::const_new::<2>()), Some(&a2));
    assert_eq!(catalog.get(&alpha, PatternVersion::const_new::<3>()), Some(&a3));
    assert_eq!(catalog.latest(&alpha), Some(&a3));
    assert_eq!(catalog.latest(&zeta), Some(&z1));
    assert_eq!(catalog.list_ids(), vec![alpha, zeta]);
    Ok(())
}

/// Scenario `@ATLAS-13`: `InMemoryPatternCatalog` rejects duplicate `(PatternId, PatternVersion)` registration.
#[test]
fn atlas_13_in_memory_catalog_rejects_duplicate_version() -> TestResult {
    let mut catalog: InMemoryPatternCatalog<String> = InMemoryPatternCatalog::new();
    let id = PatternId::try_new("core/review".to_owned())?;
    let v1 = PatternVersion::const_new::<1>();

    let original = Pattern::new(id.clone(), v1, sequence(vec!["original".to_owned()])?);
    let duplicate = Pattern::new(id.clone(), v1, sequence(vec!["duplicate".to_owned()])?);

    catalog.register(original.clone())?;
    assert_eq!(
        catalog.register(duplicate),
        Err(CatalogError::DuplicateVersion { id: id.clone(), version: v1 })
    );
    assert_eq!(catalog.get(&id, v1), Some(&original));
    Ok(())
}

/// Scenario `@ATLAS-14`: `WorkflowAction` distinguishes `NativeTransition` and `LlmTransition` in JSON and JSON Schema.
#[cfg(feature = "routing")]
#[test]
fn atlas_14_workflow_action_distinguishes_native_and_llm() -> TestResult {
    let native = WorkflowAction::native(
        StepLabel::try_new("format-check".to_owned())?,
        NativeOperation::FormatCheck,
    );
    let llm = WorkflowAction::llm(
        StepLabel::try_new("implement".to_owned())?,
        CapabilityClass::Implement,
    );

    assert!(native.is_native());
    assert_eq!(native.as_native().map(symbiote_atlas::NativeTransition::token_cost_bound), Some(0));
    assert!(llm.is_llm());

    #[cfg(feature = "serde")]
    {
        let native_json = serde_json::to_string(&native)?;
        let llm_json = serde_json::to_string(&llm)?;
        assert!(native_json.contains(r#""kind":"native""#));
        assert!(llm_json.contains(r#""kind":"llm""#));
        assert_eq!(serde_json::from_str::<WorkflowAction>(&native_json)?, native);
        assert_eq!(serde_json::from_str::<WorkflowAction>(&llm_json)?, llm);
    }

    #[cfg(feature = "schemars")]
    {
        let schema = pattern_json_schema::<WorkflowAction, GuardTag>();
        let root = schema.as_value();
        let action_def = root
            .get("$defs")
            .and_then(serde_json::Value::as_object)
            .and_then(|defs| defs.get("WorkflowAction"))
            .ok_or("missing WorkflowAction schema def")?;
        let variants = action_def
            .get("oneOf")
            .and_then(serde_json::Value::as_array)
            .ok_or("missing oneOf variants on WorkflowAction schema")?;
        assert_eq!(variants.len(), 2);
        for variant in variants {
            assert_eq!(
                variant.get("additionalProperties").and_then(serde_json::Value::as_bool),
                Some(false)
            );
        }
    }
    Ok(())
}

/// Scenario `@ATLAS-15`: `WorkflowAction` rejects unknown fields, duplicate keys, and invalid domain values.
#[cfg(feature = "routing")]
#[cfg(feature = "serde")]
#[test]
fn atlas_15_workflow_action_rejects_invalid_json_payloads() {
    let invalid_payloads = [
        r#"{"kind":"native","label":"format-check","operation":"format_check","capability":"implement"}"#,
        r#"{"kind":"native","label":"format-check","operation":"format_check","model":"gpt-5.4"}"#,
        r#"{"kind":"llm","label":"implement","capability":"implement","model":"gpt-5.4"}"#,
        r#"{"kind":"llm","kind":"native","label":"implement","capability":"implement"}"#,
        r#"{"kind":"native","label":"   ","operation":"format_check"}"#,
        r#"{"kind":"native","label":"bad label","operation":"format_check"}"#,
    ];
    for payload in invalid_payloads {
        assert!(
            serde_json::from_str::<WorkflowAction>(payload).is_err(),
            "expected invalid WorkflowAction payload to fail: {payload}"
        );
    }
}

#[cfg(feature = "routing")]
fn sample_routing_policy() -> Result<RoutingPolicy, Box<dyn Error>> {
    let plan = ModelRoute::new(
        ProviderFamily::OpenAi,
        ModelName::try_new("gpt-5.4".to_owned())?,
        TokenBudget::const_new::<64_000>(),
    );
    let implement = ModelRoute::new(
        ProviderFamily::CodexCli,
        ModelName::try_new("gpt-5.4-codex".to_owned())?,
        TokenBudget::const_new::<128_000>(),
    );
    let review = ModelRoute::new(
        ProviderFamily::Gemini,
        ModelName::try_new("gemini-2.5-pro".to_owned())?,
        TokenBudget::const_new::<96_000>(),
    );
    let fixup = ModelRoute::new(
        ProviderFamily::Anthropic,
        ModelName::try_new("claude-sonnet-4-6".to_owned())?,
        TokenBudget::const_new::<48_000>(),
    );
    let summarize = ModelRoute::new(
        ProviderFamily::AntigravityCli,
        ModelName::try_new("gemini-2.5-flash".to_owned())?,
        TokenBudget::const_new::<16_000>(),
    );
    Ok(RoutingPolicy::new(plan, implement, review, fixup, summarize))
}

/// Scenario `@ATLAS-16`: `RoutingPolicy` resolves every `CapabilityClass` totally and plans `NativeTransition` at zero tokens.
#[cfg(feature = "routing")]
#[test]
fn atlas_16_routing_policy_resolves_all_capabilities_and_zero_token_natives() -> TestResult {
    let policy = sample_routing_policy()?;
    let native = WorkflowAction::native(
        StepLabel::try_new("verify-gate".to_owned())?,
        NativeOperation::VerifyGate,
    );
    let native_plan = policy.resolve_action(&native);
    assert_eq!(native_plan, ActionExecutionPlan::Native { operation: NativeOperation::VerifyGate });
    assert_eq!(native_plan.token_cost_bound(), 0);

    for cap in [
        CapabilityClass::Plan,
        CapabilityClass::Implement,
        CapabilityClass::Review,
        CapabilityClass::Fixup,
        CapabilityClass::Summarize,
    ] {
        let action = WorkflowAction::llm(StepLabel::try_new("llm-step".to_owned())?, cap);
        let plan = policy.resolve_action(&action);
        let expected_route = policy.route_for(cap).clone();
        assert_eq!(
            plan,
            ActionExecutionPlan::Llm { capability: cap, route: expected_route.clone() }
        );
        assert_eq!(plan.token_cost_bound(), expected_route.token_budget().as_u32());
    }
    Ok(())
}

/// Scenario `@ATLAS-17`: `WorkflowCostSummary` proves zero-token native workflows and monotonic budget reduction.
#[cfg(feature = "routing")]
#[test]
fn atlas_17_workflow_cost_summary_proves_zero_native_cost_and_monotonic_reduction() -> TestResult {
    let policy = sample_routing_policy()?;

    let pure_native_wf = sequence(vec![
        WorkflowAction::native(
            StepLabel::try_new("format-check".to_owned())?,
            NativeOperation::FormatCheck,
        ),
        WorkflowAction::native(
            StepLabel::try_new("lint-check".to_owned())?,
            NativeOperation::LintCheck,
        ),
        WorkflowAction::native(
            StepLabel::try_new("verify-gate".to_owned())?,
            NativeOperation::VerifyGate,
        ),
    ])?;
    let pure_summary = policy.summarize_workflow(&pure_native_wf)?;
    assert_eq!(
        *pure_summary.native_transitions() + *pure_summary.llm_transitions(),
        *pure_summary.total_transitions()
    );
    assert_eq!(*pure_summary.native_transitions(), 3);
    assert_eq!(*pure_summary.llm_transitions(), 0);
    assert_eq!(*pure_summary.max_llm_token_budget(), 0);

    let mixed_wf = sequence(vec![
        WorkflowAction::native(
            StepLabel::try_new("worktree-setup".to_owned())?,
            NativeOperation::WorktreeSetup,
        ),
        WorkflowAction::llm(
            StepLabel::try_new("implement".to_owned())?,
            CapabilityClass::Implement,
        ),
        WorkflowAction::llm(StepLabel::try_new("review".to_owned())?, CapabilityClass::Review),
    ])?;
    let reduced_wf = sequence(vec![
        WorkflowAction::native(
            StepLabel::try_new("worktree-setup".to_owned())?,
            NativeOperation::WorktreeSetup,
        ),
        WorkflowAction::llm(
            StepLabel::try_new("implement".to_owned())?,
            CapabilityClass::Implement,
        ),
        WorkflowAction::native(
            StepLabel::try_new("verify-gate".to_owned())?,
            NativeOperation::VerifyGate,
        ),
    ])?;

    let mixed_summary = policy.summarize_workflow(&mixed_wf)?;
    let reduced_summary = policy.summarize_workflow(&reduced_wf)?;
    assert_eq!(
        *mixed_summary.native_transitions() + *mixed_summary.llm_transitions(),
        *mixed_summary.total_transitions()
    );
    assert_eq!(*mixed_summary.max_llm_token_budget(), 128_000 + 96_000);
    assert_eq!(*reduced_summary.max_llm_token_budget(), 128_000);
    assert!(*reduced_summary.max_llm_token_budget() < *mixed_summary.max_llm_token_budget());
    Ok(())
}

/// Scenario `@ATLAS-18`: Built-in SDLC patterns satisfy `WorkflowNet` soundness, JSON round-trip, and cost invariants.
#[cfg(feature = "routing")]
#[test]
fn atlas_18_builtin_sdlc_patterns_satisfy_soundness_round_trip_and_cost_invariants() -> TestResult {
    let policy = sample_routing_policy()?;

    let impl_gate = sdlc_implement_and_gate_pattern();
    assert_eq!(impl_gate.id().as_str(), "core/sdlc-implement-gate");
    let impl_summary = policy.summarize_workflow(impl_gate.workflow())?;
    assert_eq!(*impl_summary.native_transitions(), 5);
    assert_eq!(*impl_summary.llm_transitions(), 1);

    let review_fixup = sdlc_review_and_fixup_pattern();
    assert_eq!(review_fixup.id().as_str(), "core/sdlc-review-fixup");
    let review_wf = review_fixup.workflow();
    let clean_tok = ColoredToken::new(1u64, 1u64, GUARD_REVIEW_CLEAN);
    let m1 = review_wf.fire(
        &review_wf.initial_marking(clean_tok),
        TransitionId::const_new::<1>(),
        &[0],
        &clean_tok,
    )?;
    assert!(!review_wf.is_enabled(m1.marking(), TransitionId::const_new::<3>(), &[0]));
    let m2 = review_wf.fire(m1.marking(), TransitionId::const_new::<2>(), &[0], &clean_tok)?;
    assert_eq!(m2.marking().count_at(review_wf.exit()), 1);

    let findings_tok = ColoredToken::new(2u64, 2u64, GUARD_REVIEW_FINDINGS);
    let f1 = review_wf.fire(
        &review_wf.initial_marking(findings_tok),
        TransitionId::const_new::<1>(),
        &[0],
        &findings_tok,
    )?;
    assert!(!review_wf.is_enabled(f1.marking(), TransitionId::const_new::<2>(), &[0]));
    let f2 = review_wf.fire(f1.marking(), TransitionId::const_new::<3>(), &[0], &findings_tok)?;
    let f3 = review_wf.fire(f2.marking(), TransitionId::const_new::<4>(), &[0], &findings_tok)?;
    let f4 = review_wf.fire(f3.marking(), TransitionId::const_new::<5>(), &[0], &findings_tok)?;
    assert_eq!(f4.marking().count_at(review_wf.exit()), 1);

    let integrate = sdlc_integrate_pattern();
    assert_eq!(integrate.id().as_str(), "core/sdlc-integrate");
    let integrate_summary = policy.summarize_workflow(integrate.workflow())?;
    assert_eq!(*integrate_summary.native_transitions(), 3);
    assert_eq!(*integrate_summary.llm_transitions(), 0);
    assert_eq!(*integrate_summary.max_llm_token_budget(), 0);

    let full = sdlc_full_pipeline_pattern();
    assert_eq!(full.id().as_str(), "core/sdlc-full-pipeline");
    let full_summary = policy.summarize_workflow(full.workflow())?;
    assert_eq!(*full_summary.native_transitions(), 6);
    assert_eq!(*full_summary.llm_transitions(), 3);
    assert!(*full_summary.native_transitions() > *full_summary.llm_transitions());

    let full_wf = full.workflow();
    let approved_tok = ColoredToken::new(3u64, 3u64, GUARD_PIPELINE_APPROVED);
    let a1 = full_wf.fire(
        &full_wf.initial_marking(approved_tok),
        TransitionId::const_new::<1>(),
        &[0],
        &approved_tok,
    )?;
    let a2 = full_wf.fire(a1.marking(), TransitionId::const_new::<2>(), &[0], &approved_tok)?;
    let a3 = full_wf.fire(a2.marking(), TransitionId::const_new::<3>(), &[0], &approved_tok)?;
    let a4 = full_wf.fire(a3.marking(), TransitionId::const_new::<4>(), &[0], &approved_tok)?;
    assert!(full_wf.is_enabled(a4.marking(), TransitionId::const_new::<5>(), &[0]));
    assert!(!full_wf.is_enabled(a4.marking(), TransitionId::const_new::<6>(), &[0]));
    let a5 = full_wf.fire(a4.marking(), TransitionId::const_new::<5>(), &[0], &approved_tok)?;
    let a6 = full_wf.fire(a5.marking(), TransitionId::const_new::<7>(), &[0], &approved_tok)?;
    assert_eq!(a6.marking().count_at(full_wf.exit()), 1);

    let revise_tok = ColoredToken::new(4u64, 4u64, GUARD_PIPELINE_REVISE);
    let r1 = full_wf.fire(
        &full_wf.initial_marking(revise_tok),
        TransitionId::const_new::<1>(),
        &[0],
        &revise_tok,
    )?;
    let r2 = full_wf.fire(r1.marking(), TransitionId::const_new::<2>(), &[0], &revise_tok)?;
    let r3 = full_wf.fire(r2.marking(), TransitionId::const_new::<3>(), &[0], &revise_tok)?;
    let r4 = full_wf.fire(r3.marking(), TransitionId::const_new::<4>(), &[0], &revise_tok)?;
    assert!(!full_wf.is_enabled(r4.marking(), TransitionId::const_new::<5>(), &[0]));
    assert!(full_wf.is_enabled(r4.marking(), TransitionId::const_new::<6>(), &[0]));
    let r5 = full_wf.fire(r4.marking(), TransitionId::const_new::<6>(), &[0], &revise_tok)?;
    let r6 = full_wf.fire(r5.marking(), TransitionId::const_new::<7>(), &[0], &revise_tok)?;
    assert_eq!(r6.marking().count_at(full_wf.exit()), 1);

    let t6 = full_wf
        .net()
        .transition(TransitionId::const_new::<6>())
        .ok_or("missing revise composite transition")?;
    let TransitionBody::Composite(child_wf) = t6.body() else {
        return Err("expected revise transition to be Composite".into());
    };
    let c1 = child_wf.fire(
        &child_wf.initial_marking(revise_tok),
        TransitionId::const_new::<1>(),
        &[0],
        &revise_tok,
    )?;
    let c2 = child_wf.fire(c1.marking(), TransitionId::const_new::<2>(), &[0], &revise_tok)?;
    let c3 = child_wf.fire(c2.marking(), TransitionId::const_new::<3>(), &[0], &revise_tok)?;
    assert_eq!(c3.marking().count_at(child_wf.exit()), 1);

    #[cfg(feature = "serde")]
    {
        for pattern in builtin_sdlc_patterns() {
            let json = pattern.to_json()?;
            let decoded = Pattern::<WorkflowAction, GuardTag>::from_json(&json)?;
            assert_eq!(decoded, pattern);
        }
    }
    Ok(())
}

/// Scenario `@ATLAS-19`: `register_builtin_sdlc_patterns` seeds a `PatternCatalog` deterministically and rejects duplicate seeding.
#[cfg(feature = "routing")]
#[test]
fn atlas_19_register_builtin_sdlc_patterns_seeds_sorted_and_rejects_duplicates() -> TestResult {
    struct RecordingCatalog {
        inner: InMemoryPatternCatalog<WorkflowAction, GuardTag>,
        registered_order: Vec<PatternId>,
    }

    impl PatternCatalog<WorkflowAction, GuardTag> for RecordingCatalog {
        fn register(
            &mut self,
            pattern: Pattern<WorkflowAction, GuardTag>,
        ) -> Result<(), CatalogError> {
            let id = pattern.id().clone();
            self.inner.register(pattern)?;
            self.registered_order.push(id);
            Ok(())
        }

        fn get(
            &self,
            id: &PatternId,
            version: PatternVersion,
        ) -> Option<&Pattern<WorkflowAction, GuardTag>> {
            self.inner.get(id, version)
        }

        fn latest(&self, id: &PatternId) -> Option<&Pattern<WorkflowAction, GuardTag>> {
            self.inner.latest(id)
        }

        fn list_ids(&self) -> Vec<PatternId> {
            self.inner.list_ids()
        }
    }

    let mut catalog =
        RecordingCatalog { inner: InMemoryPatternCatalog::new(), registered_order: Vec::new() };
    register_builtin_sdlc_patterns(&mut catalog)?;
    assert_eq!(catalog.inner.len(), 4);

    let expected = vec![
        "core/sdlc-full-pipeline",
        "core/sdlc-implement-gate",
        "core/sdlc-integrate",
        "core/sdlc-review-fixup",
    ];
    let observed_order: Vec<&str> =
        catalog.registered_order.iter().map(PatternId::as_str).collect();
    assert_eq!(observed_order, expected);

    let ids: Vec<String> = catalog.list_ids().into_iter().map(PatternId::into_inner).collect();
    assert_eq!(ids, expected);
    for pattern in builtin_sdlc_patterns() {
        assert_eq!(catalog.get(pattern.id(), PatternVersion::const_new::<1>()), Some(&pattern));
        assert_eq!(catalog.latest(pattern.id()), Some(&pattern));
    }

    let dup_err = register_builtin_sdlc_patterns(&mut catalog);
    assert_eq!(
        dup_err,
        Err(CatalogError::DuplicateVersion {
            id: PatternId::try_new("core/sdlc-full-pipeline".to_owned())?,
            version: PatternVersion::const_new::<1>(),
        })
    );
    assert_eq!(catalog.registered_order.len(), 4);

    let mut partial: InMemoryPatternCatalog<WorkflowAction, GuardTag> =
        InMemoryPatternCatalog::new();
    let integrate = sdlc_integrate_pattern();
    partial.register(integrate.clone())?;
    let preflight_err = register_builtin_sdlc_patterns(&mut partial);
    assert_eq!(
        preflight_err,
        Err(CatalogError::DuplicateVersion {
            id: integrate.id().clone(),
            version: integrate.version(),
        })
    );
    assert_eq!(partial.len(), 1);
    assert_eq!(partial.list_ids(), vec![integrate.id().clone()]);
    Ok(())
}
