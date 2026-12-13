use super::{AuthNoticeSource, SeenCredentialNotices, hmac_sha256, parse_seen_record};

fn source(material: &str) -> AuthNoticeSource {
    AuthNoticeSource {
        base_id: "openrouter:api_key:login-2".to_owned(),
        material: Some(material.to_owned()),
        provider: "openrouter".to_owned(),
        message: "notice".to_owned(),
    }
}

fn no_error(message: String) {
    panic!("unexpected notice error: {message}");
}

#[test]
fn hmac_matches_the_rfc_4231_vector() {
    let digest = hmac_sha256(b"Jefe", b"what do ya want for nothing?");
    assert_eq!(
        hex::encode(digest),
        "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
    );
}

#[test]
fn a_bare_array_record_from_an_older_build_carries_no_salt() {
    let record = parse_seen_record(r#"["openrouter:api_key:login-2"]"#);
    assert_eq!(record.salt, None);
    assert_eq!(record.ids.len(), 1);
    let record = parse_seen_record(r#"{"salt":"s","ids":["a","b"]}"#);
    assert_eq!(record.salt.as_deref(), Some("s"));
    assert_eq!(record.ids.len(), 2);
}

#[test]
fn a_different_key_under_the_same_slot_name_is_a_new_notice() {
    let seen = SeenCredentialNotices::new(None);
    let first = seen.pending(&[source("sk-first")], &no_error);
    assert_eq!(first.len(), 1);
    assert!(!first[0].id.contains("sk-first"));
    seen.mark(&[source("sk-first")], &[first[0].id.clone()], &no_error);
    assert!(seen.pending(&[source("sk-first")], &no_error).is_empty());

    let second = seen.pending(&[source("sk-second")], &no_error);
    assert_eq!(second.len(), 1);
    assert_ne!(second[0].id, first[0].id);
}

#[test]
fn marking_nothing_still_prunes_ids_of_problems_that_are_gone() {
    let seen = SeenCredentialNotices::new(None);
    let shown = seen.pending(&[source("sk-first")], &no_error);
    seen.mark(&[source("sk-first")], &[shown[0].id.clone()], &no_error);
    seen.mark(&[], &[], &no_error);
    assert!(
        seen.read_record().ids.is_empty(),
        "a stale id must not linger once its problem is gone"
    );
}
