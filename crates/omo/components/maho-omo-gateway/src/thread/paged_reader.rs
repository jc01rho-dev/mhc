//! Bounded page selection over a projected context tail.
//!
//! Upstream counterpart: `packages/omo-senpi/src/components/thread/paged-reader.ts`.

use serde_json::Value;

use super::errors::{ThreadToolFailure, thread_tool_failure};
use super::read_cursor::{
    EntryCursor, EntryCursorDecode, decode_entry_cursor, encode_entry_cursor,
};
use super::reader::{BudgetFrom, THREAD_READ_DEFAULT_BYTES, take_within_budget};

pub const CONTEXT_TAIL_MESSAGES: usize = super::reader::THREAD_TAIL_DEFAULT_ITEMS;

#[derive(Debug, Clone, PartialEq)]
pub struct ContextTailMessage {
    pub id: String,
    pub message: Value,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ContextTail {
    pub messages: Vec<ContextTailMessage>,
    pub revision: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EntryRead {
    pub max_bytes: Option<usize>,
    pub cursor: Option<String>,
    pub window: Option<usize>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum EntryPageOutcome {
    Ok {
        messages: Vec<Value>,
        truncated: bool,
        next_cursor: Option<String>,
    },
    Error(Box<ThreadToolFailure>),
}

pub fn stale_entry_cursor() -> ThreadToolFailure {
    thread_tool_failure(
        "cursor_stale",
        "The transcript changed after this cursor was issued, so its position no longer names the same entries.",
        "Re-read the thread without a cursor to restart from a current revision.",
        None,
    )
}

pub fn is_entry_cursor(raw: &str) -> bool {
    decode_entry_cursor(raw).is_some()
}

pub fn entry_read_window(read: &EntryRead) -> Option<usize> {
    if let Some(window) = read.window {
        return Some(window);
    }
    match read.cursor.as_deref().and_then(decode_entry_cursor) {
        Some(EntryCursorDecode::Cursor(cursor)) => cursor.window,
        None | Some(EntryCursorDecode::Retired) => None,
    }
}

pub fn select_entry_page(tail: &ContextTail, read: &EntryRead) -> EntryPageOutcome {
    let messages = &tail.messages;
    let revision = &tail.revision;
    let window = entry_read_window(read);
    let mut floor = messages
        .len()
        .saturating_sub(window.unwrap_or(CONTEXT_TAIL_MESSAGES));
    let mut end = messages.len();
    if let Some(raw_cursor) = read.cursor.as_deref() {
        let Some(EntryCursorDecode::Cursor(cursor)) = decode_entry_cursor(raw_cursor) else {
            return EntryPageOutcome::Error(Box::new(stale_entry_cursor()));
        };
        if cursor.revision.as_str() != revision.as_str() {
            return EntryPageOutcome::Error(Box::new(stale_entry_cursor()));
        }
        let Some(floor_index) = messages
            .iter()
            .position(|entry| entry.id.as_str() == cursor.floor.as_str())
        else {
            return EntryPageOutcome::Error(Box::new(stale_entry_cursor()));
        };
        let Some(end_index) = messages
            .iter()
            .position(|entry| entry.id.as_str() == cursor.before.as_str())
        else {
            return EntryPageOutcome::Error(Box::new(stale_entry_cursor()));
        };
        if end_index < floor_index {
            return EntryPageOutcome::Error(Box::new(stale_entry_cursor()));
        }
        floor = floor_index;
        end = end_index;
    }
    let window_messages: Vec<Value> = messages[floor..end]
        .iter()
        .map(|entry| entry.message.clone())
        .collect();
    let selected = take_within_budget(
        &window_messages,
        read.max_bytes.unwrap_or(THREAD_READ_DEFAULT_BYTES),
        BudgetFrom::End,
    );
    let start = end - selected.len();
    let truncated = start > floor;
    let before = messages.get(start).map(|entry| entry.id.as_str());
    let first = messages.get(floor).map(|entry| entry.id.as_str());
    let next_cursor = if truncated {
        match (before, first) {
            (Some(before), Some(first)) => Some(encode_entry_cursor(&EntryCursor {
                before: before.to_owned(),
                floor: first.to_owned(),
                revision: revision.clone(),
                window,
            })),
            _ => None,
        }
    } else {
        None
    };
    EntryPageOutcome::Ok {
        messages: selected,
        truncated,
        next_cursor,
    }
}

#[cfg(test)]
mod tests {
    use super::super::read_cursor::encode_base64url;
    use super::*;
    use serde_json::json;

    fn tail(revision: &str, count: usize) -> ContextTail {
        ContextTail {
            messages: (0..count)
                .map(|index| ContextTailMessage {
                    id: format!("m{index}"),
                    message: json!({ "role": "user", "content": format!("message-{index}") }),
                })
                .collect(),
            revision: revision.to_owned(),
        }
    }

    #[test]
    fn a_first_read_takes_the_newest_sixty_messages() {
        let outcome = select_entry_page(&tail("rev", 65), &EntryRead::default());
        let EntryPageOutcome::Ok {
            messages,
            truncated,
            next_cursor,
        } = outcome
        else {
            panic!("expected ok");
        };
        assert_eq!(messages.len(), CONTEXT_TAIL_MESSAGES);
        assert_eq!(messages[0]["content"], json!("message-5"));
        assert_eq!(messages[59]["content"], json!("message-64"));
        assert!(!truncated);
        assert_eq!(next_cursor, None);
    }

    #[test]
    fn the_window_comes_from_the_read_or_its_cursor() {
        assert_eq!(entry_read_window(&EntryRead::default()), None);
        let plain = encode_entry_cursor(&EntryCursor {
            before: "m3".to_owned(),
            floor: "m2".to_owned(),
            revision: "rev".to_owned(),
            window: None,
        });
        assert_eq!(
            entry_read_window(&EntryRead {
                cursor: Some(plain),
                ..EntryRead::default()
            }),
            None
        );
        let windowed = encode_entry_cursor(&EntryCursor {
            before: "m3".to_owned(),
            floor: "m2".to_owned(),
            revision: "rev".to_owned(),
            window: Some(3),
        });
        assert_eq!(
            entry_read_window(&EntryRead {
                cursor: Some(windowed.clone()),
                ..EntryRead::default()
            }),
            Some(3)
        );
        assert_eq!(
            entry_read_window(&EntryRead {
                window: Some(7),
                cursor: Some(windowed),
                ..EntryRead::default()
            }),
            Some(7)
        );
        let retired = encode_base64url(b"t2\nrev\nm3");
        assert_eq!(
            entry_read_window(&EntryRead {
                cursor: Some(retired),
                ..EntryRead::default()
            }),
            None
        );
        assert_eq!(
            entry_read_window(&EntryRead {
                cursor: Some("not-a-cursor".to_owned()),
                ..EntryRead::default()
            }),
            None
        );
    }

    #[test]
    fn a_truncated_page_ends_at_the_newest_message_and_its_cursor_pages_older_ones() {
        let tail = tail("rev", 4);
        let first = select_entry_page(
            &tail,
            &EntryRead {
                window: Some(2),
                max_bytes: Some(1),
                ..EntryRead::default()
            },
        );
        let EntryPageOutcome::Ok {
            messages,
            truncated,
            next_cursor,
        } = first
        else {
            panic!("expected ok");
        };
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0]["content"], json!("message-3"));
        assert!(truncated);
        let Some(cursor) = next_cursor else {
            panic!("missing continuation cursor");
        };
        let second = select_entry_page(
            &tail,
            &EntryRead {
                cursor: Some(cursor),
                ..EntryRead::default()
            },
        );
        let EntryPageOutcome::Ok {
            messages,
            truncated,
            next_cursor,
        } = second
        else {
            panic!("expected ok");
        };
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0]["content"], json!("message-2"));
        assert!(!truncated);
        assert_eq!(next_cursor, None);
    }

    #[test]
    fn stale_cursors_answer_with_the_reader_cursor_stale_failure() {
        let tail = tail("rev", 3);
        let cases = [
            encode_base64url(b"t2\nrev\nm2"),
            "not-a-cursor".to_owned(),
            encode_entry_cursor(&EntryCursor {
                before: "m2".to_owned(),
                floor: "m1".to_owned(),
                revision: "old".to_owned(),
                window: None,
            }),
            encode_entry_cursor(&EntryCursor {
                before: "m0".to_owned(),
                floor: "m1".to_owned(),
                revision: "rev".to_owned(),
                window: None,
            }),
            encode_entry_cursor(&EntryCursor {
                before: "gone".to_owned(),
                floor: "m0".to_owned(),
                revision: "rev".to_owned(),
                window: None,
            }),
        ];
        for cursor in cases {
            let outcome = select_entry_page(
                &tail,
                &EntryRead {
                    cursor: Some(cursor),
                    ..EntryRead::default()
                },
            );
            let EntryPageOutcome::Error(error) = outcome else {
                panic!("expected a stale cursor failure");
            };
            assert_eq!(error.code.as_str(), "cursor_stale");
            assert_eq!(
                error.message,
                "The transcript changed after this cursor was issued, so its position no longer names the same entries."
            );
            assert_eq!(
                error.next_action,
                "Re-read the thread without a cursor to restart from a current revision."
            );
            assert_eq!(error.details, None);
        }
    }

    #[test]
    fn entry_cursor_detection_matches_decoding() {
        let cursor = encode_entry_cursor(&EntryCursor {
            before: "b1".to_owned(),
            floor: "f1".to_owned(),
            revision: "rev".to_owned(),
            window: None,
        });
        assert!(is_entry_cursor(&cursor));
        assert!(!is_entry_cursor("not-a-cursor"));
    }
}
