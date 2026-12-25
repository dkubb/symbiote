use proptest::prelude::*;
use symbiote_plan::PlanFilter;

use super::{generate_random_task_graph, render_task_graph_yaml, run_plan_to_petri_chaos};

mod run_plan_to_petri_chaos {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(16))]

        #[test]
        fn is_seed_deterministic_and_capacity_equivalent(seed in any::<u64>()) {
            let first = run_plan_to_petri_chaos(seed);
            let second = run_plan_to_petri_chaos(seed);
            prop_assert_eq!(&first, &second);
            prop_assert!(first.is_ok(), "seed {seed} failed: {first:?}");
        }

        #[test]
        fn generated_task_graph_round_trips_yaml_and_compiles_cleanly(
            graph_seed in any::<u64>(),
            filter_idx in 0usize..3,
            render_seed in any::<u64>(),
        ) {
            let filter = match filter_idx {
                0 => PlanFilter::All,
                1 => PlanFilter::Runnable,
                _ => PlanFilter::PendingOnly,
            };
            if let Some(graph) = generate_random_task_graph(graph_seed) {
                let yaml = render_task_graph_yaml(&graph, render_seed);
                let parsed: Result<symbiote_plan::TaskGraph, _> = yaml.parse();
                prop_assert!(parsed.is_ok(), "generated yaml failed parse: {parsed:?}");
                if let Ok(parsed_graph) = parsed {
                    prop_assert_eq!(&parsed_graph, &graph);
                    let filtered = parsed_graph.filter(filter);
                    let compiled = parsed_graph.compile(filter);
                    prop_assert_eq!(compiled.is_ok(), !filtered.is_empty());
                    if filter == PlanFilter::All {
                        prop_assert!(compiled.is_ok());
                    }
                }
            }
        }
    }

    #[cfg(feature = "proptest")]
    proptest! {
        #![proptest_config(ProptestConfig::with_cases(16))]

        #[test]
        fn shared_arb_task_graph_round_trips_rich_yaml_and_compiles(
            graph in symbiote_plan::arb_task_graph(8),
            filter in symbiote_plan::arb_plan_filter(),
            render_seed in any::<u64>(),
        ) {
            let yaml = render_task_graph_yaml(&graph, render_seed);
            let parsed: Result<symbiote_plan::TaskGraph, _> = yaml.parse();
            prop_assert!(parsed.is_ok(), "shared arb_task_graph yaml failed parse: {parsed:?}");
            if let Ok(parsed_graph) = parsed {
                prop_assert_eq!(&parsed_graph, &graph);
                let compiled = parsed_graph.compile(filter);
                prop_assert_eq!(compiled.is_ok(), !parsed_graph.filter(filter).is_empty());
            }
        }
    }
}

mod render_task_graph_yaml {
    use core::str::FromStr as _;

    use symbiote_plan::{PlanTask, TaskDescription, TaskGraph, TaskId, TaskStatus, TaskTitle};

    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(32))]

        #[test]
        fn round_trips_descriptions_containing_any_forbidden_yaml_control(
            ctrl_code in prop_oneof![
                0x00u32..=0x08,
                Just(0x0Bu32),
                Just(0x0Cu32),
                0x0Eu32..=0x1F,
                0x7Fu32..=0x9F,
                Just(0x2028u32),
                Just(0x2029u32),
            ],
            seed in any::<u64>(),
        ) {
            let Some(ch) = char::from_u32(ctrl_code) else {
                return Err(TestCaseError::fail("invalid control scalar"));
            };
            let Ok(id) = TaskId::from_str("T-CTRL") else {
                return Err(TestCaseError::fail("failed to build TaskId"));
            };
            let Ok(title) = TaskTitle::from_str("Control test") else {
                return Err(TestCaseError::fail("failed to build TaskTitle"));
            };
            let raw_desc = format!("head{ch}tail");
            let Ok(desc) = TaskDescription::from_str(&raw_desc) else {
                return Err(TestCaseError::fail("failed to build TaskDescription"));
            };
            let Ok(original) =
                TaskGraph::try_new(vec![PlanTask::new(id, title, TaskStatus::Pending).with_description(desc)])
            else {
                return Err(TestCaseError::fail("failed to build TaskGraph"));
            };
            let yaml = render_task_graph_yaml(&original, seed);
            let parsed: Result<TaskGraph, _> = yaml.parse();
            prop_assert_eq!(parsed.as_ref().ok(), Some(&original));

            // Exercise all double-quoted escapes (`\\`, `"`, `\n`, `\r`, `\t`, control), unsafe plain scalars
            // (`null` dep id, leading-space block description, `\r` description, control title),
            // multi-output task labels, and non-empty-subgraph compile error propagation.
            let escaped = super::super::escape_double_quoted("a\\b\"c\nd\re\tf\x07");
            prop_assert_eq!(escaped, "a\\\\b\\\"c\\nd\\re\\tf\\u0007");
            prop_assert_eq!(super::super::format_yaml_scalar("null"), "\"null\"");

            let mut rendered_buf = String::new();
            let mut render_rng = crate::rng::SimRng::from_u64(seed);
            for idx in 0..8 {
                super::super::render_task_title(
                    &mut rendered_buf,
                    &format!("ctrl{ch}title"),
                    idx,
                    &mut render_rng,
                );
            }
            super::super::render_task_description(
                &mut rendered_buf,
                "  leading space\nsecond",
                0,
                &mut render_rng,
            );
            prop_assert!(rendered_buf.contains("|2"));

            let Ok(null_id) = TaskId::from_str("null") else {
                return Err(TestCaseError::fail("failed to build null TaskId"));
            };
            let Ok(dep_id) = TaskId::from_str("T-USER") else {
                return Err(TestCaseError::fail("failed to build T-USER TaskId"));
            };
            let Ok(unsafe_title) = TaskTitle::from_str("foo: bar") else {
                return Err(TestCaseError::fail("failed to build unsafe TaskTitle"));
            };
            let Ok(cr_desc) = TaskDescription::from_str("line1\r\nline2") else {
                return Err(TestCaseError::fail("failed to build cr TaskDescription"));
            };
            let t1 = PlanTask::new(null_id.clone(), unsafe_title.clone(), TaskStatus::Pending)
                .with_description(cr_desc);
            let t2 = PlanTask::new(dep_id.clone(), unsafe_title, TaskStatus::Pending)
                .with_depends_on(vec![null_id]);
            if let Ok(rich_graph) = TaskGraph::try_new(vec![t1, t2]) {
                for offset in 0u64..8 {
                    let rendered = render_task_graph_yaml(&rich_graph, seed.wrapping_add(offset));
                    let reparsed: Result<TaskGraph, _> = rendered.parse();
                    prop_assert_eq!(reparsed.as_ref().ok(), Some(&rich_graph));
                }
                prop_assert_eq!(
                    super::super::ensure_plan_state(false, "plan_bad"),
                    Err(crate::oracle::OracleError::StateMismatch { field: "plan_bad" }),
                );
                prop_assert_eq!(
                    super::super::task_output_labels(&dep_id, 2),
                    vec!["task:T-USER:0".to_owned(), "task:T-USER:1".to_owned()],
                );
                let non_empty_err = super::super::resolve_plan_compile_result(
                    &rich_graph,
                    PlanFilter::All,
                    Err(symbiote_plan::CompileError::PlaceLimitExceeded {
                        required: 9999,
                        max: 4096,
                    }),
                );
                prop_assert_eq!(
                    non_empty_err,
                    Err(crate::SimError::Oracle(
                        crate::oracle::OracleError::StateMismatch { field: "plan_compile" }
                    )),
                );
            }
        }
    }
}
