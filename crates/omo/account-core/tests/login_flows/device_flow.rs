use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use account_core::device_flow::{
    DeviceLoginOptions, DeviceSignInRefusalCode, DeviceSignInRefused, DisplayCode, login_device,
};
use account_core::login_session::{DeviceChoice, LoginError};
use account_core::protocol::{ApiRefusal, DeviceCode, MachineDevice, SignInError};
use futures::executor::block_on;
use serde_json::{Value, json};

use crate::http::{FakeApi, Request, Response};
use crate::support::{
    Clock, TestSession, choosing, device_options, earlier_json, grant, limit_detail, locked,
    minted, minted_with, opened, refusal, run_device,
};

fn device_code() -> String {
    format!("dc.{}", "a".repeat(43))
}

fn refusal_code(error: &LoginError) -> Option<DeviceSignInRefusalCode> {
    error
        .downcast_ref::<DeviceSignInRefused>()
        .map(|refused| refused.code)
}

#[test]
fn prints_codes_backs_off_pending_and_slow_down_and_persists_approval() {
    let clock = Clock::new();
    let outcomes = Mutex::new(VecDeque::from([
        "authorization_pending",
        "slow_down",
        "approved",
    ]));
    let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
    let recorder = Arc::clone(&seen);
    let api = FakeApi::start(move |request: &Request| {
        locked(&recorder).push(request.json());
        if request.path.ends_with("/code") {
            return Response::json(200, &minted());
        }
        match locked(&outcomes).pop_front() {
            Some("approved") => Response::json(200, &grant()),
            other => refusal(other.unwrap_or("invalid_grant"), None, 400),
        }
    });
    let shown = Arc::new(Mutex::new(Vec::<DisplayCode>::new()));
    let displayed = Arc::clone(&shown);
    let options = DeviceLoginOptions {
        name: "Test CLI".to_string(),
        show: Arc::new(move |code: &DisplayCode| locked(&displayed).push(code.clone())),
        ..device_options(&clock)
    };
    let (result, session) = run_device(&api, &options);
    result.expect("the approved sign-in");
    assert_eq!(clock.delays(), vec![5000, 5000, 10000]);
    assert_eq!(
        *locked(&shown),
        vec![DisplayCode {
            verification_uri: "https://signin.omo.dev/device?code=BCDF-GHJK".to_string(),
            user_code: "BCDF-GHJK".to_string(),
            matching_code: "482 913".to_string(),
            expires_at: "2030-01-01T00:05:00.000Z".to_string(),
        }]
    );
    assert!(!format!("{:?}", locked(&shown)).contains(&device_code()));
    let saved = session.saved();
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0].grant.token.access_token, "synthetic-access-token");
    let seen = locked(&seen);
    assert_eq!(seen.len(), 4);
    assert_eq!(
        seen[0],
        json!({ "client": { "name": "Test CLI", "platform": "linux" } })
    );
    for body in seen.iter().skip(1) {
        assert!(body.get("userCode").is_none());
        assert_eq!(body["deviceCode"], json!(device_code()));
    }
}

fn stops_without_minting_or_polling_again(code: &'static str, expected: DeviceSignInRefusalCode) {
    let clock = Clock::new();
    let polls = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&polls);
    let api = FakeApi::start(move |request: &Request| {
        if request.path.ends_with("/code") {
            return Response::json(200, &minted());
        }
        counted.fetch_add(1, Ordering::SeqCst);
        refusal(code, None, 400)
    });
    let (result, session) = run_device(&api, &device_options(&clock));
    let error = result.expect_err("a refused approval");
    assert_eq!(refusal_code(&error), Some(expected));
    assert_eq!(polls.load(Ordering::SeqCst), 1);
    assert!(session.saved().is_empty());
}

#[test]
fn stops_on_access_denied_without_minting_or_polling_again() {
    stops_without_minting_or_polling_again(
        "access_denied",
        DeviceSignInRefusalCode::ApprovalDenied,
    );
}

#[test]
fn stops_on_expired_token_without_minting_or_polling_again() {
    stops_without_minting_or_polling_again(
        "expired_token",
        DeviceSignInRefusalCode::ApprovalExpired,
    );
}

#[test]
fn stops_on_invalid_grant_without_minting_or_polling_again() {
    stops_without_minting_or_polling_again(
        "invalid_grant",
        DeviceSignInRefusalCode::ApprovalExpired,
    );
}

#[test]
fn stops_at_expires_at_without_one_late_poll() {
    let clock = Clock::new();
    let polls = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&polls);
    let api = FakeApi::start(move |request: &Request| {
        if request.path.ends_with("/code") {
            return Response::json(
                200,
                &minted_with("expiresAt", json!("2030-01-01T00:00:05.000Z")),
            );
        }
        counted.fetch_add(1, Ordering::SeqCst);
        refusal("authorization_pending", None, 400)
    });
    let (result, _session) = run_device(&api, &device_options(&clock));
    let error = result.expect_err("an expired code");
    assert_eq!(
        refusal_code(&error),
        Some(DeviceSignInRefusalCode::ApprovalExpired)
    );
    assert_eq!(polls.load(Ordering::SeqCst), 0);
    assert_eq!(clock.delays(), vec![5000]);
}

fn device_limit(chosen: Option<&str>) {
    let clock = Clock::new();
    let calls = Arc::new(Mutex::new(Vec::<String>::new()));
    let device_codes = Arc::new(Mutex::new(Vec::<Value>::new()));
    let management = Arc::new(Mutex::new(Vec::<Option<String>>::new()));
    let polls = Arc::new(AtomicUsize::new(0));
    let (recorded_calls, recorded_codes, recorded_management, counted) = (
        Arc::clone(&calls),
        Arc::clone(&device_codes),
        Arc::clone(&management),
        Arc::clone(&polls),
    );
    let api = FakeApi::start(move |request: &Request| {
        locked(&recorded_calls).push(format!("{} {}", request.method, request.path));
        match request.path.as_str() {
            "/v1/device/code" => Response::json(200, &minted()),
            "/v1/device/token" => {
                locked(&recorded_codes).push(request.json()["deviceCode"].clone());
                if counted.fetch_add(1, Ordering::SeqCst) == 0 {
                    refusal("entitlement_required", Some(limit_detail()), 403)
                } else {
                    Response::json(200, &grant())
                }
            }
            _ => {
                locked(&recorded_management)
                    .push(request.header("authorization").map(str::to_string));
                if request.method == "DELETE" {
                    Response::no_content()
                } else {
                    Response::json(
                        200,
                        &json!({
                            "devices": [{ "id": "old", "name": "Old", "revokedAt": null }],
                            "browsers": [],
                        }),
                    )
                }
            }
        }
    });
    let offers = Arc::new(Mutex::new(Vec::<Vec<DeviceChoice>>::new()));
    let options = DeviceLoginOptions {
        choose_device: choosing(chosen, &offers),
        ..device_options(&clock)
    };
    let (result, session) = run_device(&api, &options);
    let mut expected = vec![
        "POST /v1/device/code",
        "POST /v1/device/token",
        "GET /v1/devices",
    ];
    if chosen.is_some() {
        result.expect("the sign-in after removing a device");
        expected.extend(["DELETE /v1/devices/old", "POST /v1/device/token"]);
        assert_eq!(session.saved().len(), 1);
    } else {
        let error = result.expect_err("a declined removal");
        assert_eq!(
            refusal_code(&error),
            Some(DeviceSignInRefusalCode::DeviceLimit)
        );
        assert!(session.saved().is_empty());
    }
    assert_eq!(*locked(&calls), expected);
    let offered = locked(&offers);
    let first_offer = offered.first().and_then(|devices| devices.first());
    assert_eq!(first_offer.map(|device| device.id.as_str()), Some("old"));
    let management = locked(&management);
    assert!(!management.is_empty());
    assert!(
        management
            .iter()
            .all(|header| header.as_deref() == Some("Bearer synthetic-management"))
    );
    assert!(
        locked(&device_codes)
            .iter()
            .all(|code| *code == json!(device_code()))
    );
}

#[test]
fn device_limit_lists_revokes_the_selected_device_and_retries_the_same_approved_code() {
    device_limit(Some("old"));
}

#[test]
fn device_limit_decline_changes_nothing() {
    device_limit(None);
}

fn invalid_detail_never_offers_revoke(detail: Option<Value>) {
    let clock = Clock::new();
    let api = FakeApi::start(move |request: &Request| {
        if request.path.ends_with("/code") {
            Response::json(200, &minted())
        } else {
            refusal("entitlement_required", detail.clone(), 403)
        }
    });
    let offers = Arc::new(Mutex::new(Vec::<Vec<DeviceChoice>>::new()));
    let options = DeviceLoginOptions {
        choose_device: choosing(Some("old"), &offers),
        ..device_options(&clock)
    };
    let (result, _session) = run_device(&api, &options);
    assert!(result.is_err());
    assert!(locked(&offers).is_empty());
}

#[test]
fn a_missing_entitlement_detail_never_offers_revoke() {
    invalid_detail_never_offers_revoke(None);
}

#[test]
fn an_empty_entitlement_detail_never_offers_revoke() {
    invalid_detail_never_offers_revoke(Some(json!({})));
}

#[test]
fn a_malformed_limit_never_offers_revoke() {
    let mut detail = limit_detail();
    detail["limit"] = json!("bad");
    invalid_detail_never_offers_revoke(Some(detail));
}

#[test]
fn an_unknown_limit_reason_never_offers_revoke() {
    let mut detail = limit_detail();
    detail["reason"] = json!("billing_closed");
    invalid_detail_never_offers_revoke(Some(detail));
}

// #6503: the digest rides the token poll, and a machine that already has its device is a terminal refusal.
#[test]
fn sends_machine_digest_with_the_token_poll_and_machine_exists_stops_without_retry_save_or_removal()
{
    let digest = "c".repeat(64);
    let clock = Clock::new();
    let seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let digests = Arc::new(Mutex::new(Vec::<Value>::new()));
    let (recorded_calls, recorded_digests) = (Arc::clone(&seen), Arc::clone(&digests));
    let api = FakeApi::start(move |request: &Request| {
        locked(&recorded_calls).push(format!("{} {}", request.method, request.path));
        if request.path.ends_with("/code") {
            return Response::json(200, &minted());
        }
        locked(&recorded_digests).push(request.json()["machineDigest"].clone());
        refusal(
            "machine_exists",
            Some(json!({ "deviceId": "dev-existing" })),
            409,
        )
    });
    let offers = Arc::new(Mutex::new(Vec::<Vec<DeviceChoice>>::new()));
    let options = DeviceLoginOptions {
        machine_digest: Some(digest.clone()),
        choose_device: choosing(Some("old"), &offers),
        ..device_options(&clock)
    };
    let (result, session) = run_device(&api, &options);
    let error = result.expect_err("a machine that already has its device");
    assert!(
        error
            .to_string()
            .contains("This computer already has an OmO device")
    );
    assert_eq!(
        *locked(&seen),
        vec!["POST /v1/device/code", "POST /v1/device/token"]
    );
    assert_eq!(*locked(&digests), vec![json!(digest)]);
    assert!(session.saved().is_empty());
    assert!(locked(&offers).is_empty());
}

fn caller_minted_code() -> DeviceCode {
    let mut value = minted();
    value["deviceCode"] = json!(format!("dc.{}", "b".repeat(43)));
    let code: DeviceCode = serde_json::from_value(value).expect("a valid device code");
    code.normalized().expect("a normalized device code")
}

#[test]
fn unlinks_the_new_device_when_the_grant_cannot_be_stored() {
    let clock = Clock::new();
    let calls = Arc::new(Mutex::new(Vec::<String>::new()));
    let delete_auth = Arc::new(Mutex::new(Vec::<Option<String>>::new()));
    let (recorded_calls, recorded_auth) = (Arc::clone(&calls), Arc::clone(&delete_auth));
    let api = FakeApi::start(move |request: &Request| {
        locked(&recorded_calls).push(format!("{} {}", request.method, request.path));
        if request.path.ends_with("/code") {
            return Response::json(200, &minted());
        }
        if request.path.ends_with("/token") {
            return Response::json(200, &grant());
        }
        if request.method == "DELETE" {
            locked(&recorded_auth).push(request.header("authorization").map(str::to_string));
            return Response::no_content();
        }
        Response::json(
            404,
            &json!({ "error": { "code": "not_found", "message": "unexpected", "retryable": false } }),
        )
    });
    let options = device_options(&clock);
    let session = TestSession::new(&api);
    session.fail_save("macOS Keychain is locked");
    let result = block_on(login_device(&session, &options));
    let error = result.expect_err("the store failure is reported after unlinking");
    assert!(error.downcast_ref::<SignInError>().is_some());
    let message = error.to_string();
    assert!(
        message.contains("could not be stored on this computer"),
        "{message}"
    );
    assert!(message.contains("macOS Keychain is locked"), "{message}");
    assert!(message.contains("nothing is left linked"), "{message}");
    let calls = locked(&calls);
    assert!(
        calls.iter().any(|c| c == "POST /v1/device/code"),
        "{calls:?}"
    );
    assert!(
        calls.iter().any(|c| c == "POST /v1/device/token"),
        "{calls:?}"
    );
    assert!(
        calls.iter().any(|c| c == "DELETE /v1/devices/device-1"),
        "{calls:?}"
    );
    assert_eq!(
        *locked(&delete_auth),
        vec![Some("Bearer synthetic-access-token".to_string())]
    );
    assert!(session.saved().is_empty());
}

#[test]
fn reports_a_failed_unlink_when_the_new_device_cannot_be_removed() {
    let clock = Clock::new();
    let calls = Arc::new(Mutex::new(Vec::<String>::new()));
    let delete_auth = Arc::new(Mutex::new(Vec::<Option<String>>::new()));
    let (recorded_calls, recorded_auth) = (Arc::clone(&calls), Arc::clone(&delete_auth));
    let api = FakeApi::start(move |request: &Request| {
        locked(&recorded_calls).push(format!("{} {}", request.method, request.path));
        if request.path.ends_with("/code") {
            return Response::json(200, &minted());
        }
        if request.path.ends_with("/token") {
            return Response::json(200, &grant());
        }
        if request.method == "DELETE" {
            locked(&recorded_auth).push(request.header("authorization").map(str::to_string));
            return Response::json(
                500,
                &json!({ "error": { "code": "internal_error", "message": "boom", "retryable": true } }),
            );
        }
        Response::json(
            404,
            &json!({ "error": { "code": "not_found", "message": "unexpected", "retryable": false } }),
        )
    });
    let options = device_options(&clock);
    let session = TestSession::new(&api);
    session.fail_save("macOS Keychain is locked");
    let result = block_on(login_device(&session, &options));
    let error = result.expect_err("the store failure is reported even when unlinking fails");
    assert!(error.downcast_ref::<SignInError>().is_some());
    let message = error.to_string();
    assert!(
        message.contains("could not be stored on this computer"),
        "{message}"
    );
    assert!(message.contains("macOS Keychain is locked"), "{message}");
    assert!(
        message.contains("unlinking the new device \"Test CLI\" failed"),
        "{message}"
    );
    assert!(!message.contains("nothing is left linked"), "{message}");
    let calls = locked(&calls);
    assert!(
        calls.iter().any(|c| c == "DELETE /v1/devices/device-1"),
        "{calls:?}"
    );
    assert_eq!(
        *locked(&delete_auth),
        vec![Some("Bearer synthetic-access-token".to_string())]
    );
    assert!(session.saved().is_empty());
}

#[test]
fn strips_terminal_sequences_from_the_device_name_in_a_failed_unlink_message() {
    let clock = Clock::new();
    let mut granted = grant();
    granted["device"]["name"] = json!("\u{1b}[31mTest CLI\u{1b}[0m\u{7}");
    let api = FakeApi::start(move |request: &Request| {
        if request.path.ends_with("/code") {
            return Response::json(200, &minted());
        }
        if request.path.ends_with("/token") {
            return Response::json(200, &granted);
        }
        if request.method == "DELETE" {
            return Response::json(
                500,
                &json!({ "error": { "code": "internal_error", "message": "boom", "retryable": true } }),
            );
        }
        Response::json(
            404,
            &json!({ "error": { "code": "not_found", "message": "unexpected", "retryable": false } }),
        )
    });
    let options = device_options(&clock);
    let session = TestSession::new(&api);
    session.fail_save("macOS Keychain is locked");
    let result = block_on(login_device(&session, &options));
    let error = result.expect_err("the store failure is reported even when unlinking fails");
    let message = error.to_string();
    assert!(!message.contains('\u{1b}'), "{message:?}");
    assert!(!message.contains('\u{7}'), "{message:?}");
    assert!(message.contains("Test CLI"), "{message:?}");
    assert!(session.saved().is_empty());
}

#[test]
fn rejects_an_invalid_caller_minted_code_before_showing_or_polling() {
    type InvalidCodeCase = (&'static str, fn(&mut DeviceCode));
    let cases: [InvalidCodeCase; 5] = [
        ("userCode", |code| code.user_code = "bad".to_string()),
        ("matchingCode", |code| {
            code.matching_code = "123456".to_string()
        }),
        ("expiresAt", |code| {
            code.expires_at = "not-a-date".to_string()
        }),
        ("intervalSeconds", |code| code.interval_seconds = 0),
        ("verificationUri", |code| {
            code.verification_uri = "not a url".to_string();
        }),
    ];
    for (field, mutate) in cases {
        let clock = Clock::new();
        let mut code = caller_minted_code();
        mutate(&mut code);
        let requests = Arc::new(AtomicUsize::new(0));
        let shown = Arc::new(AtomicUsize::new(0));
        let (recorded_requests, recorded_shown) = (Arc::clone(&requests), Arc::clone(&shown));
        let api = FakeApi::start(move |_request: &Request| {
            recorded_requests.fetch_add(1, Ordering::SeqCst);
            Response::json(200, &grant())
        });
        let options = DeviceLoginOptions {
            minted: Some(code),
            show: Arc::new(move |_: &DisplayCode| {
                recorded_shown.fetch_add(1, Ordering::SeqCst);
            }),
            ..device_options(&clock)
        };
        let (result, session) = run_device(&api, &options);
        let error = result.expect_err("an invalid caller-minted code is refused");
        let sign_in = error
            .downcast_ref::<SignInError>()
            .unwrap_or_else(|| panic!("{field}: expected a SignInError, got {error}"));
        assert!(!sign_in.retryable, "{field}: {error}");
        assert!(
            error.downcast_ref::<DeviceSignInRefused>().is_none(),
            "{field}: {error}"
        );
        assert_eq!(
            requests.load(Ordering::SeqCst),
            0,
            "{field}: an invalid minted code was polled or reminted"
        );
        assert_eq!(
            shown.load(Ordering::SeqCst),
            0,
            "{field}: an invalid minted code reached the terminal"
        );
        assert!(session.saved().is_empty(), "{field}");
    }
}

#[test]
fn polls_a_caller_minted_code_without_minting_or_sending_authorization() {
    let clock = Clock::new();
    let code = caller_minted_code();
    let calls = Arc::new(Mutex::new(Vec::<String>::new()));
    let polled = Arc::new(Mutex::new(Vec::<Value>::new()));
    let auth = Arc::new(Mutex::new(Vec::<Option<String>>::new()));
    let shown = Arc::new(Mutex::new(Vec::<DisplayCode>::new()));
    let (rec_calls, rec_polled, rec_auth, rec_shown) = (
        Arc::clone(&calls),
        Arc::clone(&polled),
        Arc::clone(&auth),
        Arc::clone(&shown),
    );
    let api = FakeApi::start(move |request: &Request| {
        locked(&rec_calls).push(format!("{} {}", request.method, request.path));
        locked(&rec_auth).push(request.header("authorization").map(str::to_string));
        if request.path.ends_with("/code") {
            return Response::json(200, &minted());
        }
        if request.path.ends_with("/token") {
            locked(&rec_polled).push(request.json()["deviceCode"].clone());
            return Response::json(200, &grant());
        }
        Response::json(
            404,
            &json!({ "error": { "code": "not_found", "message": "unexpected", "retryable": false } }),
        )
    });
    let options = DeviceLoginOptions {
        minted: Some(code),
        show: Arc::new(move |dc: &DisplayCode| locked(&rec_shown).push(dc.clone())),
        ..device_options(&clock)
    };
    let (result, session) = run_device(&api, &options);
    result.expect("the approved sign-in");
    let calls = locked(&calls);
    assert!(
        !calls.iter().any(|c| c.ends_with("/v1/device/code")),
        "no minting: {calls:?}"
    );
    assert_eq!(
        *locked(&polled),
        vec![json!(format!("dc.{}", "b".repeat(43)))]
    );
    assert!(
        locked(&auth).iter().all(|h| h.is_none()),
        "no authorization: {:?}",
        locked(&auth)
    );
    let shown = locked(&shown);
    assert_eq!(shown.len(), 1);
    assert_eq!(shown[0].user_code, "BCDF-GHJK");
    assert!(!format!("{:?}", *shown).contains(&format!("dc.{}", "b".repeat(43))));
    assert_eq!(session.saved().len(), 1);
}

#[test]
fn a_caller_minted_code_returns_machine_exists_without_reminting_or_replacing() {
    let clock = Clock::new();
    let code = caller_minted_code();
    let calls = Arc::new(Mutex::new(Vec::<String>::new()));
    let replace_calls = Arc::new(Mutex::new(Vec::<MachineDevice>::new()));
    let (rec_calls, rec_replace) = (Arc::clone(&calls), Arc::clone(&replace_calls));
    let api = FakeApi::start(move |request: &Request| {
        locked(&rec_calls).push(format!("{} {}", request.method, request.path));
        if request.path.ends_with("/code") {
            return Response::json(200, &minted());
        }
        refusal("machine_exists", Some(earlier_json()), 409)
    });
    let options = DeviceLoginOptions {
        minted: Some(code),
        replace_device: Some(Arc::new(move |existing: &MachineDevice| {
            locked(&rec_replace).push(existing.clone());
            opened(true)
        })),
        ..device_options(&clock)
    };
    let (result, session) = run_device(&api, &options);
    let error = result.expect_err("a machine_exists refusal");
    let refusal = error
        .downcast_ref::<ApiRefusal>()
        .expect("the raw ApiRefusal is returned unchanged");
    assert_eq!(refusal.status, 409);
    assert_eq!(
        refusal.machine_device().device_id,
        Some("dev-earlier".to_string())
    );
    assert!(error.downcast_ref::<DeviceSignInRefused>().is_none());
    let calls = locked(&calls);
    assert!(
        !calls.iter().any(|c| c.ends_with("/v1/device/code")),
        "no remint: {calls:?}"
    );
    assert!(
        calls.iter().any(|c| c == "POST /v1/device/token"),
        "{calls:?}"
    );
    assert!(locked(&replace_calls).is_empty(), "no replace prompt");
    assert!(session.saved().is_empty());
}
