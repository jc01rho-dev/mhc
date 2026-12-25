use std::path::{Path, PathBuf};

use super::{Damage, FOOTER_BYTES, SegmentInput, SegmentWriter, TextSegment};
use crate::recall::bm25::sha1_digest;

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

#[test]
fn an_index_pointing_outside_its_texts_is_no_segment() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = written(dir.path());
    let bytes = std::fs::read(&path).expect("segment");
    let footer = bytes.len() - FOOTER_BYTES as usize;
    let at = u64::from_le_bytes(bytes[footer..footer + 8].try_into().expect("offset"));
    let texts = &bytes[..at as usize];
    let mut index: serde_json::Value =
        serde_json::from_slice(&bytes[texts.len()..footer]).expect("index");
    // The note's text offset, under a digest that vouches for it.
    index["rows"][1][3] = serde_json::json!(u64::MAX);
    let index = serde_json::to_vec(&index).expect("encode");
    let mut altered = texts.to_vec();
    altered.extend_from_slice(&index);
    altered.extend_from_slice(&at.to_le_bytes());
    altered.extend_from_slice(&(index.len() as u64).to_le_bytes());
    altered.extend_from_slice(&sha1_digest(&index));
    altered.extend_from_slice(&[0; 4]);
    std::fs::write(&path, altered).expect("alter");

    let (_, segment) = TextSegment::open(&path, FINGERPRINT).expect("open");

    assert!(segment.is_none());
}
