use core::str::FromStr as _;

use symbiote_provider_contract::PromptText;
use verin::ClosedSet as _;

use super::{AnswerJudgement, AnswerRule, RefusedAnswer};

#[test]
fn closed_set_round_trips_wire_values_serde_and_schema() {
    assert_eq!(AnswerRule::default(), AnswerRule::AnyOutcome);
    assert_eq!(AnswerRule::members(), &[AnswerRule::AnyOutcome, AnswerRule::DoneOrNotDone]);
    for (idx, &rule) in AnswerRule::members().iter().enumerate() {
        assert_eq!(rule.index(), idx);
        assert_eq!(*rule.refined_index().as_inner(), idx);
        assert_eq!(AnswerRule::verus_from_index(idx), Some(rule));
        assert_eq!(AnswerRule::verus_parse_bytes(rule.as_str().as_bytes()), Some(rule));
        assert_eq!(AnswerRule::parse(rule.as_str()), Ok(rule));
        assert_eq!(AnswerRule::from_str(rule.as_str()), Ok(rule));
        assert_eq!(rule.to_string(), rule.as_str());
        let encoded = serde_json::to_string(&rule).ok();
        assert_eq!(encoded.as_deref(), Some(format!("\"{}\"", rule.as_str()).as_str()));
        let decoded =
            encoded.as_deref().and_then(|raw| serde_json::from_str::<AnswerRule>(raw).ok());
        assert_eq!(decoded, Some(rule));
    }
    assert_eq!(AnswerRule::verus_from_index(2), None);
    assert!(AnswerRule::parse("unknown").is_err());
    assert!(serde_json::from_str::<AnswerRule>("\"unknown\"").is_err());
    assert!(serde_json::from_str::<AnswerRule>("123").is_err());

    let schema = schemars::schema_for!(AnswerRule);
    let schema_json = serde_json::to_string(&schema).unwrap_or_default();
    assert!(schema_json.contains("any_outcome"));
    assert!(schema_json.contains("done_or_not_done"));
}

#[test]
fn only_outcome_1_is_done_and_only_outcome_2_is_not_done() {
    let judged = [0, 1, 2, 3, 1_024, u16::MAX].map(|raw| AnswerRule::DoneOrNotDone.judge(raw));
    let (accepted, not_done, refused) =
        (AnswerJudgement::Accepted, AnswerJudgement::NotDone, AnswerJudgement::Refused);
    assert_eq!(judged, [refused, accepted, not_done, refused, refused, refused]);
}

#[test]
fn without_a_rule_every_outcome_is_accepted_and_the_prompt_stays() {
    assert_eq!(
        [0, 2, 9].map(|raw| AnswerRule::default().judge(raw)),
        [AnswerJudgement::Accepted; 3]
    );
    let mut prompt = "work".to_owned();
    AnswerRule::AnyOutcome.append_to(&mut prompt);
    assert_eq!(prompt, "work");
    AnswerRule::DoneOrNotDone.append_to(&mut prompt);
    assert!(prompt.starts_with("work\n\n## Outcome\n"));
    assert!(prompt.contains("No other `outcome` is valid.\n"));
}

#[test]
fn a_correction_keeps_the_prompt_and_quotes_the_answer_on_one_line() {
    let checked = (|| -> Option<()> {
        let first = PromptText::try_new("work".to_owned()).ok()?;
        let refused = RefusedAnswer { outcome: 9, text: "{\n\"outcome\": 9}".to_owned() };
        let again = refused.correct(&first)?;
        assert!(again.as_str().starts_with("work\n\n## Correction\n"));
        assert!(again.as_str().contains("`outcome` 9"));
        assert!(again.as_str().ends_with("\n\"{\\n\\\"outcome\\\": 9}\"\n"));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn a_correction_that_is_too_long_is_not_sent() {
    let checked = (|| -> Option<()> {
        let first = PromptText::try_new("work".to_owned()).ok()?;
        let refused = RefusedAnswer { outcome: 9, text: "x".repeat(8 * 1_024 * 1_024) };
        assert_eq!(refused.correct(&first), None);
        Some(())
    })();
    assert_eq!(checked, Some(()));
}
