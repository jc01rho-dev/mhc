use account_core::credential_owner::CredentialOwner;
use account_core::protocol::{Credentials, DeviceRef, Grant, Token};
use account_core::protocol_v2::owned_credential;
use account_core::recovery_clock::RecoveryClockReading;
use account_core::refresh_attempt::{
    LOOKUP_BUDGET_MS, REFRESH_SEND_BUDGET_MS, RefreshAttemptState, eligible_attempt,
    eligible_legacy_attempt, new_idempotency_key, new_refresh_attempt,
};
use account_core::signed_out_marker::{
    clear_signed_out_marker, read_signed_out_marker, signed_out_marker_path,
    write_signed_out_marker,
};

const BOOT: &str = "0f3c2a4e-1b2d-4c5e-8f90-123456789abc";

fn owner(generation: u64) -> CredentialOwner {
    CredentialOwner {
        account_id: "acct_1".to_string(),
        device_id: "dev_1".to_string(),
        family_id: "fam_1".to_string(),
        generation,
        owner_handle: "handle".to_string(),
    }
}

fn reading(wall: i64, continuous: f64) -> RecoveryClockReading {
    RecoveryClockReading {
        wall_time_ms: wall,
        continuous_time_ms: continuous,
        boot_id: BOOT.to_string(),
    }
}

fn journaled() -> serde_json::Value {
    let attempt = new_refresh_attempt(
        "https://accounts.example.com",
        &owner(3),
        "refresh-token",
        &reading(1_000_000, 50_000.0),
        new_idempotency_key().expect("random key"),
    );
    serde_json::to_value(attempt).expect("serialize")
}

/// The writer-protocol-1 journal of the same attempt: a device and no owner yet.
fn legacy() -> serde_json::Value {
    let current = journaled();
    serde_json::json!({
        "writerProtocol": 1,
        "state": "sent_unknown",
        "deviceId": "dev_1",
        "origin": current["origin"],
        "refreshTokenHash": current["refreshTokenHash"],
        "idempotencyKey": current["idempotencyKey"],
        "firstSend": current["firstSend"],
        "deadline": 1_000_000 + LOOKUP_BUDGET_MS,
    })
}

fn legacy_is_eligible(attempt: &serde_json::Value, now: Option<&RecoveryClockReading>) -> bool {
    eligible_legacy_attempt(
        attempt,
        "https://accounts.example.com",
        "dev_1",
        "refresh-token",
        now,
    )
}

#[test]
fn a_legacy_attempt_is_looked_up_only_as_it_was_journaled() {
    let soon = reading(1_000_500, 50_500.0);
    assert!(legacy_is_eligible(&legacy(), Some(&soon)));
    assert!(!legacy_is_eligible(&legacy(), None));
    for (field, value) in [
        ("writerProtocol", serde_json::json!(2)),
        ("state", serde_json::json!("ready")),
        ("state", serde_json::json!("exhausted")),
        ("deviceId", serde_json::json!("dev_2")),
        ("origin", serde_json::json!("https://other.example.com")),
        ("refreshTokenHash", serde_json::json!("0".repeat(64))),
        ("idempotencyKey", serde_json::json!("k".repeat(42))),
        ("idempotencyKey", serde_json::json!("+".repeat(43))),
        ("deadline", serde_json::json!(1_000_001 + LOOKUP_BUDGET_MS)),
        ("firstSend", serde_json::json!(null)),
    ] {
        let mut changed = legacy();
        changed[field] = value;
        assert!(
            !legacy_is_eligible(&changed, Some(&soon)),
            "{field}: {changed}"
        );
    }
}

#[test]
fn a_legacy_attempt_ends_with_its_budget_its_boot_or_a_clock_that_went_back() {
    let budget = LOOKUP_BUDGET_MS;
    let last = reading(1_000_000 + budget - 1, 50_000.0);
    assert!(legacy_is_eligible(&legacy(), Some(&last)));
    let rebooted = RecoveryClockReading {
        boot_id: "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee".to_string(),
        ..reading(1_000_500, 50_500.0)
    };
    for now in [
        reading(1_000_000 + budget, 50_000.0),
        reading(1_000_000, 50_000.0 + budget as f64),
        reading(999_999, 50_500.0),
        reading(1_000_500, 49_999.0),
        rebooted,
    ] {
        assert!(!legacy_is_eligible(&legacy(), Some(&now)), "{now:?}");
    }
}

#[test]
fn a_fresh_attempt_is_eligible_inside_the_budget() {
    let attempt = eligible_attempt(
        &journaled(),
        "https://accounts.example.com",
        &owner(3),
        "refresh-token",
        Some(&reading(1_000_500, 50_500.0)),
    )
    .expect("eligible");
    assert_eq!(attempt.state, RefreshAttemptState::Ready);
    assert_eq!(attempt.deadline, 1_000_000 + REFRESH_SEND_BUDGET_MS);
    assert_eq!(attempt.idempotency_key.len(), 43);
    assert_eq!(journaled()["state"], "ready");
    assert_eq!(journaled()["writerProtocol"], 2);
}

#[test]
fn an_attempt_for_another_token_owner_or_boot_is_not_eligible() {
    let origin = "https://accounts.example.com";
    let later = reading(1_000_500, 50_500.0);
    assert!(
        eligible_attempt(&journaled(), origin, &owner(3), "other-token", Some(&later)).is_none()
    );
    assert!(
        eligible_attempt(
            &journaled(),
            origin,
            &owner(4),
            "refresh-token",
            Some(&later)
        )
        .is_none()
    );
    assert!(
        eligible_attempt(
            &journaled(),
            "https://other.example.com",
            &owner(3),
            "refresh-token",
            Some(&later)
        )
        .is_none()
    );
    let rebooted = RecoveryClockReading {
        boot_id: "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee".to_string(),
        ..later.clone()
    };
    assert!(
        eligible_attempt(
            &journaled(),
            origin,
            &owner(3),
            "refresh-token",
            Some(&rebooted)
        )
        .is_none()
    );
    assert!(eligible_attempt(&journaled(), origin, &owner(3), "refresh-token", None).is_none());
}

#[test]
fn an_exhausted_skewed_or_expired_attempt_is_not_eligible() {
    let origin = "https://accounts.example.com";
    let mut exhausted = journaled();
    exhausted["state"] = serde_json::json!("exhausted");
    assert!(
        eligible_attempt(
            &exhausted,
            origin,
            &owner(3),
            "refresh-token",
            Some(&reading(1_000_500, 50_500.0))
        )
        .is_none()
    );
    // desktop#8613 (a971189908): within one boot the continuous clock is the authority, so a wall
    // step (NTP either way, or a clock that ran behind) never ends recovery by itself; the larger
    // elapsed time alone decides the budget.
    let skewed = reading(1_000_500, 52_000.0);
    assert!(
        eligible_attempt(
            &journaled(),
            origin,
            &owner(3),
            "refresh-token",
            Some(&skewed)
        )
        .is_some(),
        "2 s of continuous-ahead skew is inside the budget; only the larger elapsed decides"
    );
    let skewed_expired = reading(1_000_500, 50_000.0 + REFRESH_SEND_BUDGET_MS as f64 + 500.0);
    assert!(
        eligible_attempt(
            &journaled(),
            origin,
            &owner(3),
            "refresh-token",
            Some(&skewed_expired)
        )
        .is_none(),
        "continuous elapsed past the budget ends recovery even when wall is inside it"
    );
    let stepped_back = reading(900_000, 50_500.0);
    assert!(
        eligible_attempt(
            &journaled(),
            origin,
            &owner(3),
            "refresh-token",
            Some(&stepped_back)
        )
        .is_none(),
        "a wall rollback within one boot fails closed (proofs rollback case)"
    );
    let stepped_forward = reading(1_000_000 + REFRESH_SEND_BUDGET_MS + 1, 50_500.0);
    assert!(
        eligible_attempt(
            &journaled(),
            origin,
            &owner(3),
            "refresh-token",
            Some(&stepped_forward)
        )
        .is_none()
    );
    let expired = reading(
        1_000_000 + REFRESH_SEND_BUDGET_MS,
        50_000.0 + REFRESH_SEND_BUDGET_MS as f64,
    );
    assert!(
        eligible_attempt(
            &journaled(),
            origin,
            &owner(3),
            "refresh-token",
            Some(&expired)
        )
        .is_none()
    );
    let mut tampered = journaled();
    tampered["deadline"] = serde_json::json!(9_999_999);
    assert!(
        eligible_attempt(
            &tampered,
            origin,
            &owner(3),
            "refresh-token",
            Some(&reading(1_000_500, 50_500.0))
        )
        .is_none()
    );
}

fn credentials(owner: Option<CredentialOwner>, writer_floor: Option<u8>) -> Credentials {
    Credentials {
        grant: Grant {
            token: Token {
                access_token: "at".to_string(),
                access_token_expires_at: "2026-12-06T00:00:00+00:00".to_string(),
                refresh_token: "rt".to_string(),
            },
            device: DeviceRef {
                id: "d1".to_string(),
                name: "box".to_string(),
            },
            offline_grant: None,
            owner,
            writer_floor,
            fresh_authorization_proof: Some("ignored".to_string()),
        },
        signing_private_key: "s".to_string(),
        sealing_private_key: "x".to_string(),
        refresh_state: None,
        credential_generation: None,
        account_id: None,
        refresh_attempt: Some(serde_json::json!({"garbage": true})),
    }
}

#[test]
fn an_owned_credential_needs_an_owner_and_writer_floor_two() {
    let owned = owned_credential(&credentials(Some(owner(1)), Some(2))).expect("owned");
    assert_eq!(owned.grant.fresh_authorization_proof, None);
    assert_eq!(
        owned.refresh_attempt,
        Some(serde_json::json!({"garbage": true}))
    );
    let mut empty_proof = credentials(Some(owner(1)), Some(2));
    empty_proof.grant.fresh_authorization_proof = Some(String::new());
    assert!(owned_credential(&empty_proof).is_ok());
    assert!(owned_credential(&credentials(None, Some(2))).is_err());
    assert!(owned_credential(&credentials(Some(owner(1)), Some(1))).is_err());
    assert!(owned_credential(&credentials(Some(owner(1)), None)).is_err());
}

#[test]
fn the_signed_out_marker_round_trips_and_ignores_bad_files() {
    let home = tempfile::tempdir().expect("tempdir");
    let path = signed_out_marker_path(&home.path().to_string_lossy(), "default");
    assert!(path.ends_with(".omo/account-state/default.signed-out.json"));
    assert_eq!(read_signed_out_marker(&path), None);
    write_signed_out_marker(&path, Some("build-box")).expect("write");
    let marker = read_signed_out_marker(&path).expect("marker");
    assert_eq!(marker.device.as_deref(), Some("build-box"));
    assert!(marker.at.ends_with('Z'));
    write_signed_out_marker(&path, None).expect("write null device");
    assert_eq!(read_signed_out_marker(&path).expect("marker").device, None);
    std::fs::write(&path, "{not json").expect("corrupt");
    assert_eq!(read_signed_out_marker(&path), None);
    std::fs::write(&path, r#"{"device": 3, "at": "x"}"#).expect("wrong shape");
    assert_eq!(read_signed_out_marker(&path), None);
    clear_signed_out_marker(&path).expect("clear");
    assert!(!path.exists());
    clear_signed_out_marker(&path).expect("clearing twice is fine");
}
