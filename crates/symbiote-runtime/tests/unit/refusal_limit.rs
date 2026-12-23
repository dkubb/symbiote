use super::*;

#[test]
fn refusal_limit_round_trips_closed_set_and_serde_json() {
    assert_eq!(RefusalLimit::members(), &[RefusalLimit::Job, RefusalLimit::Log]);
    for &limit in RefusalLimit::members() {
        assert_eq!(RefusalLimit::parse(limit.as_str()), Ok(limit));
        assert_eq!(limit.to_string(), limit.as_str());
        #[cfg(feature = "serde")]
        {
            let encoded = serde_json::to_string(&limit).ok();
            assert_eq!(
                encoded.and_then(|json| serde_json::from_str::<RefusalLimit>(&json).ok()),
                Some(limit)
            );
        }
    }
    assert!(RefusalLimit::parse("unknown_limit").is_err());
    #[cfg(feature = "serde")]
    {
        assert!(serde_json::from_str::<RefusalLimit>("\"unknown_limit\"").is_err());
        assert!(serde_json::from_str::<RefusalLimit>("123").is_err());
    }
}

#[test]
fn refusal_room_classifies_free_last_and_full_boundaries() {
    assert_eq!(refusal_room(0, 0, 10), RefusalRoom::Free);
    assert_eq!(refusal_room(30, 8, 10), RefusalRoom::Free);
    assert_eq!(refusal_room(31, 0, 10), RefusalRoom::Last(RefusalLimit::Job));
    assert_eq!(refusal_room(31, 9, 10), RefusalRoom::Last(RefusalLimit::Job));
    assert_eq!(refusal_room(0, 9, 10), RefusalRoom::Last(RefusalLimit::Log));
    assert_eq!(refusal_room(32, 0, 10), RefusalRoom::Full(RefusalLimit::Job));
    assert_eq!(refusal_room(32, 10, 10), RefusalRoom::Full(RefusalLimit::Job));
    assert_eq!(refusal_room(0, 10, 10), RefusalRoom::Full(RefusalLimit::Log));
    assert_eq!(refusal_room(0, 0, 0), RefusalRoom::Full(RefusalLimit::Log));
}

#[test]
fn describe_marks_only_last_slot_refusals() {
    assert_eq!(RefusalRoom::Free.describe(&"bad"), "bad");
    assert_eq!(RefusalRoom::Full(RefusalLimit::Job).describe(&"bad"), "bad");
    assert_eq!(RefusalRoom::Full(RefusalLimit::Log).describe(&"bad"), "bad");
    let job_last = RefusalRoom::Last(RefusalLimit::Job).describe(&"bad");
    assert!(job_last.contains("32"));
    assert!(job_last.ends_with(": bad"));
    let log_last = RefusalRoom::Last(RefusalLimit::Log).describe(&"bad");
    assert!(log_last.contains("last refusal"));
    assert!(log_last.ends_with(": bad"));
}
