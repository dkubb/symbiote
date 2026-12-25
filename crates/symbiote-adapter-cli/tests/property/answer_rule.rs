use proptest::prelude::*;
use symbiote_provider_contract::PromptText;

use super::{AnswerJudgement, AnswerRule, RefusedAnswer};

mod answer_rule_contracts {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(32))]

        #[test]
        fn default_judge_append_and_correction_preserve_answer_rule_contracts(
            outcome in any::<u16>(),
            first_text in "[a-zA-Z0-9 _-]{1,24}",
            refused_text in "[a-zA-Z0-9 _\"\\\\-]{1,24}",
        ) {
            prop_assert_eq!(AnswerRule::default(), AnswerRule::AnyOutcome);
            prop_assert_eq!(AnswerRule::AnyOutcome.judge(outcome), AnswerJudgement::Accepted);

            let expected = match outcome {
                1 => AnswerJudgement::Accepted,
                2 => AnswerJudgement::NotDone,
                _ => AnswerJudgement::Refused,
            };
            prop_assert_eq!(AnswerRule::DoneOrNotDone.judge(outcome), expected);

            let mut unchanged = first_text.clone();
            AnswerRule::AnyOutcome.append_to(&mut unchanged);
            prop_assert_eq!(unchanged, first_text.clone());

            let mut appended = first_text.clone();
            AnswerRule::DoneOrNotDone.append_to(&mut appended);
            prop_assert!(appended.starts_with(&first_text));
            prop_assert!(appended.contains("## Outcome"));

            if let Ok(first_prompt) = PromptText::try_new(first_text) {
                let refused = RefusedAnswer { outcome, text: refused_text };
                let corrected = refused.correct(&first_prompt);
                prop_assert!(corrected.is_some());
                if let Some(prompt) = corrected {
                    prop_assert!(prompt.as_str().contains("## Correction"));
                }
            }
        }
    }
}
