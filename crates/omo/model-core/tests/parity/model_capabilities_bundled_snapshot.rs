use model_core::CapabilitySource;
use model_core::GetModelCapabilitiesInput;
use model_core::ModelCapabilitiesSnapshot;
use model_core::ModelCapabilitiesSnapshotEntry;
use model_core::ResolutionMode;
use model_core::SnapshotLimit;
use model_core::SnapshotModalities;
use model_core::SnapshotSource;
use model_core::get_bundled_model_capabilities_snapshot;
use model_core::get_model_capabilities;
use pretty_assertions::assert_eq;

use crate::support::bundled_snapshot;

#[test]
fn keeps_gpt_4_1_openai_variants_marked_as_supporting_tool_calls() {
    let bundled_snapshot = bundled_snapshot();

    for model_id in [
        "openai/gpt-4.1",
        "openai/gpt-4.1-mini",
        "openai/gpt-4.1-nano",
    ] {
        let result = get_model_capabilities(GetModelCapabilitiesInput {
            provider_id: "openai",
            model_id,
            bundled_snapshot: Some(&bundled_snapshot),
            ..Default::default()
        });

        assert_eq!(result.tool_call, Some(true), "{model_id}");
        assert_eq!(
            result.diagnostics.resolution_mode,
            ResolutionMode::SnapshotBacked,
            "{model_id}"
        );
        assert_eq!(
            result.diagnostics.snapshot,
            SnapshotSource::BundledSnapshot,
            "{model_id}"
        );
        assert_eq!(
            result.diagnostics.tool_call,
            CapabilitySource::BundledSnapshot,
            "{model_id}"
        );
    }
}

#[test]
fn registers_claude_fable_5_2_with_its_launch_limits_and_modalities() {
    let snapshot = get_bundled_model_capabilities_snapshot(&ModelCapabilitiesSnapshot::default());

    assert_eq!(
        snapshot.models.get("claude-fable-5-2"),
        Some(&ModelCapabilitiesSnapshotEntry {
            id: "claude-fable-5-2".to_string(),
            family: Some("claude-fable".to_string()),
            reasoning: Some(true),
            temperature: Some(false),
            tool_call: Some(true),
            modalities: Some(SnapshotModalities {
                input: Some(vec![
                    "text".to_string(),
                    "image".to_string(),
                    "pdf".to_string(),
                ]),
                output: Some(vec!["text".to_string()]),
            }),
            limit: Some(SnapshotLimit {
                context: Some(1_000_000),
                input: None,
                output: Some(128_000),
            }),
        })
    );
}

#[test]
fn registers_claude_opus_5_6_with_its_launch_limits_and_modalities() {
    let snapshot = get_bundled_model_capabilities_snapshot(&ModelCapabilitiesSnapshot::default());

    assert_eq!(
        snapshot.models.get("claude-opus-5-6"),
        Some(&ModelCapabilitiesSnapshotEntry {
            id: "claude-opus-5-6".to_string(),
            family: Some("claude-opus".to_string()),
            reasoning: Some(true),
            temperature: Some(false),
            tool_call: Some(true),
            modalities: Some(SnapshotModalities {
                input: Some(vec![
                    "text".to_string(),
                    "image".to_string(),
                    "pdf".to_string(),
                ]),
                output: Some(vec!["text".to_string()]),
            }),
            limit: Some(SnapshotLimit {
                context: Some(1_000_000),
                input: None,
                output: Some(128_000),
            }),
        })
    );
}

#[test]
fn registers_gpt_6_3_astra_with_its_launch_limits_and_modalities() {
    let snapshot = get_bundled_model_capabilities_snapshot(&ModelCapabilitiesSnapshot::default());

    for (model_id, temperature, input) in [
        (
            "gpt-6.3-astra",
            false,
            vec!["text", "image", "pdf", "audio"],
        ),
        (
            "openai/gpt-6.3-astra",
            false,
            vec!["text", "image", "pdf", "audio"],
        ),
        (
            "openai/gpt-6.3-astra-fast",
            true,
            vec!["text", "image", "pdf"],
        ),
    ] {
        assert_eq!(
            snapshot.models.get(model_id),
            Some(&ModelCapabilitiesSnapshotEntry {
                id: model_id.to_string(),
                family: Some("gpt-astra".to_string()),
                reasoning: Some(true),
                temperature: Some(temperature),
                tool_call: Some(true),
                modalities: Some(SnapshotModalities {
                    input: Some(input.iter().map(|value| (*value).to_string()).collect()),
                    output: Some(vec!["text".to_string()]),
                }),
                limit: Some(SnapshotLimit {
                    context: Some(1_050_000),
                    input: Some(922_000),
                    output: Some(128_000),
                }),
            }),
            "{model_id}"
        );
    }
}
