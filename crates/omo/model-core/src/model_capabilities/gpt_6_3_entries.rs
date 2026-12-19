//! GPT-6.3 Astra capability rows (port of `model-capabilities/gpt-6-3-entries.ts`).

use std::sync::LazyLock;

use indexmap::IndexMap;

use super::types::ModelCapabilitiesSnapshotEntry;
use super::types::SnapshotLimit;
use super::types::SnapshotModalities;

fn strings(values: &[&str]) -> Option<Vec<String>> {
    Some(values.iter().map(|value| (*value).to_string()).collect())
}

// GPT-6.3 Astra (developers.openai.com/api/docs/models/gpt-6.3-astra, 2026-12-12): 1,050,000
// context, 922,000 max input, 128,000 max output. The bare and OpenAI-namespaced rows take text,
// image, pdf and audio input; the Fast tier takes text, image and pdf.
fn gpt_6_3_astra_entry(
    id: &str,
    input: &[&str],
    temperature: bool,
) -> ModelCapabilitiesSnapshotEntry {
    ModelCapabilitiesSnapshotEntry {
        id: id.to_string(),
        family: Some("gpt-astra".to_string()),
        reasoning: Some(true),
        temperature: Some(temperature),
        tool_call: Some(true),
        modalities: Some(SnapshotModalities {
            input: strings(input),
            output: strings(&["text"]),
        }),
        limit: Some(SnapshotLimit {
            context: Some(1_050_000),
            input: Some(922_000),
            output: Some(128_000),
        }),
    }
}

pub static GPT_6_3_MODEL_CAPABILITIES: LazyLock<IndexMap<String, ModelCapabilitiesSnapshotEntry>> =
    LazyLock::new(|| {
        [
            gpt_6_3_astra_entry("gpt-6.3-astra", &["text", "image", "pdf", "audio"], false),
            gpt_6_3_astra_entry(
                "openai/gpt-6.3-astra",
                &["text", "image", "pdf", "audio"],
                false,
            ),
            gpt_6_3_astra_entry("openai/gpt-6.3-astra-fast", &["text", "image", "pdf"], true),
        ]
        .into_iter()
        .map(|entry| (entry.id.clone(), entry))
        .collect()
    });
