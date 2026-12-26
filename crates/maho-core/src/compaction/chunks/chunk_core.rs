//! Port of senpi `packages/coding-agent/src/core/compaction/chunks/chunk-core.ts`.
//!
//! Pure, dependency-light implementation of the append-only compaction chunk log: six tagged
//! slots, bounded rollup, id-based done/todo reconciliation, and cap eviction with a visible
//! tombstone count. Text is stored verbatim; nothing is paraphrased or merged.

use serde::{Deserialize, Serialize};

pub const DEFAULT_ANCHOR_MAX_BYTES: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ChunkKind {
    Model,
    Plain,
    Rollup,
}

/// A verbatim string plus the chunk sequence number it was first recorded under.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tagged {
    pub text: String,
    pub seq: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Decision {
    pub key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
    /// Deprecated compatibility alias for older logs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    pub seq: u64,
}

impl Decision {
    /// `decision ?? value ?? ""` from the reference renderer.
    pub fn resolved_decision(&self) -> &str {
        self.decision
            .as_deref()
            .or(self.value.as_deref())
            .unwrap_or("")
    }
}

/// A unit of work, identified by a code-assigned id so Done can cancel Todo without text matching.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkItem {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    pub seq: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Chunk {
    /// Highest sequence number this chunk covers. Unique and strictly increasing by position.
    pub seq: u64,
    /// Lowest sequence number this chunk covers. Equals `seq` unless the chunk is a rollup.
    pub lo: u64,
    pub kind: ChunkKind,
    /// Verbatim slice of the user's opening request. Non-empty on the head chunk only.
    #[serde(default)]
    pub anchor: String,
    #[serde(default)]
    pub goal: Vec<Tagged>,
    #[serde(default)]
    pub decisions: Vec<Decision>,
    #[serde(default)]
    pub facts: Vec<Tagged>,
    #[serde(default)]
    pub done: Vec<WorkItem>,
    #[serde(default)]
    pub todo: Vec<WorkItem>,
    #[serde(default)]
    pub forbidden: Vec<Tagged>,
    /// Body of a chunk whose model output failed validation twice, kept verbatim.
    #[serde(default)]
    pub opaque: Vec<Tagged>,
    /// Visible tombstone: how many items the budget cap evicted from this chunk.
    #[serde(default)]
    pub evicted: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_files: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modified_files: Option<Vec<String>>,
}

/// One validated model answer: the six slots, plus raw text when validation fell back to plain text.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Slots {
    pub goal: Vec<String>,
    pub decisions: Vec<SlotDecision>,
    pub facts: Vec<String>,
    pub done: Vec<WorkInput>,
    pub todo: Vec<WorkInput>,
    pub forbidden: Vec<String>,
    pub opaque: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct SlotDecision {
    pub key: String,
    pub decision: Option<String>,
    pub why: Option<String>,
    pub value: Option<String>,
}

/// A normalized work input. The parser assigns ids, so every entry carries one here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkInput {
    pub id: String,
    pub text: Option<String>,
}

impl WorkInput {
    pub fn id(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            text: None,
        }
    }

    pub fn with_text(id: impl Into<String>, text: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            text: Some(text.into()),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BudgetConfig {
    /// More live chunks than this rolls the oldest `batch` into one.
    pub max_live: usize,
    pub batch: usize,
    /// Hard cap on the whole summary: floor(0.60 * contextWindow) in the product.
    pub cap: u64,
    /// Where eviction stops once the cap forced it, so the next append does not evict again.
    pub low_water: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Enforced {
    pub log: Vec<Chunk>,
    /// Items removed by the cap, one ledger line each. Persisted with the compaction entry.
    pub evicted: Vec<String>,
}

/// Truncate by UTF-8 bytes without splitting a code point, with a visible omission marker.
pub fn truncate_utf8(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    let marker = "… [truncated]";
    let budget = max_bytes.saturating_sub(marker.len());
    let mut end = budget.min(text.len());
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    let mut result = text[..end].to_owned();
    result.push_str(marker);
    result
}

fn tagged(text: String, seq: u64) -> Tagged {
    Tagged { text, seq }
}

fn work(input: WorkInput, seq: u64) -> WorkItem {
    WorkItem {
        id: input.id,
        text: input.text,
        seq,
    }
}

pub fn build_chunk(seq: u64, slots: Slots, anchor: &str) -> Chunk {
    let kind = if slots.opaque.is_empty() {
        ChunkKind::Model
    } else {
        ChunkKind::Plain
    };
    let done: Vec<WorkItem> = slots.done.into_iter().map(|item| work(item, seq)).collect();
    let todo: Vec<WorkItem> = slots
        .todo
        .into_iter()
        .filter(|item| !done.iter().any(|done| done.id == item.id))
        .map(|item| work(item, seq))
        .collect();
    Chunk {
        seq,
        lo: seq,
        kind,
        anchor: anchor.to_owned(),
        goal: slots
            .goal
            .into_iter()
            .map(|text| tagged(text, seq))
            .collect(),
        decisions: slots
            .decisions
            .into_iter()
            .map(|decision| {
                let decided = decision.decision.or(decision.value).unwrap_or_default();
                Decision {
                    key: decision.key,
                    decision: Some(decided),
                    why: decision.why,
                    value: None,
                    seq,
                }
            })
            .collect(),
        facts: slots
            .facts
            .into_iter()
            .map(|text| tagged(text, seq))
            .collect(),
        done,
        todo,
        forbidden: slots
            .forbidden
            .into_iter()
            .map(|text| tagged(text, seq))
            .collect(),
        opaque: slots
            .opaque
            .into_iter()
            .map(|text| tagged(text, seq))
            .collect(),
        evicted: 0,
        read_files: None,
        modified_files: None,
    }
}

/// Exact-text union. A repeated string keeps its newest occurrence; nothing is paraphrased or merged.
fn union_by_text(items: &[Tagged]) -> Vec<Tagged> {
    items
        .iter()
        .enumerate()
        .filter(|(index, item)| {
            !items
                .iter()
                .skip(index + 1)
                .any(|other| other.text == item.text)
        })
        .map(|(_, item)| item.clone())
        .collect()
}

/// Newer supersedes older: one decision per key, the one with the highest sequence number.
fn newest_per_key(decisions: &[Decision]) -> Vec<Decision> {
    decisions
        .iter()
        .enumerate()
        .filter(|(index, decision)| {
            !decisions
                .iter()
                .skip(index + 1)
                .any(|other| other.key == decision.key)
        })
        .map(|(_, decision)| decision.clone())
        .collect()
}

fn newest(items: &[WorkItem], id: &str) -> u64 {
    items
        .iter()
        .filter(|item| item.id == id)
        .map(|item| item.seq)
        .max()
        .unwrap_or(0)
}

/// The newest description of `id`; an id-only mention does not erase an older one.
fn latest_text(items: &[WorkItem], id: &str) -> Option<String> {
    items
        .iter()
        .filter(|item| item.id == id && item.text.is_some())
        .max_by_key(|item| item.seq)
        .and_then(|item| item.text.clone())
}

/// Done removes Todo: an id ends in the state of its newest mention, and Done wins a tie. Upstream drops the
/// description here, which left every open item of a rolled-up log as a bare id.
fn reconcile(done: &[WorkItem], todo: &[WorkItem]) -> (Vec<WorkItem>, Vec<WorkItem>) {
    let mut ids: Vec<&str> = Vec::new();
    for item in done.iter().chain(todo) {
        if !ids.contains(&item.id.as_str()) {
            ids.push(&item.id);
        }
    }
    let settled: Vec<(&str, u64, u64)> = ids
        .into_iter()
        .map(|id| (id, newest(done, id), newest(todo, id)))
        .collect();
    let mut finished: Vec<WorkItem> = settled
        .iter()
        .filter(|(_, done_seq, todo_seq)| done_seq >= todo_seq)
        .map(|(id, done_seq, _)| WorkItem {
            id: (*id).to_owned(),
            text: latest_text(done, id).or_else(|| latest_text(todo, id)),
            seq: *done_seq,
        })
        .collect();
    finished.sort_by_key(|item| item.seq);
    let mut open: Vec<WorkItem> = settled
        .iter()
        .filter(|(_, done_seq, todo_seq)| done_seq < todo_seq)
        .map(|(id, _, todo_seq)| WorkItem {
            id: (*id).to_owned(),
            text: latest_text(todo, id),
            seq: *todo_seq,
        })
        .collect();
    open.sort_by_key(|item| item.seq);
    (finished, open)
}

/// Merge consecutive chunks without a model call. Lossless for Goal, Facts, Forbidden and opaque text.
pub fn rollup(batch: &[Chunk]) -> Option<Chunk> {
    let first = batch.first()?;
    let last = batch.last()?;
    let done: Vec<WorkItem> = batch.iter().flat_map(|chunk| chunk.done.clone()).collect();
    let todo: Vec<WorkItem> = batch.iter().flat_map(|chunk| chunk.todo.clone()).collect();
    let (done, todo) = reconcile(&done, &todo);
    let goals: Vec<Tagged> = batch.iter().flat_map(|chunk| chunk.goal.clone()).collect();
    let facts: Vec<Tagged> = batch.iter().flat_map(|chunk| chunk.facts.clone()).collect();
    let forbidden: Vec<Tagged> = batch
        .iter()
        .flat_map(|chunk| chunk.forbidden.clone())
        .collect();
    let decisions: Vec<Decision> = batch
        .iter()
        .flat_map(|chunk| chunk.decisions.clone())
        .collect();
    Some(Chunk {
        seq: last.seq,
        lo: first.lo,
        kind: ChunkKind::Rollup,
        anchor: first.anchor.clone(),
        goal: union_by_text(&goals),
        decisions: newest_per_key(&decisions),
        facts: union_by_text(&facts),
        done,
        todo,
        forbidden: union_by_text(&forbidden),
        opaque: batch
            .iter()
            .flat_map(|chunk| chunk.opaque.clone())
            .collect(),
        evicted: batch.iter().map(|chunk| chunk.evicted).sum(),
        read_files: None,
        modified_files: None,
    })
}

/// The decision a reader must follow for `key`: the newest one anywhere in the log.
pub fn decision_for(log: &[Chunk], key: &str) -> Option<Decision> {
    let decisions: Vec<Decision> = log
        .iter()
        .flat_map(|chunk| chunk.decisions.clone())
        .collect();
    newest_per_key(&decisions)
        .into_iter()
        .find(|decision| decision.key == key)
}

/// Open and finished work across the whole log, after Done-removes-Todo.
pub fn resolve_work(log: &[Chunk]) -> (Vec<WorkItem>, Vec<WorkItem>) {
    let done: Vec<WorkItem> = log.iter().flat_map(|chunk| chunk.done.clone()).collect();
    let todo: Vec<WorkItem> = log.iter().flat_map(|chunk| chunk.todo.clone()).collect();
    reconcile(&done, &todo)
}

/// Eviction order under the hard cap. Forbidden goes last and only when nothing else is left; the anchor never goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EvictableSlot {
    Done,
    Opaque,
    Facts,
    Decisions,
    Goal,
    Todo,
    Forbidden,
}

const EVICTION_ORDER: [EvictableSlot; 6] = [
    EvictableSlot::Done,
    EvictableSlot::Opaque,
    EvictableSlot::Facts,
    EvictableSlot::Decisions,
    EvictableSlot::Goal,
    EvictableSlot::Todo,
];

fn slot_is_empty(head: &Chunk, slot: EvictableSlot) -> bool {
    match slot {
        EvictableSlot::Done => head.done.is_empty(),
        EvictableSlot::Opaque => head.opaque.is_empty(),
        EvictableSlot::Facts => head.facts.is_empty(),
        EvictableSlot::Decisions => head.decisions.is_empty(),
        EvictableSlot::Goal => head.goal.is_empty(),
        EvictableSlot::Todo => head.todo.is_empty(),
        EvictableSlot::Forbidden => head.forbidden.is_empty(),
    }
}

fn pick_victim(head: &Chunk, allow_forbidden: bool) -> Option<EvictableSlot> {
    if let Some(slot) = EVICTION_ORDER
        .iter()
        .copied()
        .find(|slot| !slot_is_empty(head, *slot))
    {
        return Some(slot);
    }
    (allow_forbidden && !head.forbidden.is_empty()).then_some(EvictableSlot::Forbidden)
}

fn tagged_label(item: &Tagged) -> String {
    item.text.clone()
}

fn decision_label(item: &Decision) -> String {
    format!(
        "{}={}{}",
        item.key,
        item.resolved_decision(),
        item.why
            .as_deref()
            .filter(|why| !why.is_empty())
            .map(|why| format!(" ({why})"))
            .unwrap_or_default()
    )
}

fn work_label(item: &WorkItem) -> String {
    item.text.clone().unwrap_or_else(|| item.id.clone())
}

fn remove_first<T>(items: &mut Vec<T>) -> Option<T> {
    if items.is_empty() {
        None
    } else {
        Some(items.remove(0))
    }
}

/// Remove the oldest item of `slot` and return its ledger line. Lists are kept in ascending seq order.
fn evict_oldest(mut head: Chunk, slot: EvictableSlot) -> Option<(Chunk, String)> {
    let line = match slot {
        EvictableSlot::Done => {
            let victim = remove_first(&mut head.done)?;
            format!("done:{}@{}", work_label(&victim), victim.seq)
        }
        EvictableSlot::Opaque => {
            let victim = remove_first(&mut head.opaque)?;
            format!("opaque:{}@{}", tagged_label(&victim), victim.seq)
        }
        EvictableSlot::Facts => {
            let victim = remove_first(&mut head.facts)?;
            format!("facts:{}@{}", tagged_label(&victim), victim.seq)
        }
        EvictableSlot::Decisions => {
            let victim = remove_first(&mut head.decisions)?;
            format!("decisions:{}@{}", decision_label(&victim), victim.seq)
        }
        EvictableSlot::Goal => {
            let victim = remove_first(&mut head.goal)?;
            format!("goal:{}@{}", tagged_label(&victim), victim.seq)
        }
        EvictableSlot::Todo => {
            let victim = remove_first(&mut head.todo)?;
            format!("todo:{}@{}", work_label(&victim), victim.seq)
        }
        EvictableSlot::Forbidden => {
            let victim = remove_first(&mut head.forbidden)?;
            format!("forbidden:{}@{}", tagged_label(&victim), victim.seq)
        }
    };
    head.evicted += 1;
    Some((head, line))
}

/// Bring a log that just received one appended chunk back inside its bounds, in code only.
///
/// 1. Too many live chunks: roll the oldest `batch` into one. Nothing is lost.
/// 2. Over the hard cap: roll everything into one chunk (still nothing lost), then evict oldest-first
///    until the cap holds, and on down to `low_water` so the next append does not evict again.
///
/// A log already inside its bounds comes back unchanged, which is what makes replay idempotent.
pub fn enforce(log: &[Chunk], config: &BudgetConfig, cost: &dyn Fn(&Chunk) -> u64) -> Enforced {
    let mut out: Vec<Chunk> = log.to_vec();
    let mut evicted: Vec<String> = Vec::new();
    let total = |chunks: &[Chunk]| -> u64 { chunks.iter().map(cost).sum() };
    let evict = |out: &mut Vec<Chunk>, evicted: &mut Vec<String>, allow_forbidden: bool| -> bool {
        let Some(head) = out.first().cloned() else {
            return false;
        };
        let Some(slot) = pick_victim(&head, allow_forbidden) else {
            return false;
        };
        let Some((head, line)) = evict_oldest(head, slot) else {
            return false;
        };
        out[0] = head;
        evicted.push(line);
        true
    };

    if out.len() > config.max_live {
        let end = config.batch.min(out.len());
        if let Some(rolled) = rollup(&out[..end]) {
            out = std::iter::once(rolled)
                .chain(out[end..].iter().cloned())
                .collect();
        }
    }
    if total(&out) <= config.cap {
        return Enforced { log: out, evicted };
    }

    if let Some(rolled) = rollup(&out) {
        out = vec![rolled];
    }
    if total(&out) <= config.cap {
        return Enforced { log: out, evicted };
    }
    while total(&out) > config.cap && evict(&mut out, &mut evicted, true) {}
    while total(&out) > config.low_water && evict(&mut out, &mut evicted, false) {}
    Enforced { log: out, evicted }
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn done_wins_over_todo_in_the_same_chunk() {
        let chunk = build_chunk(
            1,
            Slots {
                done: vec![WorkInput::id("t1")],
                todo: vec![WorkInput::id("t1"), WorkInput::with_text("t2", "open")],
                ..slots()
            },
            "",
        );
        assert_eq!(chunk.done.len(), 1);
        assert_eq!(chunk.todo.len(), 1);
        assert_eq!(chunk.todo[0].id, "t2");
        assert_eq!(chunk.todo[0].text.as_deref(), Some("open"));
        assert_eq!(chunk.kind, ChunkKind::Model);
    }

    #[test]
    fn opaque_slots_make_a_plain_chunk() {
        let chunk = build_chunk(
            1,
            Slots {
                opaque: vec!["raw answer".into()],
                ..slots()
            },
            "",
        );
        assert_eq!(chunk.kind, ChunkKind::Plain);
        assert_eq!(chunk.opaque[0].text, "raw answer");
    }

    #[test]
    fn rollup_keeps_newest_decisions_and_reconciles_work() {
        let one = build_chunk(
            1,
            Slots {
                decisions: vec![SlotDecision {
                    key: "mode".into(),
                    decision: Some("old".into()),
                    ..SlotDecision::default()
                }],
                todo: vec![WorkInput::id("t1")],
                ..slots()
            },
            "anchor",
        );
        let two = build_chunk(
            2,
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
        );
        let rolled = rollup(&[one, two]).expect("rollup of non-empty batch");
        assert_eq!(rolled.kind, ChunkKind::Rollup);
        assert_eq!(rolled.seq, 2);
        assert_eq!(rolled.lo, 1);
        assert_eq!(rolled.anchor, "anchor");
        assert_eq!(rolled.decisions.len(), 1);
        assert_eq!(rolled.decisions[0].resolved_decision(), "new");
        assert!(rolled.todo.is_empty());
        assert_eq!(rolled.done.len(), 1);
        assert_eq!(rolled.done[0].id, "t1");
    }

    #[test]
    fn rollup_keeps_newest_occurrence_of_duplicate_fact_text() {
        let one = build_chunk(
            1,
            Slots {
                facts: vec!["same".into()],
                ..slots()
            },
            "",
        );
        let two = build_chunk(
            2,
            Slots {
                facts: vec!["same".into(), "new".into()],
                ..slots()
            },
            "",
        );
        let rolled = rollup(&[one, two]).expect("rollup");
        assert_eq!(rolled.facts.len(), 2);
        assert_eq!(rolled.facts[0].text, "same");
        assert_eq!(rolled.facts[0].seq, 2);
        assert_eq!(rolled.facts[1].text, "new");
        assert_eq!(rolled.facts[1].seq, 2);
    }

    #[test]
    fn rollup_keeps_the_description_of_open_and_finished_work() {
        fn work(items: &[WorkItem]) -> Vec<(&str, Option<&str>)> {
            items
                .iter()
                .map(|item| (item.id.as_str(), item.text.as_deref()))
                .collect()
        }
        let one = build_chunk(
            1,
            Slots {
                todo: vec![
                    WorkInput::with_text("t1.1", "write the regression test"),
                    WorkInput::with_text("t1.2", "update the changelog"),
                ],
                ..slots()
            },
            "anchor",
        );
        let two = build_chunk(
            2,
            Slots {
                done: vec![
                    WorkInput::id("t1.2"),
                    WorkInput::with_text("d2.2", "bumped the version"),
                ],
                ..slots()
            },
            "",
        );
        let rolled = rollup(&[one, two]).expect("rollup");
        assert_eq!(
            work(&rolled.todo),
            vec![("t1.1", Some("write the regression test"))]
        );
        assert_eq!(
            work(&rolled.done),
            vec![
                ("t1.2", Some("update the changelog")),
                ("d2.2", Some("bumped the version")),
            ]
        );
    }

    #[test]
    fn decision_for_reads_the_newest_across_the_whole_log() {
        let one = build_chunk(
            1,
            Slots {
                decisions: vec![SlotDecision {
                    key: "mode".into(),
                    decision: Some("old".into()),
                    ..SlotDecision::default()
                }],
                ..slots()
            },
            "",
        );
        let two = build_chunk(
            2,
            Slots {
                decisions: vec![SlotDecision {
                    key: "mode".into(),
                    decision: Some("new".into()),
                    why: Some("because".into()),
                    ..SlotDecision::default()
                }],
                ..slots()
            },
            "",
        );
        let decision = decision_for(&[one, two], "mode").expect("decision");
        assert_eq!(decision.resolved_decision(), "new");
        assert_eq!(decision.why.as_deref(), Some("because"));
        assert!(decision_for(&[], "mode").is_none());
    }

    #[test]
    fn resolve_work_done_wins_a_sequence_tie() {
        let done = vec![WorkItem {
            id: "t1".into(),
            text: None,
            seq: 2,
        }];
        let todo = vec![WorkItem {
            id: "t1".into(),
            text: Some("redo".into()),
            seq: 2,
        }];
        let (finished, open) = reconcile(&done, &todo);
        assert_eq!(finished.len(), 1);
        assert!(open.is_empty());
    }

    #[test]
    fn enforce_evicts_oldest_in_slot_order_and_keeps_anchor() {
        let chunk = build_chunk(
            1,
            Slots {
                goal: vec!["g".into()],
                facts: vec!["f".into()],
                todo: vec![WorkInput::id("t")],
                forbidden: vec!["x".into()],
                opaque: vec!["o".into()],
                ..slots()
            },
            "keep",
        );
        let enforced = enforce(
            &[chunk],
            &BudgetConfig {
                max_live: 8,
                batch: 5,
                cap: 2,
                low_water: 1,
            },
            &|_| 10,
        );
        assert_eq!(enforced.log[0].anchor, "keep");
        assert!(enforced.evicted[0].starts_with("opaque:o@1"));
        assert!(
            enforced
                .evicted
                .iter()
                .any(|line| line.starts_with("forbidden:x@1"))
        );
    }

    #[test]
    fn enforce_rolls_up_oldest_batch_when_too_many_chunks() {
        let one = build_chunk(1, slots(), "");
        let two = build_chunk(2, slots(), "");
        let three = build_chunk(
            3,
            Slots {
                goal: vec!["third".into()],
                ..slots()
            },
            "",
        );
        let enforced = enforce(&[one, two, three], &budget(), &|_| 1);
        assert_eq!(enforced.log.len(), 2);
        assert_eq!(enforced.log[0].kind, ChunkKind::Rollup);
        assert_eq!(enforced.log[0].seq, 2);
        assert_eq!(enforced.log[1].seq, 3);
        assert!(enforced.evicted.is_empty());
    }

    #[test]
    fn truncate_utf8_never_splits_a_code_point() {
        let anchor = truncate_utf8(&"가".repeat(3000), 64);
        assert!(anchor.len() <= 64);
        assert!(anchor.ends_with("… [truncated]"));
        assert!(std::str::from_utf8(anchor.as_bytes()).is_ok());
        assert_eq!(truncate_utf8("short", 64), "short");
    }
}
