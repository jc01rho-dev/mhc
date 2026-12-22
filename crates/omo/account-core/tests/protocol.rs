use account_core::protocol::{
    ApiRefusal, Credentials, DeviceCode, DeviceList, DeviceRef, DeviceTokenGrant, Grant, Limit,
    MachineDevice, Platform, REFUSAL_CODES, RefusalCode, RefusalContext, RefusalGuidance,
    ReplaceMismatch, RequestFailure, ServiceRefusal, Token, WireRefusal, current_service_device,
    json_request, parse_reply, refusal_guidance, refusal_message, service_origin, service_refusal,
};

fn token() -> Token {
    Token {
        access_token: "at".to_string(),
        access_token_expires_at: "2026-12-06T00:00:00+00:00".to_string(),
        refresh_token: "rt".to_string(),
    }
}

#[test]
fn token_and_grant_validation() {
    assert!(token().validate().is_ok());
    let mut bad = token();
    bad.access_token_expires_at = "not-a-date".to_string();
    assert!(bad.validate().is_err());
    let grant = Grant {
        token: token(),
        device: account_core::protocol::DeviceRef {
            id: "d1".to_string(),
            name: "box".to_string(),
        },
        offline_grant: None,
        owner: None,
        writer_floor: Some(2),
        fresh_authorization_proof: None,
    };
    assert!(grant.validate().is_ok());
    let mut bad_grant = grant.clone();
    bad_grant.writer_floor = Some(3);
    assert!(bad_grant.validate().is_err());
}

#[test]
fn credentials_validate_refresh_state() {
    let c = Credentials {
        grant: Grant {
            token: token(),
            device: account_core::protocol::DeviceRef {
                id: "d1".to_string(),
                name: "box".to_string(),
            },
            offline_grant: None,
            owner: None,
            writer_floor: None,
            fresh_authorization_proof: None,
        },
        signing_private_key: "s".to_string(),
        sealing_private_key: "x".to_string(),
        refresh_state: Some("uncertain".to_string()),
        credential_generation: None,
        account_id: None,
        refresh_attempt: None,
    };
    assert!(c.validate().is_ok());
    let mut bad = c.clone();
    bad.refresh_state = Some("other".to_string());
    assert!(bad.validate().is_err());
}

#[test]
fn device_code_patterns() {
    let dc = DeviceCode {
        device_code: format!("dc.{}", "A".repeat(43)),
        user_code: "BCDF-GHJK".to_string(),
        matching_code: "123 456".to_string(),
        verification_uri: "https://accounts.example.com/device".to_string(),
        expires_at: "2026-12-06T00:00:00+00:00".to_string(),
        interval_seconds: 5,
    };
    assert!(dc.validate().is_ok());
    let mut bad = dc.clone();
    bad.device_code = "dc.short".to_string();
    assert!(bad.validate().is_err());
    let mut bad_uri = dc.clone();
    bad_uri.verification_uri = "not a url".to_string();
    assert!(bad_uri.validate().is_err());
    let mut escaped = dc.clone();
    escaped.verification_uri = "https://accounts.example.com/\x1b[31mdevice\u{200D}".to_string();
    assert!(escaped.validate().is_err());
    let normalized = escaped.normalized().expect("normalized");
    assert_eq!(
        normalized.verification_uri,
        "https://accounts.example.com/device"
    );
}

#[test]
fn a_listed_row_without_current_fails_the_parse_like_upstream() {
    // upstream currentDeviceListSchema has `current: z.boolean()` (required), so a row without
    // it makes the whole list unreadable and currentServiceDevice answers null.
    let body = serde_json::json!({
        "devices": [
            {"id": "a", "current": true, "revokedAt": null},
            {"id": "b", "revokedAt": null}
        ]
    });
    assert_eq!(current_service_device(&body), None);
}

#[test]
fn the_upgrade_and_recovery_codes_fall_back_on_status_like_unknown() {
    // upstream refusalGuidance groups these four codes with "unknown": the HTTP status decides.
    for code in [
        "client_upgrade_required",
        "writer_floor_mismatch",
        "service_upgrade_required",
        "refresh_recovery_expired",
    ] {
        assert!(REFUSAL_CODES.contains(&code));
        let parsed = RefusalCode::parse(code);
        assert_eq!(parsed.as_str(), code);
        for status in [401, 429, 503, 409] {
            assert_eq!(
                refusal_guidance(parsed, status),
                refusal_guidance(RefusalCode::parse("unknown"), status)
            );
        }
    }
}

#[test]
fn retry_delay_reads_http_dates_and_never_overflows_or_panics() {
    let with = |raw: &str| {
        ApiRefusal::new(
            "rate_limited",
            429,
            None,
            Some(raw.to_string()),
            RefusalContext::default(),
        )
    };
    let now = chrono::DateTime::parse_from_rfc2822("Wed, 21 Oct 2015 07:28:00 GMT")
        .expect("date")
        .timestamp_millis();
    assert_eq!(
        with("Wed, 21 Oct 2015 07:28:20 GMT").retry_delay(now, 1_000),
        20_000
    );
    assert_eq!(with("2015-10-21T07:28:10Z").retry_delay(now, 1_000), 10_000);
    assert_eq!(with("9223372036854775807").retry_delay(0, 1_000), 60_000);
    assert_eq!(
        with("99999999999999999999999").retry_delay(0, 1_000),
        60_000
    );
    assert_eq!(with("5").retry_delay(0, 120_000), 60_000);
    assert_eq!(with("not a date").retry_delay(0, 2_000), 2_000);
}

#[test]
fn the_current_service_device_is_the_one_unrevoked_current_row() {
    let row = |id: &str, current: bool, revoked_at: serde_json::Value| {
        serde_json::json!({
            "id": id,
            "name": "fixture",
            "current": current,
            "revokedAt": revoked_at,
        })
    };
    let list = |rows: Vec<serde_json::Value>| serde_json::json!({ "devices": rows });
    let unrevoked = serde_json::Value::Null;
    let revoked = serde_json::json!("2030-01-01T00:00:00.000Z");
    let cases = [
        (
            "exactly one unrevoked current row",
            list(vec![
                row("a", true, unrevoked.clone()),
                row("b", false, unrevoked.clone()),
            ]),
            Some("a"),
        ),
        (
            "no current row",
            list(vec![row("a", false, unrevoked.clone())]),
            None,
        ),
        (
            "two current rows",
            list(vec![
                row("a", true, unrevoked.clone()),
                row("b", true, unrevoked.clone()),
            ]),
            None,
        ),
        (
            "a revoked current row",
            list(vec![row("a", true, revoked.clone())]),
            None,
        ),
        (
            "a row without the current field",
            list(vec![
                serde_json::json!({"id": "a", "name": "fixture", "revokedAt": null}),
            ]),
            None,
        ),
        (
            "current outside the devices array",
            serde_json::json!({"current": {"id": "a"}, "devices": []}),
            None,
        ),
        (
            "a body without a devices array",
            serde_json::json!({}),
            None,
        ),
        (
            "a revoked row that is not the current one",
            list(vec![
                row("a", true, unrevoked.clone()),
                row("b", false, revoked.clone()),
            ]),
            Some("a"),
        ),
    ];
    for (name, body, expected) in cases {
        assert_eq!(current_service_device(&body).as_deref(), expected, "{name}");
    }
}

#[test]
fn a_list_zod_would_reject_names_no_device_even_beside_a_good_current_row() {
    // `currentDeviceListSchema` has no `name`, so these rows carry none; the last case below
    // pins that a `name` does not change the answer either.
    let good = serde_json::json!({
        "id": "a",
        "current": true,
        "revokedAt": null,
    });
    assert_eq!(
        current_service_device(&serde_json::json!({"devices": [good.clone()]})).as_deref(),
        Some("a")
    );
    let named = serde_json::json!({
        "id": "a",
        "name": "fixture",
        "current": true,
        "revokedAt": null,
    });
    assert_eq!(
        current_service_device(&serde_json::json!({"devices": [named]})).as_deref(),
        Some("a")
    );
    let bad_rows = [
        (
            "a row without revokedAt",
            serde_json::json!({"id": "b", "current": false}),
        ),
        (
            "a row with an empty id",
            serde_json::json!({
                "id": "",
                "current": false,
                "revokedAt": null,
            }),
        ),
        (
            "a row with a malformed revokedAt",
            serde_json::json!({
                "id": "b",
                "current": false,
                "revokedAt": "yesterday",
            }),
        ),
    ];
    for (name, bad) in bad_rows {
        let body = serde_json::json!({"devices": [good.clone(), bad]});
        assert_eq!(current_service_device(&body), None, "{name}");
    }
    let current_without_revoked_at = serde_json::json!({
        "devices": [{"id": "a", "current": true}]
    });
    assert_eq!(current_service_device(&current_without_revoked_at), None);
}

#[test]
fn refusal_guidance_and_message() {
    assert_eq!(
        refusal_guidance(RefusalCode::parse("device_revoked"), 401),
        RefusalGuidance::SignInAgain
    );
    assert_eq!(
        refusal_guidance(RefusalCode::parse("rate_limited"), 429),
        RefusalGuidance::Wait
    );
    assert_eq!(
        refusal_guidance(RefusalCode::parse("machine_exists"), 409),
        RefusalGuidance::MachineExists
    );
    assert_eq!(
        refusal_guidance(RefusalCode::parse("something_new"), 401),
        RefusalGuidance::SignInAgain
    );
    assert_eq!(
        refusal_guidance(RefusalCode::parse("something_new"), 503),
        RefusalGuidance::ServiceTrouble
    );
    assert!(refusal_message(RefusalGuidance::SignInAgain).contains("sign-in ended"));
    assert_eq!(RefusalCode::parse("nope").as_str(), "unknown");
}

#[test]
fn api_refusal_never_echoes_server_text_and_clamps_retry_delay() {
    let r = ApiRefusal::new(
        "rate_limited",
        429,
        None,
        Some("30".to_string()),
        RefusalContext::default(),
    );
    assert!(r.retryable);
    assert_eq!(r.code.as_str(), "rate_limited");
    assert_eq!(r.retry_delay(0, 1_000), 30_000);
    let huge = ApiRefusal::new(
        "rate_limited",
        429,
        None,
        Some("999".to_string()),
        RefusalContext::default(),
    );
    assert_eq!(huge.retry_delay(0, 1_000), 60_000);
    let none = ApiRefusal::new("internal", 500, None, None, RefusalContext::default());
    assert_eq!(none.retry_delay(0, 5_000), 5_000);
}

#[test]
fn a_service_refusal_keeps_only_a_recognized_code_and_hides_the_body() {
    let refusal = ServiceRefusal {
        status: Some(409),
        code: Some("machine_exists".to_string()),
        detail: Some(serde_json::json!({"managementToken": "refusal-secret"})),
        retry_after_seconds: None,
    };
    let shown = format!("{refusal:?}");
    assert!(!shown.contains("refusal-secret"), "{shown}");
    assert!(shown.contains("machine_exists"), "{shown}");
    let unknown = ServiceRefusal {
        status: Some(500),
        code: Some("refusal-secret".to_string()),
        detail: None,
        retry_after_seconds: None,
    };
    let shown = format!("{unknown:?}");
    assert!(!shown.contains("refusal-secret"), "{shown}");
}

#[test]
fn service_refusal_reads_typed_errors_as_plain_data() {
    let failure = RequestFailure::new(false, Some(502));
    assert!(failure.retryable());
    let sr: ServiceRefusal = service_refusal(&failure).expect("request failure");
    assert_eq!(sr.status, Some(502));
    assert_eq!(sr.code, None);
    let refusal = ApiRefusal::new(
        "machine_exists",
        409,
        None,
        Some("7".to_string()),
        RefusalContext::default(),
    );
    let sr = service_refusal(&refusal).expect("api refusal");
    assert_eq!(sr.status, Some(409));
    assert_eq!(sr.code.as_deref(), Some("machine_exists"));
    assert_eq!(sr.retry_after_seconds, Some(7));
}

#[test]
fn service_origin_accepts_https_and_loopback_only() {
    assert_eq!(
        service_origin("https://accounts.example.com").unwrap(),
        "https://accounts.example.com"
    );
    assert_eq!(
        service_origin("http://127.0.0.1:8787").unwrap(),
        "http://127.0.0.1:8787"
    );
    assert!(service_origin("http://example.com").is_err());
    assert!(service_origin("https://user:pw@example.com").is_err());
    assert!(service_origin("https://example.com/path").is_err());
    assert!(service_origin("not a url").is_err());
}

#[test]
fn json_request_is_a_post_with_a_json_content_type_and_the_serialized_body() {
    let req = json_request(&serde_json::json!({"a": 1}));
    assert_eq!(req.method, "POST");
    assert_eq!(
        req.headers,
        [("content-type".to_string(), "application/json".to_string())]
    );
    assert_eq!(req.body, r#"{"a":1}"#);
}

#[test]
fn a_null_refresh_attempt_journal_survives_the_round_trip() {
    let base = serde_json::json!({
        "accessToken": "at",
        "accessTokenExpiresAt": "2026-12-06T00:00:00+00:00",
        "refreshToken": "rt",
        "device": {"id": "d1", "name": "box"},
        "signingPrivateKey": "s",
        "sealingPrivateKey": "x"
    });
    let missing: Credentials = serde_json::from_value(base.clone()).expect("missing journal");
    assert_eq!(missing.refresh_attempt, None);
    assert!(
        serde_json::to_value(&missing)
            .expect("serialize")
            .get("refreshAttempt")
            .is_none()
    );
    let mut with_null = base;
    with_null["refreshAttempt"] = serde_json::Value::Null;
    let kept: Credentials = serde_json::from_value(with_null).expect("null journal");
    assert_eq!(kept.refresh_attempt, Some(serde_json::Value::Null));
    assert_eq!(
        serde_json::to_value(&kept).expect("serialize")["refreshAttempt"],
        serde_json::Value::Null
    );
    assert!(
        serde_json::to_value(&kept)
            .expect("serialize")
            .get("refreshAttempt")
            .is_some()
    );
}

#[test]
fn a_device_token_grant_validates_its_grant_and_the_replaced_device() {
    let grant = DeviceTokenGrant {
        grant: Grant {
            token: token(),
            device: DeviceRef {
                id: "d1".to_string(),
                name: "box".to_string(),
            },
            offline_grant: None,
            owner: None,
            writer_floor: None,
            fresh_authorization_proof: None,
        },
        replaced_device_id: Some("d0".to_string()),
    };
    assert!(grant.validate().is_ok());
    let mut empty = grant.clone();
    empty.replaced_device_id = Some(String::new());
    assert!(empty.validate().is_err());
    let mut bad_token = grant;
    bad_token.grant.token.refresh_token = String::new();
    assert!(bad_token.validate().is_err());
}

#[test]
fn service_refusal_and_retry_delay_read_a_padded_retry_after_alike() {
    let refusal = ApiRefusal::new(
        "rate_limited",
        429,
        None,
        Some(" 7 ".to_string()),
        RefusalContext::default(),
    );
    assert_eq!(refusal.retry_delay(0, 1_000), 7_000);
    assert_eq!(
        service_refusal(&refusal)
            .expect("api refusal")
            .retry_after_seconds,
        Some(7)
    );
}

#[test]
fn a_reply_that_fails_its_schema_is_one_error_that_names_nothing_the_service_sent() {
    let valid = serde_json::json!({
        "accessToken": "at",
        "accessTokenExpiresAt": "2026-12-06T00:00:00+00:00",
        "refreshToken": "rt"
    });
    let parsed: Token = parse_reply(&valid).expect("a valid token reply");
    assert_eq!(parsed, token());
    let rejected = [
        serde_json::json!({
            "accessToken": "secret-access",
            "accessTokenExpiresAt": "not-a-date",
            "refreshToken": "secret-refresh"
        }),
        serde_json::json!({
            "accessToken": "secret-access",
            "accessTokenExpiresAt": "2026-12-06T00:00:00+00:00",
            "refreshToken": ""
        }),
        serde_json::json!({"accessToken": "secret-access"}),
        serde_json::json!("secret-access"),
        serde_json::Value::Null,
    ];
    for body in rejected {
        let error = parse_reply::<Token>(&body).expect_err("an invalid reply");
        assert_eq!(error.message, "The service returned an invalid response.");
        assert!(!error.retryable);
        assert!(!format!("{error} {error:?}").contains("secret"));
    }
}

#[test]
fn a_device_code_reply_is_normalized_before_its_checks_like_the_zod_transform() {
    let body = serde_json::json!({
        "deviceCode": format!("dc.{}", "A".repeat(43)),
        "userCode": "BCDF-GHJK",
        "matchingCode": "123 456",
        "verificationUri": "https://accounts.example.com/\u{1b}[31mdevice\u{200D}",
        "expiresAt": "2026-12-06T00:00:00+00:00",
        "intervalSeconds": 5
    });
    let code: DeviceCode = parse_reply(&body).expect("a device code reply");
    assert_eq!(code.verification_uri, "https://accounts.example.com/device");
    let mut too_slow = body.clone();
    too_slow["intervalSeconds"] = serde_json::json!(61);
    assert!(parse_reply::<DeviceCode>(&too_slow).is_err());
}

#[test]
fn a_device_list_reply_reads_revoked_at_as_null_or_a_timestamp_and_rejects_the_rest() {
    let list = |rows: serde_json::Value| {
        parse_reply::<DeviceList>(&serde_json::json!({ "devices": rows }))
    };
    let devices = list(serde_json::json!([
        {"id": "a", "name": "alpha", "revokedAt": null, "lastSeenAt": "2026-11-19T00:00:00Z"},
        {"id": "b", "name": "beta", "revokedAt": "2026-11-18T00:00:00Z"}
    ]))
    .expect("a device list")
    .devices;
    let seen: Vec<(&str, bool)> = devices
        .iter()
        .map(|device| (device.id.as_str(), device.revoked_at.is_some()))
        .collect();
    assert_eq!(seen, [("a", false), ("b", true)]);
    let rejected = [
        (
            "an empty id",
            serde_json::json!({"id": "", "name": "n", "revokedAt": null}),
        ),
        (
            "an empty name",
            serde_json::json!({"id": "a", "name": "", "revokedAt": null}),
        ),
        (
            "a missing revokedAt",
            serde_json::json!({"id": "a", "name": "n"}),
        ),
        (
            "a malformed revokedAt",
            serde_json::json!({"id": "a", "name": "n", "revokedAt": "yesterday"}),
        ),
    ];
    for (name, row) in rejected {
        assert!(list(serde_json::json!([row])).is_err(), "{name}");
    }
}

#[test]
fn a_refusal_is_guided_by_its_code_and_by_the_status_only_for_an_unknown_code() {
    let cases = [
        ("unauthorized", 401, RefusalGuidance::SignInAgain),
        ("reauth_required", 401, RefusalGuidance::SignInAgain),
        ("invalid_grant", 400, RefusalGuidance::SignInAgain),
        ("device_revoked", 401, RefusalGuidance::SignInAgain),
        ("rate_limited", 429, RefusalGuidance::Wait),
        ("slow_down", 400, RefusalGuidance::Wait),
        ("internal", 500, RefusalGuidance::ServiceTrouble),
        ("unavailable", 503, RefusalGuidance::ServiceTrouble),
        ("invalid_request", 400, RefusalGuidance::UpdateOmo),
        ("not_found", 404, RefusalGuidance::UpdateOmo),
        ("account_deleted", 410, RefusalGuidance::AccountDeleted),
        ("forbidden", 403, RefusalGuidance::AccountRefused),
        ("entitlement_required", 403, RefusalGuidance::AccountRefused),
        ("terms_not_accepted", 403, RefusalGuidance::AcceptTerms),
        ("no_such_code", 401, RefusalGuidance::SignInAgain),
        ("no_such_code", 429, RefusalGuidance::Wait),
        ("no_such_code", 502, RefusalGuidance::ServiceTrouble),
        ("no_such_code", 418, RefusalGuidance::AccountRefused),
    ];
    for (code, status, guidance) in cases {
        let refusal = ApiRefusal::new(code, status, None, None, RefusalContext::default());
        assert_eq!(
            refusal_guidance(refusal.code, status),
            guidance,
            "{code} {status}"
        );
    }
}

#[test]
fn an_insecure_service_origin_is_rejected() {
    for origin in [
        "http://example.com",
        "http://localhost:8080",
        "http://127.0.0.1",
        "http://[::1]:8080",
        "file:///tmp/test",
        "javascript:alert(1)",
    ] {
        assert!(service_origin(origin).is_err(), "{origin}");
    }
}

#[test]
fn platform_parse_takes_only_the_three_members() {
    assert_eq!(Platform::parse("macos"), Some(Platform::Macos));
    assert_eq!(Platform::parse("linux"), Some(Platform::Linux));
    assert_eq!(Platform::parse("windows"), Some(Platform::Windows));
    for other in ["Macos", "darwin", "win32", "", "linux "] {
        assert_eq!(Platform::parse(other), None, "{other}");
    }
    for platform in [Platform::Macos, Platform::Linux, Platform::Windows] {
        assert_eq!(Platform::parse(platform.as_str()), Some(platform));
    }
}

#[test]
fn a_machine_device_is_valid_only_when_every_named_field_is_nonempty() {
    assert!(MachineDevice::default().validate().is_ok());
    let named = MachineDevice {
        device_id: Some("d0".to_string()),
        device_name: Some("old box".to_string()),
    };
    assert!(named.validate().is_ok());
    let empty_id = MachineDevice {
        device_id: Some(String::new()),
        ..named.clone()
    };
    assert!(empty_id.validate().is_err());
    let empty_name = MachineDevice {
        device_name: Some(String::new()),
        ..named
    };
    assert!(empty_name.validate().is_err());
}

#[test]
fn a_device_code_shows_neither_the_polling_code_nor_the_person_facing_codes() {
    let code = DeviceCode {
        device_code: "dc.device-code-secret".to_string(),
        user_code: "BCDF-GHJK".to_string(),
        matching_code: "123 456".to_string(),
        verification_uri: "https://example.test/device".to_string(),
        expires_at: "2026-12-06T00:00:00+00:00".to_string(),
        interval_seconds: 5,
    };
    let shown = format!("{code:?}");
    assert!(!shown.contains("device-code-secret"), "{shown}");
    assert!(!shown.contains("BCDF-GHJK"), "{shown}");
    assert!(!shown.contains("123 456"), "{shown}");
    assert!(shown.contains("example.test"), "{shown}");
}

#[test]
fn a_machine_device_rejects_a_present_null_but_allows_the_key_to_be_absent() {
    let absent = serde_json::json!({});
    let parsed: MachineDevice = parse_reply(&absent).expect("absent keys");
    assert_eq!(parsed, MachineDevice::default());
    let empty = serde_json::json!({"deviceId": "", "deviceName": ""});
    assert!(parse_reply::<MachineDevice>(&empty).is_err());
    let named = serde_json::json!({"deviceId": "d0", "deviceName": "box"});
    assert!(parse_reply::<MachineDevice>(&named).is_ok());
    for body in [
        serde_json::json!({"deviceId": null}),
        serde_json::json!({"deviceName": null}),
    ] {
        assert!(
            parse_reply::<MachineDevice>(&body).is_err(),
            "a present null is not optional: {body}"
        );
    }
}

#[test]
fn parse_reply_runs_the_grant_and_device_token_grant_refinements() {
    let base = serde_json::json!({
        "accessToken": "at",
        "accessTokenExpiresAt": "2026-12-06T00:00:00+00:00",
        "refreshToken": "rt",
        "device": {"id": "d1", "name": "box"},
    });
    assert!(parse_reply::<Grant>(&base).is_ok());
    assert!(parse_reply::<DeviceTokenGrant>(&base).is_ok());
    let mut empty_grant = base.clone();
    empty_grant["offlineGrant"] = serde_json::json!("");
    assert!(parse_reply::<Grant>(&empty_grant).is_err());
    let mut floored = base.clone();
    floored["writerFloor"] = serde_json::json!(3);
    assert!(parse_reply::<Grant>(&floored).is_err());
    let mut empty_device = base.clone();
    empty_device["device"] = serde_json::json!({"id": "", "name": "box"});
    assert!(parse_reply::<Grant>(&empty_device).is_err());
    let mut replaced = base.clone();
    replaced["replacedDeviceId"] = serde_json::json!("");
    assert!(parse_reply::<DeviceTokenGrant>(&replaced).is_err());
}

#[test]
fn parse_reply_runs_the_limit_and_credentials_refinements() {
    assert!(
        parse_reply::<Limit>(&serde_json::json!({
            "reason": "device_limit",
            "managementToken": "mt",
            "used": 3,
            "limit": 3,
        }))
        .is_ok()
    );
    for value in [
        serde_json::json!({"reason": "other", "managementToken": "mt", "used": 0, "limit": 1}),
        serde_json::json!({"reason": "device_limit", "managementToken": "", "used": 0, "limit": 1}),
    ] {
        assert!(parse_reply::<Limit>(&value).is_err(), "{value}");
    }
    let credentials = serde_json::json!({
        "accessToken": "at",
        "accessTokenExpiresAt": "2026-12-06T00:00:00+00:00",
        "refreshToken": "rt",
        "device": {"id": "d1", "name": "box"},
        "signingPrivateKey": "s",
        "sealingPrivateKey": "x",
    });
    assert!(parse_reply::<Credentials>(&credentials).is_ok());
    let mut empty_key = credentials.clone();
    empty_key["signingPrivateKey"] = serde_json::json!("");
    assert!(parse_reply::<Credentials>(&empty_key).is_err());
}

#[test]
fn parse_reply_checks_the_machine_device_and_replace_mismatch_schemas() {
    for value in [
        serde_json::json!({}),
        serde_json::json!({"deviceId": "d0"}),
        serde_json::json!({"deviceId": "d0", "deviceName": "old box"}),
    ] {
        assert!(parse_reply::<MachineDevice>(&value).is_ok(), "{value}");
    }
    for value in [
        serde_json::json!({"deviceId": ""}),
        serde_json::json!({"deviceName": ""}),
    ] {
        assert!(parse_reply::<MachineDevice>(&value).is_err(), "{value}");
    }
    assert!(
        parse_reply::<ReplaceMismatch>(&serde_json::json!({"reason": "replace_mismatch"})).is_ok()
    );
    for value in [
        serde_json::json!({"reason": "machine_exists"}),
        serde_json::json!({}),
    ] {
        assert!(parse_reply::<ReplaceMismatch>(&value).is_err(), "{value}");
    }
}

#[test]
fn a_replace_mismatch_is_valid_only_with_its_one_reason() {
    assert!(
        ReplaceMismatch {
            reason: "replace_mismatch".to_string()
        }
        .validate()
        .is_ok()
    );
    for reason in ["machine_exists", "", "REPLACE_MISMATCH"] {
        assert!(
            ReplaceMismatch {
                reason: reason.to_string()
            }
            .validate()
            .is_err(),
            "{reason}"
        );
    }
}

#[test]
fn a_request_failure_is_always_retryable_like_the_sign_in_error_subclass() {
    for failure in [
        RequestFailure::new(true, None),
        RequestFailure::new(false, Some(502)),
    ] {
        assert!(failure.retryable(), "{failure:?}");
    }
    assert_eq!(
        RequestFailure::new(false, Some(502)).to_string(),
        "Unable to complete the service request. Check the connection and retry."
    );
    let plain = service_refusal(&RequestFailure::new(true, None)).expect("a readable refusal");
    assert_eq!(plain.status, None);
}

#[test]
fn a_credential_shows_no_secret_through_debug() {
    // Distinctive values, because a two-letter secret also occurs inside a field name.
    let credentials = Credentials {
        grant: Grant {
            token: Token {
                access_token: "access-token-secret".to_string(),
                access_token_expires_at: "2026-12-06T00:00:00+00:00".to_string(),
                refresh_token: "refresh-token-secret".to_string(),
            },
            device: DeviceRef {
                id: "d1".to_string(),
                name: "box".to_string(),
            },
            offline_grant: Some("offline-secret".to_string()),
            owner: None,
            writer_floor: None,
            fresh_authorization_proof: Some("proof-secret".to_string()),
        },
        signing_private_key: "signing-secret".to_string(),
        sealing_private_key: "sealing-secret".to_string(),
        refresh_state: Some("refresh-state-secret".to_string()),
        credential_generation: Some("generation-a".to_string()),
        account_id: Some("account-a".to_string()),
        refresh_attempt: Some(serde_json::json!({"accessToken": "journal-token-secret"})),
    };
    let shown = format!("{:?}", credentials);
    assert!(shown.contains("<redacted>"), "{shown}");
    for secret in [
        "access-token-secret",
        "refresh-token-secret",
        "offline-secret",
        "proof-secret",
        "signing-secret",
        "sealing-secret",
        "journal-token-secret",
        "refresh-state-secret",
    ] {
        assert!(!shown.contains(secret), "shows {secret}: {shown}");
    }
    for kept in [
        "d1",
        "box",
        "generation-a",
        "account-a",
        "2026-12-06T00:00:00+00:00",
    ] {
        assert!(shown.contains(kept), "{kept}: {shown}");
    }
    let grant = DeviceTokenGrant {
        grant: credentials.grant.clone(),
        replaced_device_id: Some("d0".to_string()),
    };
    let shown = format!("{grant:?}");
    assert!(!shown.contains("offline-secret"), "{shown}");
    assert!(!shown.contains("proof-secret"), "{shown}");
    assert!(shown.contains("d0"), "{shown}");
    let limit = Limit {
        reason: "device_limit".to_string(),
        management_token: "management-token-secret".to_string(),
        used: 3,
        limit: 3,
    };
    let shown = format!("{limit:?}");
    assert!(!shown.contains("management-token-secret"), "{shown}");
    assert!(shown.contains("device_limit"), "{shown}");
    let unchecked = Limit {
        reason: "limit-reason-secret".to_string(),
        management_token: "management-token-secret".to_string(),
        used: 0,
        limit: 1,
    };
    let shown = format!("{unchecked:?}");
    assert!(!shown.contains("limit-reason-secret"), "{shown}");
    assert!(!shown.contains("management-token-secret"), "{shown}");
    let wire = WireRefusal {
        code: "entitlement_required".to_string(),
        detail: Some(serde_json::json!({"managementToken": "wire-token-secret"})),
    };
    let shown = format!("{wire:?}");
    assert!(!shown.contains("wire-token-secret"), "{shown}");
    assert!(shown.contains("entitlement_required"), "{shown}");
    // The service's code is arbitrary text, so only a code mhc recognizes is printed.
    let unknown = WireRefusal {
        code: "code-with-wire-token-secret".to_string(),
        detail: None,
    };
    let shown = format!("{unknown:?}");
    assert!(!shown.contains("wire-token-secret"), "{shown}");
}

#[test]
fn an_api_refusal_never_shows_the_service_text_or_the_management_token() {
    let secrets = [
        "access-secret",
        "refresh-secret",
        "management-secret",
        "dc.device-code-secret",
        "retry-secret",
    ];
    let unknown_code = secrets[..4].join(":");
    let limit = Limit {
        reason: "device_limit".to_string(),
        management_token: "management-secret".to_string(),
        used: 3,
        limit: 3,
    };
    let context = RefusalContext {
        wire: Some(WireRefusal {
            code: unknown_code.clone(),
            detail: Some(serde_json::json!({"managementToken": "management-secret"})),
        }),
        ..RefusalContext::default()
    };
    let scenarios = [
        ("terminal", "reauth_required", 401, None),
        ("management", "entitlement_required", 403, Some(limit)),
        ("unknown-code", unknown_code.as_str(), 401, None),
    ];
    for (name, code, status, detail) in scenarios {
        let refusal = ApiRefusal::new(
            code,
            status,
            detail,
            Some("retry-secret".to_string()),
            context.clone(),
        );
        let shown = format!("{refusal} {refusal:?}");
        for secret in secrets {
            assert!(!shown.contains(secret), "{name} shows {secret}: {shown}");
        }
    }
}
