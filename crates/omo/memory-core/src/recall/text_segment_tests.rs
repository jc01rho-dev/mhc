use std::path::{Path, PathBuf};

use super::{Damage, SegmentInput, SegmentWriter, TextSegment};

const FINGERPRINT: &str = "test";
const INVALID: &str = "1111";
const NOTE: &str = "2222";

/// One segment holding an invalid blob, which has no text, followed by a note.
fn written(dir: &Path) -> PathBuf {
    let mut writer = SegmentWriter::create(dir, FINGERPRINT).expect("writer");
    writer
        .add(SegmentInput::new(INVALID.to_string(), None))
        .expect("invalid");
    writer
        .add(SegmentInput::new(NOTE.to_string(), Some(("d", "body"))))
        .expect("note");
    writer.finish().expect("finish");
    std::fs::read_dir(dir)
        .expect("dir")
        .next()
        .expect("segment")
        .expect("entry")
        .path()
}

#[test]
fn a_blob_without_text_does_not_vouch_for_the_note_behind_it() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = written(dir.path());
    let mut bytes = std::fs::read(&path).expect("segment");
    // The note's normalized text follows the header; the index stays valid.
    bytes[8] = b'x';
    std::fs::write(&path, bytes).expect("alter");
    let (_, segment) = TextSegment::open(&path, FINGERPRINT).expect("open");
    let segment = segment.expect("segment");

    segment
        .input(&segment.entries[INVALID])
        .expect("no text to check");
    let carried = segment.input(&segment.entries[NOTE]);

    assert!(carried.is_err());
    assert_eq!(segment.damage(), Some(Damage::Changed));
}
