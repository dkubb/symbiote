use super::*;

fn sha(raw: u32) -> Result<FullGitSha, String> {
    FullGitSha::try_new(format!("{raw:040x}")).map_err(|err| err.to_string())
}

fn pull(number: u32) -> Result<LinePull, String> {
    Ok(LinePull {
        number: PullRequestNumber::from_u32(number).ok_or("invalid test PR number")?,
        feature_head: sha(number)?,
        feature_build: BuildState::Passed,
        ready: true,
        queued: None,
    })
}

fn queued(place: u32, parent: u32, merge: u32, build: BuildState) -> Result<QueuedMerge, String> {
    Ok(QueuedMerge {
        place: QueuePlace::from_u32(place).ok_or("invalid test place")?,
        first_parent: sha(parent)?,
        merge: sha(merge)?,
        build,
    })
}

fn observation(pulls: Vec<LinePull>) -> Result<LineObservation, String> {
    Ok(LineObservation { base: sha(100)?, pulls })
}

type MergeCheck<'a, E> = dyn FnMut(&[PullRequestNumber], PullRequestNumber) -> Result<bool, E> + 'a;

/// Measure every scheduling path with the same callback type in each suite.
pub(super) fn scripted_steps<E>(
    seen: &LineObservation,
    mut merges_cleanly: &mut MergeCheck<'_, E>,
) -> Result<Vec<LineStep>, E> {
    next_steps(seen, &mut merges_cleanly)
}

fn clean_steps(seen: &LineObservation) -> Result<Vec<LineStep>, String> {
    scripted_steps(seen, &mut |_, _| Ok(true))
}

#[test]
fn fast_forwards_the_contiguous_green_prefix() -> Result<(), String> {
    let first = LinePull { queued: Some(queued(1, 100, 101, BuildState::Passed)?), ..pull(2)? };
    let second = LinePull { queued: Some(queued(2, 101, 102, BuildState::Passed)?), ..pull(1)? };
    let mut seen = observation(vec![second.clone(), first.clone()])?;
    let steps = clean_steps(&seen)?;
    let [LineStep::FastForward(green), LineStep::FastForward(next)] = steps.as_slice() else {
        return Err(format!("expected two ordered fast-forwards, got {steps:?}"));
    };
    assert_eq!(green.number(), first.number);
    assert_eq!(green.merge(), &sha(101)?);
    assert_eq!(next.number(), second.number);

    seen.base = green.merge().clone();
    seen.pulls.retain(|pull| pull.number != first.number);
    let steps = clean_steps(&seen)?;
    let [LineStep::FastForward(green)] = steps.as_slice() else {
        return Err(format!("expected the next fast-forward, got {steps:?}"));
    };
    assert_eq!(green.number(), second.number);
    assert_eq!(green.merge(), &sha(102)?);
    Ok(())
}

#[test]
fn waits_for_either_required_build() -> Result<(), String> {
    for (feature_build, merge_build) in [
        (BuildState::Running, BuildState::Passed),
        (BuildState::Passed, BuildState::Running),
        (BuildState::Missing, BuildState::Passed),
        (BuildState::Passed, BuildState::Missing),
    ] {
        let first =
            LinePull { feature_build, queued: Some(queued(1, 100, 101, merge_build)?), ..pull(1)? };
        let second =
            LinePull { queued: Some(queued(2, 101, 102, BuildState::Passed)?), ..pull(2)? };
        let expected =
            [LineStep::Wait { pull: first.number }, LineStep::Wait { pull: second.number }];
        assert_eq!(clean_steps(&observation(vec![second, first])?)?, expected);
    }
    Ok(())
}

#[test]
fn removes_own_failure_and_restacks_survivors_in_place_order() -> Result<(), String> {
    let first = LinePull { queued: Some(queued(1, 100, 101, BuildState::Passed)?), ..pull(4)? };
    let failed = LinePull { queued: Some(queued(2, 101, 102, BuildState::Failed)?), ..pull(3)? };
    let third = LinePull { queued: Some(queued(3, 102, 103, BuildState::Passed)?), ..pull(2)? };
    let fourth = LinePull { queued: Some(queued(4, 103, 104, BuildState::Running)?), ..pull(1)? };
    let expected = [
        LineStep::TakeOut { pull: failed.number, reason: TakeOutReason::Failed },
        LineStep::Restack { pull: third.number, on: LineParent::After(first.number) },
        LineStep::Restack { pull: fourth.number, on: LineParent::After(third.number) },
    ];
    let steps = clean_steps(&observation(vec![fourth, failed, first, third])?)?;
    assert!(matches!(steps.first(), Some(LineStep::FastForward(_))));
    assert_eq!(steps.get(1..), Some(expected.as_slice()));
    Ok(())
}

#[test]
fn bypasses_failure_until_all_original_parents_pass() -> Result<(), String> {
    let first = LinePull { queued: Some(queued(1, 100, 101, BuildState::Running)?), ..pull(1)? };
    let second = LinePull { queued: Some(queued(2, 101, 102, BuildState::Passed)?), ..pull(2)? };
    let failed = LinePull { queued: Some(queued(3, 102, 103, BuildState::Failed)?), ..pull(3)? };
    let last = LinePull { queued: Some(queued(4, 103, 104, BuildState::Passed)?), ..pull(4)? };
    let expected = [
        LineStep::Wait { pull: first.number },
        LineStep::Wait { pull: second.number },
        LineStep::Wait { pull: failed.number },
        LineStep::Restack { pull: last.number, on: LineParent::After(second.number) },
    ];
    assert_eq!(clean_steps(&observation(vec![last, failed, first, second])?)?, expected);
    Ok(())
}

#[test]
fn retries_unattributable_stale_failure_at_its_old_place() -> Result<(), String> {
    let failed = LinePull { queued: Some(queued(2, 101, 102, BuildState::Failed)?), ..pull(2)? };
    let last = LinePull { queued: Some(queued(3, 102, 103, BuildState::Passed)?), ..pull(3)? };
    let expected = [
        LineStep::Restack { pull: failed.number, on: LineParent::Base },
        LineStep::Restack { pull: last.number, on: LineParent::After(failed.number) },
    ];
    assert_eq!(clean_steps(&observation(vec![last, failed])?)?, expected);
    Ok(())
}

#[test]
fn restacks_stale_green_and_cancelled_builds() -> Result<(), String> {
    for build in [BuildState::Passed, BuildState::Cancelled] {
        let first = LinePull { queued: Some(queued(1, 99, 101, build)?), ..pull(1)? };
        let step = LineStep::Restack { pull: first.number, on: LineParent::Base };
        assert_eq!(clean_steps(&observation(vec![first])?)?, [step]);
    }
    Ok(())
}

#[test]
fn bypasses_a_failed_merge_and_rebuilds_its_failed_follower() -> Result<(), String> {
    let first = LinePull { queued: Some(queued(1, 100, 101, BuildState::Running)?), ..pull(9)? };
    let second = LinePull { queued: Some(queued(2, 101, 102, BuildState::Failed)?), ..pull(2)? };
    let third = LinePull { queued: Some(queued(3, 102, 103, BuildState::Failed)?), ..pull(3)? };
    let expected = [
        LineStep::Wait { pull: first.number },
        LineStep::Wait { pull: second.number },
        LineStep::Restack { pull: third.number, on: LineParent::After(first.number) },
    ];
    assert_eq!(clean_steps(&observation(vec![first, second, third])?)?, expected);
    Ok(())
}

#[test]
fn removes_cancelled_merge_after_its_predecessor_feature_build_passes() -> Result<(), String> {
    let mut first = LinePull {
        queued: Some(queued(1, 100, 101, BuildState::Passed)?),
        feature_build: BuildState::Running,
        ..pull(1)?
    };
    let cancelled =
        LinePull { queued: Some(queued(2, 101, 102, BuildState::Cancelled)?), ..pull(2)? };
    assert_eq!(
        clean_steps(&observation(vec![first.clone(), cancelled.clone()])?)?,
        [LineStep::Wait { pull: first.number }, LineStep::Wait { pull: cancelled.number }]
    );
    first.feature_build = BuildState::Passed;
    let steps = clean_steps(&observation(vec![first, cancelled.clone()])?)?;
    assert_eq!(
        steps[1],
        LineStep::TakeOut { pull: cancelled.number, reason: TakeOutReason::Cancelled }
    );
    Ok(())
}

#[test]
fn removes_conflicting_pr_and_uses_the_surviving_parent() -> Result<(), String> {
    let first = LinePull { queued: Some(queued(1, 100, 101, BuildState::Running)?), ..pull(1)? };
    let conflicted = LinePull { queued: Some(queued(2, 99, 102, BuildState::Passed)?), ..pull(2)? };
    let entrant = pull(3)?;
    let expected = [
        LineStep::Wait { pull: first.number },
        LineStep::TakeOut { pull: conflicted.number, reason: TakeOutReason::Conflict },
        LineStep::Join { pull: entrant.number, on: LineParent::After(first.number) },
    ];
    let (first_number, conflict_number, entrant_number) =
        (first.number, conflicted.number, entrant.number);
    let seen = observation(vec![entrant, conflicted, first])?;
    let mut tried = Vec::new();
    let steps = scripted_steps(&seen, &mut |kept, pull| {
        tried.push((kept.to_vec(), pull));
        Ok::<_, String>(pull != conflict_number)
    })?;
    assert_eq!(steps, expected);
    assert_eq!(
        tried,
        [(vec![first_number], conflict_number), (vec![first_number], entrant_number)]
    );
    Ok(())
}

#[test]
fn excludes_a_conflicting_entrant_from_later_join_parents() -> Result<(), String> {
    let first = pull(1)?;
    let second = pull(2)?;
    let seen = observation(vec![second.clone(), first.clone()])?;
    assert_eq!(
        scripted_steps(&seen, &mut |_, pull| Ok::<_, String>(pull != first.number))?,
        [
            LineStep::Blocked { pull: first.number },
            LineStep::Join { pull: second.number, on: LineParent::Base },
        ]
    );
    Ok(())
}

#[test]
fn admits_only_ready_green_prs_and_keeps_older_late_arrivals_at_the_tail() -> Result<(), String> {
    let older = pull(1)?;
    let waiting = LinePull { feature_build: BuildState::Missing, ..pull(2)? };
    let draft = LinePull { ready: false, ..pull(3)? };
    let younger = pull(4)?;
    let existing = LinePull { queued: Some(queued(1, 100, 101, BuildState::Running)?), ..pull(5)? };
    let expected = [
        LineStep::Wait { pull: existing.number },
        LineStep::Join { pull: older.number, on: LineParent::After(existing.number) },
        LineStep::Join { pull: younger.number, on: LineParent::After(older.number) },
    ];
    let mut seen = observation(vec![waiting, younger, draft, existing, older])?;
    assert_eq!(clean_steps(&seen)?, expected);
    seen.pulls.reverse();
    assert_eq!(clean_steps(&seen)?, expected);
    Ok(())
}

#[test]
fn blames_a_conflict_only_on_the_base_or_a_pr_that_stays_ahead() -> Result<(), String> {
    let failed = LinePull { queued: Some(queued(1, 100, 101, BuildState::Failed)?), ..pull(1)? };
    let second = LinePull { queued: Some(queued(2, 101, 102, BuildState::Running)?), ..pull(2)? };
    let third = LinePull { queued: Some(queued(3, 102, 103, BuildState::Running)?), ..pull(3)? };
    let freed = pull(4)?;
    let blocked = pull(5)?;
    let seen = observation(vec![
        failed.clone(),
        second.clone(),
        third.clone(),
        freed.clone(),
        blocked.clone(),
    ])?;
    assert_eq!(
        scripted_steps(&seen, &mut |kept, number| {
            Ok::<_, String>(
                !(number == freed.number && kept.contains(&failed.number)
                    || number == blocked.number && kept.contains(&second.number)),
            )
        })?,
        [
            LineStep::TakeOut { pull: failed.number, reason: TakeOutReason::Failed },
            LineStep::Restack { pull: second.number, on: LineParent::Base },
            LineStep::Restack { pull: third.number, on: LineParent::After(second.number) },
            LineStep::Join { pull: freed.number, on: LineParent::After(third.number) },
            LineStep::Blocked { pull: blocked.number },
        ]
    );
    Ok(())
}

#[test]
fn removes_drafts_and_failed_feature_builds_before_attributing_integration_failures()
-> Result<(), String> {
    for (ready, feature_build, reason) in [
        (false, BuildState::Passed, TakeOutReason::NotReady),
        (true, BuildState::Failed, TakeOutReason::FeatureBuild),
        (true, BuildState::Cancelled, TakeOutReason::FeatureBuild),
    ] {
        let leaving = LinePull {
            ready,
            feature_build,
            queued: Some(queued(1, 100, 101, BuildState::Passed)?),
            ..pull(1)?
        };
        let healthy =
            LinePull { queued: Some(queued(2, 101, 102, BuildState::Failed)?), ..pull(2)? };
        let expected = [
            LineStep::TakeOut { pull: leaving.number, reason },
            LineStep::Restack { pull: healthy.number, on: LineParent::Base },
        ];
        assert_eq!(clean_steps(&observation(vec![leaving, healthy])?)?, expected);
    }
    Ok(())
}

#[test]
fn retries_failure_with_cyclic_parent_evidence_and_propagates_trial_errors() -> Result<(), String> {
    let cyclic = LinePull { queued: Some(queued(1, 101, 101, BuildState::Failed)?), ..pull(1)? };
    let expected = LineStep::Restack { pull: cyclic.number, on: LineParent::Base };
    let seen = observation(vec![cyclic])?;
    assert_eq!(clean_steps(&seen)?, [expected]);
    let mut failure = |_: &[PullRequestNumber], _| Err("Git failed".to_owned());
    assert_eq!(scripted_steps(&seen, &mut failure), Err("Git failed".to_owned()));
    let entrant = observation(vec![pull(2)?])?;
    assert_eq!(scripted_steps(&entrant, &mut failure), Err("Git failed".to_owned()));
    Ok(())
}

#[test]
fn chain_lands_only_while_every_earlier_merge_lands() -> Result<(), String> {
    use BuildState::{Cancelled, Failed, Missing, Passed, Running};

    let base = sha(100)?;
    let (first, second) = (sha(101)?, sha(102)?);
    let (one, two) = (pull(1)?.number, pull(2)?.number);

    let mut chain = LandingChain::new(&base);
    assert_eq!(chain.extend(one, &first, Passed, Passed, &sha(99)?), Extension::OffTip);
    let landed = chain.extend(one, &first, Passed, Passed, &base);
    assert!(matches!(landed, Extension::Lands(green)
        if green.number() == one && green.merge() == &first));
    assert_eq!(chain.extend(two, &second, Passed, Passed, &base), Extension::OffTip);
    let landed = chain.extend(two, &second, Passed, Passed, &first);
    assert!(matches!(landed, Extension::Lands(green)
        if green.number() == two && green.merge() == &second));
    chain.restack();
    assert_eq!(chain.extend(two, &first, Passed, Passed, &second), Extension::OffTip);

    for other in [Cancelled, Failed, Missing, Running] {
        for (feature, merge) in [(other, Passed), (Passed, other)] {
            let mut chain = LandingChain::new(&base);
            assert_eq!(chain.extend(one, &first, feature, merge, &base), Extension::Waits);
            assert_eq!(chain.extend(two, &second, Passed, Passed, &first), Extension::Waits);
        }
    }
    Ok(())
}

#[test]
fn equal_places_follow_pr_numbers_in_any_input_order() -> Result<(), String> {
    let mut pulls = Vec::new();
    for (number, parent, merge) in [(2, 100, 101), (9, 101, 102)] {
        let mut entry = pull(number)?;
        entry.queued = Some(queued(1, parent, merge, BuildState::Passed)?);
        pulls.push(entry);
    }
    let steps = clean_steps(&observation(pulls.clone())?)?;
    assert!(matches!(&steps[..], [LineStep::FastForward(two), LineStep::FastForward(nine)]
        if two.number().as_u32() == 2 && nine.number().as_u32() == 9));
    pulls.reverse();
    assert_eq!(clean_steps(&observation(pulls)?)?, steps);
    Ok(())
}

#[test]
fn nothing_lands_past_a_pr_that_must_be_restacked() -> Result<(), String> {
    let mut first = pull(1)?;
    first.queued = Some(queued(1, 99, 101, BuildState::Passed)?);
    let mut second = pull(2)?;
    second.queued = Some(queued(2, 100, 102, BuildState::Passed)?);
    let (one, two) = (first.number, second.number);
    assert_eq!(
        clean_steps(&observation(vec![first, second])?)?,
        [
            LineStep::Restack { pull: one, on: LineParent::Base },
            LineStep::Restack { pull: two, on: LineParent::After(one) },
        ]
    );
    Ok(())
}
