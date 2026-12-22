//! Bounded local entry-page reader for live thread reads.
//!
//! Upstream counterpart: `packages/omo-senpi/src/components/thread/local-entry-page.ts`.

use serde_json::{Map, Value};

use super::local_read_failure::{MAX_TRANSCRIPT_BYTES, transcript_too_large};
use super::paged_reader::{
    CONTEXT_TAIL_MESSAGES, ContextTail, ContextTailMessage, EntryPageOutcome, EntryRead,
    entry_read_window, select_entry_page,
};
use super::remote::context_tail::{TailStatus, context_tail};

pub const PAGE_BYTES: usize = 512 * 1024;
pub const MAX_PAGES: usize = 8;

#[derive(Debug, Clone, PartialEq)]
pub enum LocalEntryPageOutcome {
    Page(EntryPageOutcome),
    Unsupported,
}

pub async fn local_entry_page<F, Fut>(
    mut fetch: F,
    read: &EntryRead,
) -> Result<LocalEntryPageOutcome, String>
where
    F: FnMut(Value) -> Fut,
    Fut: std::future::Future<Output = Result<Value, String>>,
{
    let mut entries: Vec<Value> = Vec::new();
    let mut bytes = 0usize;
    let mut leaf: Option<String> = None;
    for page in 0..MAX_PAGES {
        let before = entries
            .first()
            .and_then(|entry| entry.get("id"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        let mut request = Map::new();
        request.insert("tail".to_owned(), Value::from(256u64));
        request.insert("maxBytes".to_owned(), Value::from(PAGE_BYTES as u64));
        if let Some(before_id) = before.as_deref() {
            request.insert("before".to_owned(), Value::String(before_id.to_owned()));
        }
        let data = fetch(Value::Object(request)).await?;
        if page == 0 && data.as_object().is_some_and(|object| object.is_empty()) {
            return Ok(LocalEntryPageOutcome::Unsupported);
        }
        let Some(data_entries) = data.get("entries").and_then(Value::as_array) else {
            return Err("Invalid entry page".to_owned());
        };
        let page_leaf = match data.get("leafId") {
            Some(Value::String(leaf_id)) => Some(leaf_id.clone()),
            Some(Value::Null) => None,
            _ => return Err("Invalid entry page".to_owned()),
        };
        let entry_bytes = data
            .get("entries")
            .and_then(|value| serde_json::to_string(value).ok())
            .map_or(0, |text| text.len());
        bytes = bytes.saturating_add(entry_bytes);
        if u64::try_from(bytes).unwrap_or(u64::MAX) > MAX_TRANSCRIPT_BYTES {
            return Ok(LocalEntryPageOutcome::Page(EntryPageOutcome::Error(
                Box::new(transcript_too_large()),
            )));
        }
        if page == 0 {
            leaf = page_leaf;
        }
        let mut next_entries = data_entries.clone();
        next_entries.append(&mut entries);
        entries = next_entries;
        if read.window == Some(1)
            && read.cursor.is_none()
            && let Some(leaf_id) = leaf.as_deref().filter(|leaf_id| !leaf_id.is_empty())
        {
            let last = entries
                .iter()
                .find(|entry| entry.get("id").and_then(Value::as_str) == Some(leaf_id));
            if let Some(last) = last
                && last.get("type").and_then(Value::as_str) == Some("message")
                && let Some(message) = last.get("message")
                && message.is_object()
                && message.get("role").and_then(Value::as_str) == Some("user")
            {
                let tail = ContextTail {
                    messages: vec![ContextTailMessage {
                        id: format!("{leaf_id}:0"),
                        message: message.clone(),
                    }],
                    revision: leaf_id.to_owned(),
                };
                return Ok(LocalEntryPageOutcome::Page(select_entry_page(&tail, read)));
            }
        }
        let complete = !matches!(data.get("hasMore"), Some(Value::Bool(true)));
        let window = entry_read_window(read).unwrap_or(CONTEXT_TAIL_MESSAGES);
        match context_tail(&entries, leaf.as_deref(), complete, window) {
            TailStatus::Closed { tail, .. } => {
                return Ok(LocalEntryPageOutcome::Page(select_entry_page(&tail, read)));
            }
            TailStatus::Unanswerable => return Err("Invalid entry history".to_owned()),
            TailStatus::NeedOlder => {}
        }
        let first_id = entries
            .first()
            .and_then(|entry| entry.get("id"))
            .and_then(Value::as_str);
        if first_id.is_none() || first_id == before.as_deref() {
            return Err("Invalid entry history".to_owned());
        }
    }
    Ok(LocalEntryPageOutcome::Page(EntryPageOutcome::Error(
        Box::new(transcript_too_large()),
    )))
}
