use symbiote_event_log::EventId;

use super::{ScopeRevision, SessionRevision};
use crate::domain::{INITIAL_REVISION_ID, RevisionId};

#[test]
fn a_session_revision_only_moves_up_and_names_its_splice() {
    let checked = (|| -> Option<()> {
        let event = |seq| EventId::try_new(1, seq).ok();
        let [first, second, third] = [event(1)?, event(2)?, event(3)?];
        let [two, three, nine] = [
            RevisionId::const_new::<2>(),
            RevisionId::const_new::<3>(),
            RevisionId::const_new::<9>(),
        ];
        let start = SessionRevision::Start(INITIAL_REVISION_ID);
        assert_eq!(start.cite(vec![first]), [first]);
        assert_eq!(start.advance(INITIAL_REVISION_ID, first), None);

        let moved = SessionRevision::Spliced(start.advance(three, second)?);
        assert_eq!(moved.newest(), three);
        assert_eq!(moved.cite(vec![first]), [first, second]);
        assert_eq!(moved.advance(two, third), None);
        assert_eq!(moved.advance(three, third), None);

        let again = SessionRevision::Spliced(moved.advance(nine, third)?);
        assert_eq!(again.newest(), nine);
        assert_eq!(again.cite(vec![first]), [first, third]);
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn a_splice_cites_the_readers_since_the_last_change_of_its_scope() {
    let checked = (|| -> Option<()> {
        let event = |seq| EventId::try_new(1, seq).ok();
        let [start, source, other, late, early] =
            [event(1)?, event(2)?, event(3)?, event(5)?, event(4)?];
        let mut scope = ScopeRevision::start(start);
        scope.add_reader(late);
        scope.add_reader(early);
        let before = SessionRevision::Start(INITIAL_REVISION_ID);
        assert_eq!(scope.splice_causes(source, before), [source, start, early, late]);
        let admitted = before.advance(RevisionId::const_new::<7>(), other)?;
        let session = SessionRevision::Spliced(admitted);
        assert_eq!(scope.splice_causes(source, session), [source, start, other, early, late]);

        let mut next = ScopeRevision::spliced(admitted);
        assert_eq!((next.id(), next.changed_by()), (RevisionId::const_new::<7>(), other));
        assert_eq!(next.splice_causes(source, before), [source, other]);
        let fresh = event(6)?;
        next.add_reader(fresh);
        assert_eq!(next.splice_causes(source, session), [source, other, other, fresh]);
        Some(())
    })();
    assert_eq!(checked, Some(()));
}
