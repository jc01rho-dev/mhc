//! Port of senpi `packages/ai/src/utils/transport-keep-alive-routes.ts`.
//!
//! Routes whose servers send bytes while the model is still thinking: Anthropic `ping` events,
//! OpenAI SSE comments, Codex SSE. On these, a connection that delivers nothing at all is
//! dead, so the transport-silence bound may end the attempt early (senpi#4608). An
//! OpenAI-compatible gateway on another host may be legitimately silent before its first
//! token, so it keeps only the long stream-start bound.

use crate::model::Model;

/// Whether this route sends keep-alive bytes while the model thinks.
pub fn sends_transport_keep_alives(model: &Model) -> bool {
    match model.api.as_str() {
        "anthropic-messages" | "openai-codex-responses" => true,
        "openai-responses" | "openai-completions" => is_native_openai_host(&model.base_url),
        _ => false,
    }
}

fn is_native_openai_host(base_url: &str) -> bool {
    if base_url.is_empty() {
        return true;
    }
    match url::Url::parse(base_url) {
        Ok(parsed) => match parsed.host_str() {
            Some(host) => host == "api.openai.com" || host.ends_with(".api.openai.com"),
            None => false,
        },
        Err(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model(api: &str, base_url: &str) -> Model {
        let mut model = crate::models_generated::get_builtin_model("openai", "gpt-5.4")
            .expect("builtin model")
            .clone();
        model.api = api.to_owned();
        model.base_url = base_url.to_owned();
        model
    }

    #[test]
    fn keep_alive_routes_match_upstream() {
        for (api, base_url, expected) in [
            ("anthropic-messages", "https://api.anthropic.com", true),
            (
                "anthropic-messages",
                "https://relay.example/anthropic",
                true,
            ),
            (
                "openai-codex-responses",
                "https://chatgpt.com/backend-api",
                true,
            ),
            ("openai-responses", "https://api.openai.com/v1", true),
            ("openai-completions", "https://api.openai.com/v1", true),
            ("openai-completions", "https://us.api.openai.com/v1", true),
            ("openai-completions", "https://gateway.example/v1", false),
            ("openai-responses", "http://localhost:11434/v1", false),
            ("openai-completions", "not a url", false),
            (
                "google-generative-ai",
                "https://generativelanguage.googleapis.com",
                false,
            ),
        ] {
            assert_eq!(
                sends_transport_keep_alives(&model(api, base_url)),
                expected,
                "{api} at {base_url}"
            );
        }
    }
}
