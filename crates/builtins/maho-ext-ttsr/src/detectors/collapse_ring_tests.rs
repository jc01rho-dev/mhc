//! senpi collapse-ring-differential: complete pipeline, preserving detector order and latch state.
use super::super::collapse_periods::tests::{
    periodic_stream, random_text, reference_update_short_periods,
};
use super::*;
use crate::stream_utils::{FixedRing, ScalarEntry};

fn reference_delta(
    state: &mut CollapseState,
    ring: &mut FixedRing<ScalarEntry>,
    delta: &[u16],
    context: &DetectorContext,
) -> Option<DetectorMatch> {
    if state.latched.is_some() {
        return state.latched.clone();
    }
    let watch_paragraphs = context.source != TtsrStreamSource::Tool;
    for entry in state.scanner.push(delta) {
        ring.push(entry.clone());
        let matched = update_dominant_run(&mut state.run, &entry)
            .or_else(|| update_whitespace_flood(&mut state.whitespace, &entry))
            .or_else(|| reference_update_short_periods(&mut state.periods, &entry, ring))
            .or_else(|| update_line_cycles(&mut state.lines, &entry))
            .or_else(|| {
                if watch_paragraphs {
                    update_paragraph_repeats(&mut state.paragraphs, &entry)
                } else {
                    None
                }
            })
            .or_else(|| {
                if watch_paragraphs {
                    update_near_duplicates(&mut state.near_duplicates, &entry)
                } else {
                    None
                }
            });
        if matched.is_some() {
            state.latched = matched.clone();
            state.latched_at = entry.start_offset + entry.width;
            return matched;
        }
    }
    None
}
fn assert_pipeline(chunks: &[&[u16]], source: TtsrStreamSource) {
    let context = DetectorContext {
        source,
        stream_key: "differential".into(),
        generation: 1,
    };
    let mut actual = create_collapse_state();
    let mut reference = create_collapse_state();
    let mut ring = FixedRing::new(TAIL_RING_CAPACITY);
    for delta in chunks
        .iter()
        .copied()
        .chain(std::iter::once(&[120_u16][..]))
    {
        assert_eq!(
            COLLAPSE_DETECTOR.check_delta(&mut actual, delta, &context),
            reference_delta(&mut reference, &mut ring, delta, &context)
        );
        assert_eq!(actual.latched_at, reference.latched_at);
        assert_eq!(actual.scanner.offset(), reference.scanner.offset());
        assert_eq!(
            actual.scanner.has_pending_surrogate(),
            reference.scanner.has_pending_surrogate()
        );
    }
}
fn assert_chunkings(input: &[u16]) {
    let mut state = 17_u32;
    let mut cursor = 0;
    let mut random = Vec::new();
    while cursor < input.len() {
        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let end = (cursor + 1 + ((state >> 16) as usize % 97)).min(input.len());
        random.push(&input[cursor..end]);
        cursor = end;
    }
    for source in [TtsrStreamSource::Text, TtsrStreamSource::Tool] {
        assert_pipeline(&[input], source);
        assert_pipeline(&input.chunks(1).collect::<Vec<_>>(), source);
        assert_pipeline(&random, source);
    }
}

#[test]
fn complete_pipeline_matches_string_comparison_across_scripts_and_chunks() {
    let mut streams = vec![
        random_text(11, 3000),
        random_text(12, 8000),
        "永远".repeat(300),
        "👨\u{200d}👩\u{200d}👧\u{200d}👦".repeat(80),
        "🏳\u{fe0f}\u{200d}🌈 ".repeat(150),
        "e\u{301}".repeat(300),
        "a\u{308}\u{323} ".repeat(160),
        "𝒜𝒝".repeat(200),
        "😀😁".repeat(200),
        "𠀀a".repeat(200),
        format!("// {}\n", "\\u2500".repeat(120)),
        "\\u043f\\u0440\\u0438\\u0432\\u0435\\u0442 ".repeat(60),
    ];
    streams.push(
        (0..80)
            .map(|i| format!("| item {i} | {} | value {} |\n", i * 17, i * 7))
            .collect(),
    );
    for stream in streams {
        assert_chunkings(&stream.encode_utf16().collect::<Vec<_>>());
    }
    // An unpaired high surrogate beside the valid pair must remain distinct.
    assert_chunkings(&[0xd83d, 120, 0xd83d, 0xde00].repeat(150));
}

#[test]
fn complete_pipeline_matches_for_every_period_and_stream_source() {
    for period in 1..=64 {
        for alphabet in ["etaoin shrdlu", "aé界😀😁𝒜 \u{301}\u{200d}\n", "-=*~#_|"] {
            let stream = periodic_stream(
                period,
                &alphabet.chars().collect::<Vec<_>>(),
                period as u32 * 31 + alphabet.len() as u32,
            );
            assert_chunkings(&stream.encode_utf16().collect::<Vec<_>>());
        }
    }
}

#[test]
fn complete_pipeline_matches_at_every_utf16_split_boundary() {
    for stream in [
        "👨\u{200d}👩\u{200d}👧\u{200d}👦".repeat(60),
        "e\u{301}".repeat(290),
        "😀😁".repeat(150),
        format!("{}{}", random_text(2, 200), "yes no ".repeat(70)),
        random_text(13, 400),
    ] {
        let units: Vec<_> = stream.encode_utf16().collect();
        for split in 0..=units.len() {
            assert_pipeline(&[&units[..split], &units[split..]], TtsrStreamSource::Text);
        }
    }
}
