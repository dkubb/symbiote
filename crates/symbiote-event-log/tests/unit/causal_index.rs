use super::{CausalIndex, CauseRefusal, ResolvedCauses};
use crate::EventId;

fn accept(
    index: &mut CausalIndex,
    position: usize,
    id: EventId,
    causes: &[EventId],
) -> Result<u16, CauseRefusal> {
    let resolved = index.resolve(id, causes)?;
    let depth = ResolvedCauses::depth(&resolved).as_u16();
    index.insert(position, resolved);
    Ok(depth)
}

#[test]
fn every_declared_cause_contributes_its_clock_and_depth() -> Result<(), Box<dyn std::error::Error>>
{
    let (a1, b1) = (EventId::try_new(1, 1)?, EventId::try_new(2, 1)?);
    let (c1, d1) = (EventId::try_new(3, 1)?, EventId::try_new(4, 1)?);
    let mut index = CausalIndex::new();
    assert_eq!(index.position(a1), None);
    assert_eq!(accept(&mut index, 0, a1, &[]), Ok(0));
    assert_eq!(accept(&mut index, 1, b1, &[a1]), Ok(1));
    assert_eq!(accept(&mut index, 2, d1, &[]), Ok(0));
    assert_eq!([a1, b1, d1].map(|id| index.position(id)), [Some(0), Some(1), Some(2)]);

    // The deepest cause counts in either order, and both separate histories survive.
    for causes in [[b1, d1], [d1, b1]] {
        let mut branch = index.clone();
        assert_eq!(branch, index);
        assert_eq!(accept(&mut branch, 3, c1, &causes), Ok(2));
        for ancestor in [a1, b1, c1, d1] {
            let refused = accept(&mut branch, 4, ancestor, &[c1]);
            assert_eq!(refused, Err(CauseRefusal::NonMonotonic(ancestor)));
        }
        assert_eq!(accept(&mut branch, 4, EventId::try_new(4, 2)?, &[c1]), Ok(3));
    }
    Ok(())
}

#[test]
fn the_first_bad_cause_decides_the_refusal() -> Result<(), Box<dyn std::error::Error>> {
    let (a1, a2) = (EventId::try_new(1, 1)?, EventId::try_new(1, 2)?);
    let missing = EventId::try_new(9, 9)?;
    let mut index = CausalIndex::new();
    assert_eq!(accept(&mut index, 0, a2, &[]), Ok(0));
    let untouched = index.clone();

    assert_eq!(accept(&mut index, 1, a1, &[a2, missing]), Err(CauseRefusal::NonMonotonic(a2)));
    assert_eq!(accept(&mut index, 1, a1, &[missing, a2]), Err(CauseRefusal::Missing(missing)));
    assert_eq!(index, untouched);
    Ok(())
}
