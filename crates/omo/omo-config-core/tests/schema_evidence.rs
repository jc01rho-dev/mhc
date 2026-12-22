//! Port of `packages/omo-config-core/src/schema/evidence.ts` and its `resolveEvidenceRetentionDays`
//! contract (omo #10799, `3a3e336c01` and `42799a27b7`).

use omo_config_core::internal::validate::safe_parse;
use omo_config_core::{
    DEFAULT_EVIDENCE_RETENTION_DAYS, DIAGNOSTIC_DEPRECATED_KEYS, DIAGNOSTIC_INVALID_VALUE,
    DIAGNOSTIC_PARSE, DIAGNOSTIC_PROFILE, DIAGNOSTIC_READ, DIAGNOSTIC_UNKNOWN_KEYS,
    DIAGNOSTIC_VALIDATION, LoadOmoConfigResult, OmoConfigDiagnostic, omo_config_layer_schema,
    omo_config_profile_schema, omo_config_schema, omo_evidence_settings_schema,
    omo_typed_harness_config_schema, resolve_evidence_retention_days,
};
use serde_json::{Map, json};

fn parsed(value: serde_json::Value) -> serde_json::Value {
    safe_parse(&omo_evidence_settings_schema(), &value)
        .unwrap_or_else(|issues| panic!("expected a valid evidence setting, got {issues:?}"))
}

#[test]
fn evidence_retention_accepts_zero_and_a_positive_integer_and_rejects_invalid_values() {
    for value in [
        json!({}),
        json!({ "retention_days": 0 }),
        json!({ "retention_days": 30 }),
    ] {
        assert!(
            safe_parse(&omo_evidence_settings_schema(), &value).is_ok(),
            "expected {value} to be accepted"
        );
    }
    for value in [
        json!({ "retention_days": -1 }),
        json!({ "retention_days": 1.5 }),
        json!({ "retention_days": "7" }),
        json!({ "unexpected": true }),
    ] {
        assert!(
            safe_parse(&omo_evidence_settings_schema(), &value).is_err(),
            "expected {value} to be rejected"
        );
    }
    assert_eq!(
        parsed(json!({ "retention_days": 7 }))["retention_days"],
        json!(7)
    );
}

#[test]
fn evidence_retention_survives_every_config_layer() {
    let evidence = json!({ "retention_days": 7 });
    for schema in [
        omo_config_schema(),
        omo_config_layer_schema(),
        omo_config_profile_schema(),
        omo_typed_harness_config_schema(),
    ] {
        let value = safe_parse(&schema, &json!({ "evidence": evidence.clone() }))
            .expect("valid evidence setting");
        assert_eq!(value["evidence"], evidence);
        assert!(
            safe_parse(&schema, &json!({ "evidence": { "retention_days": -1 } })).is_err(),
            "a negative retention is refused at every layer"
        );
        assert!(
            safe_parse(&schema, &json!({ "evidence": { "unexpected": true } })).is_err(),
            "an unknown key under evidence is refused at every layer"
        );
    }
}

fn loaded_with(
    evidence: Option<serde_json::Value>,
    diagnostics: Vec<OmoConfigDiagnostic>,
) -> LoadOmoConfigResult {
    let mut config = Map::new();
    if let Some(evidence) = evidence {
        config.insert("evidence".into(), evidence);
    }
    LoadOmoConfigResult {
        config,
        diagnostics,
        layers: Vec::new(),
        profile: None,
        sources: Vec::new(),
    }
}

fn diagnostic(kind: &'static str, message: &str) -> OmoConfigDiagnostic {
    OmoConfigDiagnostic {
        kind,
        path: "/project/.omo/omo.jsonc".into(),
        message: message.into(),
        issue_paths: Vec::new(),
    }
}

#[test]
fn retention_days_defaults_to_thirty_and_reads_the_evidence_section() {
    assert_eq!(
        resolve_evidence_retention_days(&loaded_with(None, Vec::new())),
        Ok(DEFAULT_EVIDENCE_RETENTION_DAYS)
    );
    assert_eq!(
        resolve_evidence_retention_days(&loaded_with(
            Some(json!({ "retention_days": 7 })),
            Vec::new()
        )),
        Ok(7)
    );
    assert_eq!(
        resolve_evidence_retention_days(&loaded_with(
            Some(json!({ "retention_days": 0 })),
            Vec::new()
        )),
        Ok(0)
    );
}

#[test]
fn retention_days_refuses_a_load_that_dropped_a_file_or_a_value() {
    for kind in [
        DIAGNOSTIC_INVALID_VALUE,
        DIAGNOSTIC_PARSE,
        DIAGNOSTIC_PROFILE,
        DIAGNOSTIC_READ,
        DIAGNOSTIC_VALIDATION,
    ] {
        let error = resolve_evidence_retention_days(&loaded_with(
            Some(json!({ "retention_days": 0 })),
            vec![diagnostic(kind, "the broken file")],
        ))
        .expect_err("a dropped file or value must skip the sweep");
        assert!(error.contains("the broken file"), "{kind}: {error}");
    }
}

#[test]
fn retention_days_ignores_unknown_and_deprecated_key_diagnostics() {
    for kind in [DIAGNOSTIC_UNKNOWN_KEYS, DIAGNOSTIC_DEPRECATED_KEYS] {
        assert_eq!(
            resolve_evidence_retention_days(&loaded_with(
                Some(json!({ "retention_days": 12 })),
                vec![diagnostic(kind, "ignored")],
            )),
            Ok(12)
        );
    }
}
