//! Port of senpi `packages/coding-agent/src/core/compaction/chunks/chunk-log.ts`.

use super::chunk_core::{
    BudgetConfig, Chunk, Decision, Slots, Tagged, WorkItem, build_chunk, enforce,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const CHUNK_LOG_SCHEMA: &str = "senpi.compaction.chunk-log.v1";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChunkRecord {
    #[serde(flatten)]
    pub chunk: Chunk,
    pub text: String,
    pub offset: u64,
    pub length: u64,
    pub sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChunkLog {
    pub schema: String,
    pub next_seq: u64,
    pub chunks: Vec<ChunkRecord>,
    #[serde(default)]
    pub evicted: Vec<String>,
}

/// Coding-agent `hashText`: lowercase SHA-256 hex. Kept byte-identical to upstream logs.
pub fn hash_text(text: &str) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(text.as_bytes()))
}

fn tagged_line(item: &Tagged) -> String {
    format!("- {}", item.text)
}

fn decision_line(item: &Decision) -> String {
    format!(
        "- {}: {}{} (seq {})",
        item.key,
        item.resolved_decision(),
        item.why
            .as_deref()
            .filter(|why| !why.is_empty())
            .map(|why| format!(" ({why})"))
            .unwrap_or_default(),
        item.seq
    )
}

fn work_line(item: &WorkItem) -> String {
    format!("- {}", item.id)
}

fn todo_line(item: &WorkItem) -> String {
    format!(
        "- {}: {}",
        item.id,
        item.text.as_deref().unwrap_or(&item.id)
    )
}

pub fn render_chunk(chunk: &Chunk) -> String {
    let mut lines: Vec<String> = Vec::new();
    if !chunk.anchor.is_empty() {
        lines.push(format!(
            "<original-request>\n{}\n</original-request>",
            chunk.anchor
        ));
    }
    if !chunk.goal.is_empty() {
        lines.push(format!("## Goal\n{}", lines_for(&chunk.goal, tagged_line)));
    }
    if !chunk.decisions.is_empty() {
        lines.push(format!(
            "## Decisions\n{}",
            lines_for(&chunk.decisions, decision_line)
        ));
    }
    if !chunk.facts.is_empty() {
        lines.push(format!(
            "## Facts\n{}",
            lines_for(&chunk.facts, tagged_line)
        ));
    }
    if !chunk.done.is_empty() {
        lines.push(format!("## Done\n{}", lines_for(&chunk.done, work_line)));
    }
    if !chunk.todo.is_empty() {
        lines.push(format!("## Todo\n{}", lines_for(&chunk.todo, todo_line)));
    }
    if !chunk.forbidden.is_empty() {
        lines.push(format!(
            "## Forbidden\n{}",
            lines_for(&chunk.forbidden, tagged_line)
        ));
    }
    if !chunk.opaque.is_empty() {
        lines.push(format!(
            "## Opaque\n{}",
            chunk
                .opaque
                .iter()
                .map(|item| item.text.clone())
                .collect::<Vec<_>>()
                .join("\n")
        ));
    }
    if chunk.evicted > 0 {
        lines.push(format!(
            "Evicted by the size cap: {} items, kept in the session file.",
            chunk.evicted
        ));
    }
    lines.join("\n\n")
}

fn lines_for<T>(items: &[T], render: fn(&T) -> String) -> String {
    items.iter().map(render).collect::<Vec<_>>().join("\n")
}

pub fn render_log(log: &ChunkLog) -> String {
    log.chunks
        .iter()
        .map(|chunk| chunk.text.clone())
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// Adopt a pre-chunk-log summary without sending it through a model.
pub fn adopt_legacy_summary(summary: &str) -> ChunkLog {
    let chunk = build_chunk(
        1,
        Slots {
            opaque: vec![summary.to_owned()],
            ..Slots::default()
        },
        "",
    );
    // Legacy bytes are authoritative. Keep the original summary verbatim rather than wrapping it
    // in an Opaque heading; this preserves old-session compatibility and makes the first append a
    // true byte-for-byte prefix extension.
    let text = summary.to_owned();
    ChunkLog {
        schema: CHUNK_LOG_SCHEMA.to_owned(),
        next_seq: 2,
        chunks: vec![ChunkRecord {
            chunk,
            length: text.len() as u64,
            sha256: hash_text(&text),
            text,
            offset: 0,
        }],
        evicted: Vec::new(),
    }
}

pub fn create_chunk_log(slots: Slots, anchor: &str, seq: u64) -> ChunkLog {
    let chunk = build_chunk(seq, slots, anchor);
    let text = render_chunk(&chunk);
    ChunkLog {
        schema: CHUNK_LOG_SCHEMA.to_owned(),
        next_seq: seq + 1,
        chunks: vec![ChunkRecord {
            chunk,
            length: text.len() as u64,
            sha256: hash_text(&text),
            text,
            offset: 0,
        }],
        evicted: Vec::new(),
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FileOpsLists {
    pub read_files: Vec<String>,
    pub modified_files: Vec<String>,
}

pub fn append_chunk_log(
    previous: Option<&ChunkLog>,
    slots: Slots,
    anchor: &str,
    budget: &BudgetConfig,
    cost: &dyn Fn(&Chunk) -> u64,
    file_ops: Option<FileOpsLists>,
) -> ChunkLog {
    let seq = previous.map_or(1, |previous| previous.next_seq);
    let mut chunk = build_chunk(seq, slots, if previous.is_some() { "" } else { anchor });
    if let Some(file_ops) = file_ops {
        chunk.read_files = Some(file_ops.read_files);
        chunk.modified_files = Some(file_ops.modified_files);
    }
    let mut input: Vec<Chunk> = previous
        .map(|previous| previous.chunks.iter().map(|c| c.chunk.clone()).collect())
        .unwrap_or_default();
    input.push(chunk);
    let enforced = enforce(&input, budget, cost);
    let mut offset: u64 = 0;
    let chunks: Vec<ChunkRecord> = enforced
        .log
        .into_iter()
        .map(|item| {
            let prior = previous.and_then(|previous| {
                previous
                    .chunks
                    .iter()
                    .find(|candidate| candidate.chunk.seq == item.seq)
            });
            let same_shape = prior.is_some_and(|prior| prior.chunk == item);
            let text = match prior {
                Some(prior) if same_shape => prior.text.clone(),
                _ => render_chunk(&item),
            };
            let length = text.len() as u64;
            let sha256 = hash_text(&text);
            let record = ChunkRecord {
                chunk: item,
                text,
                offset,
                length,
                sha256,
            };
            offset += length + 2;
            record
        })
        .collect();
    let mut evicted = previous
        .map(|previous| previous.evicted.clone())
        .unwrap_or_default();
    evicted.extend(enforced.evicted);
    ChunkLog {
        schema: CHUNK_LOG_SCHEMA.to_owned(),
        next_seq: seq + 1,
        chunks,
        evicted,
    }
}

pub fn read_chunk_log(value: Option<&Value>, summary: &str) -> Option<ChunkLog> {
    let value = value?;
    let object = value.as_object()?;
    if object.get("schema").and_then(Value::as_str) != Some(CHUNK_LOG_SCHEMA) {
        return None;
    }
    if !object.get("chunks").is_some_and(Value::is_array) {
        return None;
    }
    let log: ChunkLog = serde_json::from_value(value.clone()).ok()?;
    if log.chunks.is_empty() || log.next_seq < 1 {
        return None;
    }
    let summary_bytes = summary.as_bytes();
    let mut offset: u64 = 0;
    let mut previous_seq: u64 = 0;
    let last_index = log.chunks.len() - 1;
    for (index, chunk) in log.chunks.iter().enumerate() {
        if chunk.chunk.seq <= previous_seq || chunk.chunk.lo > chunk.chunk.seq {
            return None;
        }
        if chunk.offset != offset {
            return None;
        }
        if hash_text(&chunk.text) != chunk.sha256 || chunk.length != chunk.text.len() as u64 {
            return None;
        }
        let text_bytes = chunk.text.as_bytes();
        let start = usize::try_from(offset).ok()?;
        let end = start.checked_add(text_bytes.len())?;
        if summary_bytes.get(start..end) != Some(text_bytes) {
            return None;
        }
        if index < last_index {
            if summary_bytes.get(end..end.checked_add(2)?) != Some(b"\n\n".as_slice()) {
                return None;
            }
            offset = (end + 2) as u64;
        } else {
            offset = end as u64;
        }
        previous_seq = chunk.chunk.seq;
    }
    if offset != summary_bytes.len() as u64 || log.next_seq <= previous_seq {
        return None;
    }
    Some(log)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compaction::chunks::chunk_core::{ChunkKind, SlotDecision, WorkInput};

    fn slots() -> Slots {
        Slots::default()
    }

    fn budget() -> BudgetConfig {
        BudgetConfig {
            max_live: 2,
            batch: 2,
            cap: 1000,
            low_water: 750,
        }
    }

    #[test]
    fn keeps_earlier_chunks_byte_identical_and_adopts_legacy_summaries_as_opaque() {
        let legacy = adopt_legacy_summary("old summary");
        let next = append_chunk_log(
            Some(&legacy),
            Slots {
                goal: vec!["new".into()],
                ..slots()
            },
            "",
            &budget(),
            &|_| 1,
            None,
        );
        assert_eq!(next.chunks[0].text, legacy.chunks[0].text);
        assert_eq!(next.chunks[1].chunk.goal[0].text, "new");
        assert_eq!(
            render_log(&next),
            next.chunks
                .iter()
                .map(|chunk| chunk.text.clone())
                .collect::<Vec<_>>()
                .join("\n\n")
        );
        assert_eq!(
            read_chunk_log(
                Some(&serde_json::to_value(&next).expect("json")),
                &render_log(&next)
            ),
            Some(next)
        );
    }

    #[test]
    fn append_rolls_up_and_reconciles_newer_decisions_and_done_items() {
        let one = append_chunk_log(
            None,
            Slots {
                decisions: vec![SlotDecision {
                    key: "mode".into(),
                    decision: Some("old".into()),
                    ..SlotDecision::default()
                }],
                todo: vec![WorkInput::id("t1")],
                ..slots()
            },
            "",
            &budget(),
            &|_| 1,
            None,
        );
        let two = append_chunk_log(
            Some(&one),
            Slots {
                decisions: vec![SlotDecision {
                    key: "mode".into(),
                    decision: Some("new".into()),
                    ..SlotDecision::default()
                }],
                done: vec![WorkInput::id("t1")],
                ..slots()
            },
            "",
            &budget(),
            &|_| 1,
            None,
        );
        let three = append_chunk_log(
            Some(&two),
            Slots {
                goal: vec!["third".into()],
                ..slots()
            },
            "",
            &budget(),
            &|_| 1,
            None,
        );
        let head = &three.chunks[0].chunk;
        assert_eq!(head.kind, ChunkKind::Rollup);
        assert_eq!(head.decisions[0].resolved_decision(), "new");
        assert!(head.todo.is_empty());
        assert_eq!(head.done[0].id, "t1");
    }

    #[test]
    fn read_chunk_log_rejects_tampered_or_truncated_logs() {
        let log = create_chunk_log(
            Slots {
                goal: vec!["goal".into()],
                ..slots()
            },
            "anchor",
            1,
        );
        let summary = render_log(&log);
        let value = serde_json::to_value(&log).expect("json");
        assert!(read_chunk_log(Some(&value), &summary).is_some());
        assert!(read_chunk_log(None, &summary).is_none());
        assert!(read_chunk_log(Some(&value), "different summary").is_none());
        let mut wrong_schema = value.clone();
        wrong_schema["schema"] = serde_json::json!("other");
        assert!(read_chunk_log(Some(&wrong_schema), &summary).is_none());
        let mut wrong_hash = value.clone();
        wrong_hash["chunks"][0]["sha256"] = serde_json::json!("00");
        assert!(read_chunk_log(Some(&wrong_hash), &summary).is_none());
        let mut wrong_offset = value.clone();
        wrong_offset["chunks"][0]["offset"] = serde_json::json!(1);
        assert!(read_chunk_log(Some(&wrong_offset), &summary).is_none());
        let mut empty = value;
        empty["chunks"] = serde_json::json!([]);
        assert!(read_chunk_log(Some(&empty), &summary).is_none());
    }

    #[test]
    fn append_records_file_lists_on_the_new_chunk_only() {
        let first = append_chunk_log(
            None,
            slots(),
            "anchor",
            &BudgetConfig {
                max_live: 8,
                batch: 5,
                cap: 100_000,
                low_water: 75_000,
            },
            &|_| 1,
            Some(FileOpsLists {
                read_files: vec!["a.rs".into()],
                modified_files: vec![],
            }),
        );
        let second = append_chunk_log(
            Some(&first),
            slots(),
            "anchor",
            &BudgetConfig {
                max_live: 8,
                batch: 5,
                cap: 100_000,
                low_water: 75_000,
            },
            &|_| 1,
            None,
        );
        assert_eq!(
            first.chunks[0].chunk.read_files.as_deref(),
            Some(["a.rs".to_string()].as_slice())
        );
        assert_eq!(
            second.chunks[0].chunk.read_files,
            first.chunks[0].chunk.read_files
        );
        assert_eq!(second.chunks[1].chunk.read_files, None);
        assert_eq!(second.next_seq, 3);
    }

    #[test]
    fn rendering_covers_all_six_slots_and_the_tombstone() {
        let log = create_chunk_log(
            Slots {
                goal: vec!["goal line".into()],
                decisions: vec![SlotDecision {
                    key: "k".into(),
                    decision: Some("pick".into()),
                    why: Some("why".into()),
                    ..SlotDecision::default()
                }],
                facts: vec!["`fact`".into()],
                done: vec![WorkInput::id("t1")],
                todo: vec![WorkInput::with_text("t2", "continue")],
                forbidden: vec!["never".into()],
                opaque: vec!["raw".into()],
            },
            "request",
            3,
        );
        let chunk = &log.chunks[0].chunk;
        let text = render_chunk(chunk);
        assert!(text.contains("<original-request>\nrequest\n</original-request>"));
        assert!(text.contains("## Goal\n- goal line"));
        assert!(text.contains("## Decisions\n- k: pick (why) (seq 3)"));
        assert!(text.contains("## Facts\n- `fact`"));
        assert!(text.contains("## Done\n- t1"));
        assert!(text.contains("## Todo\n- t2: continue"));
        assert!(text.contains("## Forbidden\n- never"));
        assert!(text.contains("## Opaque\nraw"));
        assert_eq!(chunk.kind, ChunkKind::Plain);
    }
    #[test]
    fn hash_text_matches_the_coding_agent_sha256_format() {
        assert_eq!(
            hash_text("abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let log = adopt_legacy_summary("legacy summary");
        assert_eq!(log.chunks[0].length, "legacy summary".len() as u64);
        assert_eq!(log.chunks[0].sha256, hash_text("legacy summary"));
    }
}
