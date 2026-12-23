use super::{ChunkEnd, StreamedOutput};
use crate::gemini::GeminiPartDto;

fn part(has_output: bool) -> GeminiPartDto {
    if has_output { GeminiPartDto::Text { text: "x".to_owned() } } else { GeminiPartDto::Other }
}

fn finish(chunks: &[ChunkEnd]) -> Option<Vec<GeminiPartDto>> {
    let mut stream = StreamedOutput::new();
    for chunk in chunks {
        stream.add_chunk(vec![part(chunk.has_output)], chunk.has_stop);
    }
    stream.finish()
}

/// Every stream of up to five chunks yields its parts if and only if `STOP` covers all output.
#[test]
fn only_covered_output_can_be_extracted() {
    let kinds = [(false, false), (false, true), (true, false), (true, true)]
        .map(|(has_output, has_stop)| ChunkEnd { has_output, has_stop });
    let mut streams: Vec<Vec<ChunkEnd>> = vec![Vec::new()];
    for start in 0..1_365 {
        let Some(stream) = streams.get(start).cloned() else { break };
        let covered = stream
            .iter()
            .rposition(|chunk| chunk.has_stop)
            .is_some_and(|stop| stream.iter().skip(stop + 1).all(|chunk| !chunk.has_output));
        let parts = stream.iter().map(|chunk| part(chunk.has_output)).collect();
        assert_eq!(finish(&stream), covered.then_some(parts), "{stream:?}");
        if stream.len() < 5 {
            streams.extend(kinds.iter().map(|kind| [stream.as_slice(), &[*kind]].concat()));
        }
    }
    assert_eq!(streams.len(), 1_365);
}

/// Output triggers reopening regardless of its position among non-output parts in a chunk.
#[test]
fn output_between_other_parts_requires_stop() {
    for place in 0..3 {
        for has_stop in [false, true] {
            let mut stream = StreamedOutput::new();
            stream.add_chunk(vec![part(true)], true);
            stream.add_chunk((0..3).map(|at| part(at == place)).collect(), has_stop);
            assert_eq!(stream.finish().is_some(), has_stop);
        }
    }
}
