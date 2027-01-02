//! Read-only explanation of one recorded agreement and its source receipt.

use crate::memfs::{memory_expires_at_ms, parse_memory_file};

use super::events::source_event_key;
use super::format::parse_agreements_ledger;
use super::types::{AgreementAuthor, AgreementScope, AgreementSourceEvent, AgreementStatus};

/// What `/agreements explain` reports for one id.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgreementExplanation {
    pub item: Option<AgreementItemExplanation>,
    pub file_expires_at_ms: Option<i64>,
    pub source_match: Option<bool>,
}

/// The fields of an agreement an explanation may show (never its text or id).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgreementItemExplanation {
    pub scope: AgreementScope,
    pub by: AgreementAuthor,
    pub status: AgreementStatus,
    pub n: u64,
    pub since: Option<String>,
    pub last: Option<String>,
}

/// Receipts survive ack and drop, so check the journal independently of the current item.
pub fn explain_agreement(
    content: Option<&str>,
    id: &str,
    source: Option<&AgreementSourceEvent>,
) -> AgreementExplanation {
    let file = content.and_then(|content| parse_memory_file(content).ok());
    let ledger = parse_agreements_ledger(file.as_ref().map_or("", |parsed| parsed.body.as_str()));
    let item = ledger
        .items
        .into_iter()
        .find(|entry| entry.id == id)
        .map(|item| AgreementItemExplanation {
            scope: item.scope,
            by: item.by,
            status: item.status,
            n: item.n,
            since: item.since,
            last: item.last,
        });
    AgreementExplanation {
        item,
        file_expires_at_ms: file
            .as_ref()
            .and_then(|parsed| memory_expires_at_ms(&parsed.frontmatter)),
        source_match: source.map(|source| ledger.receipts.contains(&source_event_key(id, source))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agreements::types::{
        AgreementExtractionRecord, AgreementScope, DEFAULT_AGREEMENTS_POLICY,
    };
    use crate::agreements::{apply_agreement_records, render_agreements_file_with_receipts};

    #[test]
    fn an_explanation_reports_metadata_and_exact_receipt_membership() {
        let source = AgreementSourceEvent {
            session_id: "private-session".into(),
            message_id: "private-message".into(),
        };
        let text = "Private fixture wording";
        let id = crate::agreements::agreement_id(text);
        let changed = apply_agreement_records(
            &[],
            &[
                AgreementExtractionRecord::New {
                    applies: AgreementScope::Project,
                    text: text.into(),
                    date: "2026-01-02".into(),
                    source: Some(source.clone()),
                },
                AgreementExtractionRecord::Reaffirm {
                    id: id.clone(),
                    text: Some("Private revision".into()),
                    date: "2026-01-03".into(),
                    source: Some(AgreementSourceEvent {
                        session_id: source.session_id.clone(),
                        message_id: "later".into(),
                    }),
                },
            ],
            &crate::agreements::AgreementsPolicy {
                needs_human_threshold: 1,
                ..DEFAULT_AGREEMENTS_POLICY
            },
        );
        let content = render_agreements_file_with_receipts(
            Some("---\ndescription: Private header\nexpires: 2026-02-01\n---\n"),
            &changed.items,
            Some(changed.receipts.as_slice()),
        )
        .expect("render");
        let matched = explain_agreement(Some(&content), &id, Some(&source));
        let item = matched.item.expect("item");
        assert_eq!(item.scope, AgreementScope::Project);
        assert_eq!(item.by, AgreementAuthor::Agent);
        assert_eq!(item.status, AgreementStatus::NeedsHuman);
        assert_eq!(item.n, 1);
        assert_eq!(item.since.as_deref(), Some("2026-01-02"));
        assert_eq!(item.last.as_deref(), Some("2026-01-03"));
        assert_eq!(matched.source_match, Some(true));
        assert_eq!(matched.file_expires_at_ms, Some(1769904000000));

        let wrong_session = explain_agreement(
            Some(&content),
            &id,
            Some(&AgreementSourceEvent {
                session_id: "other-session".into(),
                message_id: source.message_id.clone(),
            }),
        );
        assert_eq!(wrong_session.source_match, Some(false));
        let unchecked = explain_agreement(Some(&content), &id, None);
        assert_eq!(unchecked.source_match, None);
        let missing = explain_agreement(Some(&content), "0000000000", Some(&source));
        assert!(missing.item.is_none());
        assert_eq!(missing.source_match, Some(false));

        let dropped = render_agreements_file_with_receipts(
            Some(&content),
            &[],
            Some(changed.receipts.as_slice()),
        )
        .expect("render dropped");
        let gone = explain_agreement(Some(&dropped), &id, Some(&source));
        assert!(gone.item.is_none(), "the dropped item is no longer listed");
        assert_eq!(
            gone.source_match,
            Some(true),
            "its receipt survives the drop"
        );
    }
}
