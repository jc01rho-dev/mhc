use pretty_assertions::assert_eq;

use super::{
    AgreementEvent, ack_agreement, ack_agreements, add_human_agreement, apply_agreement_records,
    drop_agreement, drop_agreements,
};
use crate::agreements::format::agreement_id;
use crate::agreements::types::{
    AgreementAuthor, AgreementExtractionRecord, AgreementItem, AgreementScope,
    AgreementSourceEvent, AgreementStatus, AgreementsPolicy, DEFAULT_AGREEMENTS_POLICY,
};

fn new_record(text: &str, date: &str) -> AgreementExtractionRecord {
    AgreementExtractionRecord::New {
        applies: AgreementScope::Global,
        text: text.to_string(),
        date: date.to_string(),
        source: None,
    }
}

fn agent(text: &str, n: u64, date: &str) -> AgreementItem {
    AgreementItem {
        id: agreement_id(text),
        scope: AgreementScope::Global,
        by: AgreementAuthor::Agent,
        text: text.to_string(),
        n,
        since: Some(date.to_string()),
        last: Some(date.to_string()),
        status: AgreementStatus::Active,
    }
}

#[test]
fn new_record_creates_an_agent_item_with_zero_breaches() {
    let out = apply_agreement_records(
        &[],
        &[new_record("Run tests", "2026-01-01")],
        &DEFAULT_AGREEMENTS_POLICY,
    );
    assert_eq!(out.items.len(), 1);
    assert_eq!(out.items[0].n, 0);
    assert_eq!(out.items[0].status, AgreementStatus::Active);
    assert_eq!(out.items[0].by, AgreementAuthor::Agent);
    assert!(out.newly_flagged.is_empty());
}

#[test]
fn given_a_threshold_of_one_when_a_new_rule_is_repeated_then_only_the_first_reported_breach_flags_it()
 {
    let policy = AgreementsPolicy {
        needs_human_threshold: 1,
        max_items: DEFAULT_AGREEMENTS_POLICY.max_items,
    };
    let text = "Ask before merging";
    let id = agreement_id(text);
    let date = "2026-10-21";
    let source = |message_id: &str| {
        Some(AgreementSourceEvent {
            session_id: "s".to_string(),
            message_id: message_id.to_string(),
        })
    };
    let declared = apply_agreement_records(
        &[],
        &[
            AgreementExtractionRecord::New {
                applies: AgreementScope::Global,
                text: text.to_string(),
                date: date.to_string(),
                source: source("first"),
            },
            AgreementExtractionRecord::New {
                applies: AgreementScope::Global,
                text: text.to_string(),
                date: date.to_string(),
                source: source("repeat"),
            },
        ],
        &policy,
    );
    assert_eq!(declared.items, vec![agent(text, 0, date)]);
    assert!(declared.newly_flagged.is_empty());
    assert_eq!(declared.receipts.len(), 2);
    let complaint = AgreementExtractionRecord::Reaffirm {
        id: id.clone(),
        date: date.to_string(),
        text: None,
        source: source("complaint"),
    };
    let corrected = crate::agreements::mutate::apply_agreement_records_with_receipts(
        &declared.items,
        &[complaint.clone(), complaint],
        &policy,
        &declared.receipts,
    );
    let mut expected = agent(text, 1, date);
    expected.status = AgreementStatus::NeedsHuman;
    assert_eq!(corrected.items, vec![expected]);
    assert_eq!(corrected.newly_flagged, vec![id]);
    assert_eq!(corrected.receipts.len(), 3);
}

#[test]
fn given_an_existing_count_when_a_normalized_match_arrives_as_new_then_only_its_receipt_changes() {
    let monitor = agent("Never filter the message monitor output", 2, "2026-01-01");
    let result = apply_agreement_records(
        std::slice::from_ref(&monitor),
        &[new_record(
            "never filter the message monitor output!",
            "2026-10-21",
        )],
        &DEFAULT_AGREEMENTS_POLICY,
    );
    assert_eq!(result.items, vec![monitor]);
    assert!(result.newly_flagged.is_empty());
    assert_eq!(result.receipts.len(), 2);
}

#[test]
fn reaffirm_rewords_agent_items_only_and_stale_ids_are_events() {
    let mut human = agent("Never push", 0, "2026-01-01");
    human.by = AgreementAuthor::Human;
    let existing = [human.clone(), agent("Be brief", 0, "2026-01-01")];
    let out = apply_agreement_records(
        &existing,
        &[
            AgreementExtractionRecord::Reaffirm {
                id: human.id.clone(),
                date: "2026-02-01".to_string(),
                text: Some("changed".to_string()),
                source: None,
            },
            AgreementExtractionRecord::Reaffirm {
                id: existing[1].id.clone(),
                date: "2026-02-01".to_string(),
                text: Some("Be very brief".to_string()),
                source: None,
            },
            AgreementExtractionRecord::Reaffirm {
                id: "ffffffffff".to_string(),
                date: "2026-02-02".to_string(),
                text: None,
                source: None,
            },
        ],
        &DEFAULT_AGREEMENTS_POLICY,
    );
    let texts: Vec<&str> = out.items.iter().map(|item| item.text.as_str()).collect();
    assert_eq!(texts, ["Never push", "Be very brief"]);
    assert_eq!(
        out.events,
        vec![AgreementEvent::StaleReaffirm {
            date: "2026-02-02".to_string(),
            id: "ffffffffff".to_string()
        }]
    );
}

#[test]
fn cap_evicts_oldest_committed_uncounted_agent_item() {
    let policy = AgreementsPolicy {
        needs_human_threshold: 3,
        max_items: 2,
    };
    let existing = [
        agent("Old", 1, "2026-01-01"),
        agent("Newer", 1, "2026-02-01"),
    ];
    let out = apply_agreement_records(&existing, &[new_record("Fresh", "2026-03-01")], &policy);
    let texts: Vec<&str> = out.items.iter().map(|item| item.text.as_str()).collect();
    assert_eq!(texts, ["Newer", "Fresh"]);
    assert!(matches!(
        out.events.as_slice(),
        [AgreementEvent::Evicted { item, .. }] if item.text == "Old"
    ));
}

#[test]
fn cap_refuses_when_nothing_is_evictable_and_never_evicts_this_batch() {
    let policy = AgreementsPolicy {
        needs_human_threshold: 3,
        max_items: 1,
    };
    let existing = [agent("Counted", 2, "2026-01-01")];
    let out = apply_agreement_records(&existing, &[new_record("Fresh", "2026-03-01")], &policy);
    assert_eq!(out.items.len(), 1);
    assert_eq!(
        out.events,
        vec![AgreementEvent::Refused {
            date: "2026-03-01".to_string(),
            text: "Fresh".to_string()
        }]
    );
    let empty = apply_agreement_records(
        &[],
        &[
            new_record("One", "2026-03-01"),
            new_record("Two", "2026-03-02"),
        ],
        &policy,
    );
    assert_eq!(empty.items.len(), 1);
    assert!(matches!(
        empty.events.as_slice(),
        [AgreementEvent::Refused { .. }]
    ));
}

#[test]
fn human_add_ack_and_drop() {
    let existing = vec![agent("Be brief", 3, "2026-01-01")];
    let added = add_human_agreement(&existing, "be brief", AgreementScope::Project, "2026-05-05");
    assert_eq!(added.len(), 1);
    assert_eq!(added[0].by, AgreementAuthor::Human);
    assert_eq!(added[0].n, 3);
    assert_eq!(added[0].scope, AgreementScope::Project);

    let fresh = add_human_agreement(&[], "Ask first", AgreementScope::Global, "2026-05-05");
    assert_eq!(
        (fresh[0].n, fresh[0].since.as_deref()),
        (0, Some("2026-05-05"))
    );

    let mut flagged = existing[0].clone();
    flagged.status = AgreementStatus::NeedsHuman;
    let acked = ack_agreement(&[flagged.clone()], &flagged.id).expect("ack");
    assert_eq!((acked[0].n, acked[0].status), (0, AgreementStatus::Active));
    assert_eq!(ack_agreement(&[flagged.clone()], "ffffffffff"), None);
    assert_eq!(
        drop_agreement(&[flagged.clone()], &flagged.id),
        Some(vec![])
    );
    assert_eq!(drop_agreement(&[flagged], "ffffffffff"), None);
}

#[test]
fn multi_id_ack_and_drop_report_unknown_ids() {
    let items = vec![
        agent("Be brief", 3, "2026-01-01"),
        agent("Ask first", 5, "2026-01-01"),
        agent("Run tests", 2, "2026-01-01"),
    ];
    let ids = |indexes: &[usize]| -> Vec<String> {
        indexes
            .iter()
            .map(|index| items[*index].id.clone())
            .collect()
    };

    let acked = ack_agreements(&items, &ids(&[0, 2])).expect("ack both");
    assert!(acked.unknown.is_empty());
    let counts: Vec<u64> = acked.items.iter().map(|item| item.n).collect();
    assert_eq!(counts, vec![0, 5, 0]);

    let dropped = drop_agreements(&items, &ids(&[0, 2])).expect("drop both");
    assert!(dropped.unknown.is_empty());
    assert_eq!(dropped.items, vec![items[1].clone()]);

    let mut batch = ids(&[1]);
    batch.push("ffffffffff".to_owned());
    let partial = drop_agreements(&items, &batch).expect("known id applies");
    assert_eq!(partial.items.len(), 2);
    assert_eq!(partial.unknown, vec!["ffffffffff".to_owned()]);

    assert_eq!(drop_agreements(&items, &["ffffffffff".to_owned()]), None);
    let repeated = ack_agreements(&items, &ids(&[0, 0])).expect("duplicates are harmless");
    assert!(repeated.unknown.is_empty());
    assert_eq!(repeated.items.len(), 3);
}
