use crate::model_config_schema::validate_models_config;
pub use crate::model_config_schema::{
    ModelsJsonModel, ModelsJsonModelOverride, ModelsJsonProvider,
};
use crate::models_json_migration::{ModelsJsonMigration, migrate_models_json_provider_ids};
use indexmap::IndexMap;
use maho_ai::legacy_provider_ids::normalize_provider_id;
use std::{collections::HashSet, path::Path};

#[derive(Debug, Clone, Default)]
pub struct ModelConfig {
    providers: IndexMap<String, ModelsJsonProvider>,
    disabled_providers: HashSet<String>,
    error: Option<String>,
    warnings: Vec<String>,
    /// The models.json text this config was read from; `None` when there was no file to read (senpi#7645).
    source: Option<String>,
}

/// Whether `content` holds nothing but whitespace and comments after its BOM: an empty models.json declares no
/// providers, like a missing one (oh-my-openagent#14414).
pub fn is_blank_jsonc(content: &str) -> bool {
    let mut chars = content.trim_start_matches('\u{feff}').chars().peekable();
    while let Some(character) = chars.next() {
        match (character, chars.peek()) {
            (c, _) if c.is_whitespace() => {}
            ('/', Some('/')) => {
                for rest in chars.by_ref() {
                    if rest == '\n' {
                        break;
                    }
                }
            }
            ('/', Some('*')) => {
                chars.next();
                let mut previous = ' ';
                let mut closed = false;
                for rest in chars.by_ref() {
                    if previous == '*' && rest == '/' {
                        closed = true;
                        break;
                    }
                    previous = rest;
                }
                // An unterminated block comment is a broken file, not a blank one.
                if !closed {
                    return false;
                }
            }
            _ => return false,
        }
    }
    true
}

impl ModelConfig {
    pub fn parse(content: &str, path: &str) -> Self {
        if is_blank_jsonc(content) {
            return Self::default();
        }
        let parsed = match crate::settings_manager::parse_settings_json(content) {
            Ok(value) => serde_json::Value::Object(value),
            Err(error) => {
                return Self {
                    error: Some(format!(
                        "Failed to parse models.json: {error}\n\nFile: {path}"
                    )),
                    ..Self::default()
                };
            }
        };
        let config = match validate_models_config(parsed) {
            Ok(value) => value,
            Err(error) => {
                return Self {
                    error: Some(format!(
                        "Invalid models.json schema:\n  - {error}\n\nFile: {path}"
                    )),
                    ..Self::default()
                };
            }
        };
        let mut providers = IndexMap::new();
        for (id, mut provider) in config.providers {
            let canonical = normalize_provider_id(&id);
            if canonical != id && providers.contains_key(&canonical) {
                continue;
            }
            crate::model_reference_origins::remember_model_reference_origins(
                &mut provider,
                path,
                &id,
            );
            providers.insert(canonical, provider);
        }
        Self {
            providers: providers.clone(),
            disabled_providers: config
                .disabled_providers
                .unwrap_or_default()
                .iter()
                .map(|id| normalize_provider_id(id))
                .collect(),
            warnings: crate::provider_base_url_notice::fixed_address_base_url_notices(&providers),
            ..Self::default()
        }
    }

    fn parse_and_migrate(content: &str, path: &Path, allow_migration: bool) -> Self {
        let mut config = Self::parse(content, &path.to_string_lossy());
        config.source = Some(content.to_owned());
        if config.error.is_some() || !allow_migration {
            return config;
        }
        if let ModelsJsonMigration::Failed { renamed, reason } =
            migrate_models_json_provider_ids(path, content)
        {
            config.warnings.push(format!("models.json uses renamed provider ids ({}) and could not be updated automatically: {reason}. They still work, but update the file to the new ids.", renamed.join(", ")));
        }
        config
    }

    pub fn load_sync(path: Option<&Path>) -> Self {
        Self::load_sync_with_migration(path, true)
    }

    pub fn load_sync_with_migration(path: Option<&Path>, allow_migration: bool) -> Self {
        let Some(path) = path else {
            return Self::default();
        };
        match std::fs::read_to_string(path) {
            Ok(content) => Self::parse_and_migrate(&content, path, allow_migration),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Self::default(),
            Err(error) => Self {
                error: Some(format!(
                    "Failed to load models.json: {error}\n\nFile: {}",
                    path.display()
                )),
                ..Self::default()
            },
        }
    }

    pub async fn load(path: Option<&Path>) -> Self {
        Self::load_with_migration(path, true).await
    }

    pub async fn load_with_migration(path: Option<&Path>, allow_migration: bool) -> Self {
        let Some(path) = path else {
            return Self::default();
        };
        match tokio::fs::read_to_string(path).await {
            Ok(content) => Self::parse_and_migrate(&content, path, allow_migration),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Self::default(),
            Err(error) => Self {
                error: Some(format!(
                    "Failed to load models.json: {error}\n\nFile: {}",
                    path.display()
                )),
                ..Self::default()
            },
        }
    }

    /// Whether both configs were read from the same models.json text, so reloading composes nothing new
    /// (senpi `readsSameFileAs`, senpi#7645).
    pub fn reads_same_file_as(&self, other: &Self) -> bool {
        self.source == other.source
    }

    pub fn get_provider(&self, id: &str) -> Option<&ModelsJsonProvider> {
        self.providers.get(id)
    }
    pub fn get_provider_ids(&self) -> Vec<&str> {
        self.providers.keys().map(String::as_str).collect()
    }
    pub fn is_provider_disabled(&self, id: &str) -> bool {
        self.disabled_providers.contains(id)
            || self
                .providers
                .get(id)
                .is_some_and(|p| p.disabled == Some(true))
    }
    /// senpi `keepingDisabledProvidersOf` (senpi#3503, senpi#7358): `self` rebuilt keeping `previous`'s disabled
    /// providers, so a models.json that fails to load never re-enables a provider the last good config disabled.
    /// A clean load is taken as written (it replaces), so this only carries previous disables over a failed load.
    pub fn keeping_disabled_providers_of(&self, previous: &ModelConfig) -> ModelConfig {
        if self.error.is_none() {
            return self.clone();
        }
        let mut disabled = previous.disabled_providers.clone();
        for (provider_id, provider) in &previous.providers {
            if provider.disabled == Some(true) {
                disabled.insert(provider_id.clone());
            }
        }
        ModelConfig {
            providers: self.providers.clone(),
            disabled_providers: disabled,
            error: self.error.clone(),
            warnings: self.warnings.clone(),
            source: self.source.clone(),
        }
    }
    pub fn get_error(&self) -> Option<&str> {
        self.error.as_deref()
    }
    pub fn get_warnings(&self) -> &[String] {
        &self.warnings
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// senpi#3503 (#7358): a disabled provider stays disabled for every request and every refresh, and a
    /// models.json that fails to load never silently re-enables it.
    #[test]
    fn a_failed_models_load_keeps_the_previous_disabled_providers() {
        let good = ModelConfig::parse(
            r#"{"providers":{"alpha":{"api":"openai-completions","baseUrl":"https://alpha.example.test"},"beta":{"api":"openai-completions","baseUrl":"https://beta.example.test"}},"disabledProviders":["alpha"]}"#,
            "/tmp/models.json",
        );
        assert!(good.is_provider_disabled("alpha"));
        assert!(!good.is_provider_disabled("beta"));
        // A broken file keeps the previous holds.
        let bad = ModelConfig::parse("{", "/tmp/models.json");
        assert!(bad.get_error().is_some());
        let kept = bad.keeping_disabled_providers_of(&good);
        assert!(kept.is_provider_disabled("alpha"));
        assert!(!kept.is_provider_disabled("beta"));
        // A provider disabled through its own flag is kept as well.
        let flagged = ModelConfig::parse(
            r#"{"providers":{"alpha":{"api":"openai-completions","baseUrl":"https://alpha.example.test","disabled":true}}}"#,
            "/tmp/models.json",
        );
        assert!(flagged.is_provider_disabled("alpha"));
        let kept =
            ModelConfig::parse("{", "/tmp/models.json").keeping_disabled_providers_of(&flagged);
        assert!(kept.is_provider_disabled("alpha"));
        // A clean load is taken as written: an explicit re-enable holds.
        let clean = ModelConfig::parse(
            r#"{"providers":{"alpha":{"api":"openai-completions","baseUrl":"https://alpha.example.test"},"beta":{"api":"openai-completions","baseUrl":"https://beta.example.test"}}}"#,
            "/tmp/models.json",
        );
        assert!(
            !clean
                .keeping_disabled_providers_of(&good)
                .is_provider_disabled("alpha")
        );
        // (kept only on a failed load; a clean load replaces.)
        assert!(clean.get_error().is_none());
    }

    /// oh-my-openagent#14414: an empty or whitespace-only models.json declares no providers, like a missing one.
    #[test]
    fn an_empty_models_json_declares_no_providers_and_is_not_an_error() {
        for content in [
            "",
            "  \n\t ",
            "\u{feff}",
            "// only a comment\n",
            "/* block */\n",
        ] {
            let config = ModelConfig::parse(content, "/tmp/models.json");
            assert!(config.get_error().is_none(), "{content:?}");
            assert!(config.get_provider_ids().is_empty(), "{content:?}");
        }
        assert!(
            ModelConfig::parse("{", "/tmp/models.json")
                .get_error()
                .is_some_and(|error| error.contains("/tmp/models.json"))
        );
        // An unterminated block comment is a broken file, not a blank one.
        assert!(
            ModelConfig::parse("/* never closed", "/tmp/models.json")
                .get_error()
                .is_some_and(|error| error.contains("/tmp/models.json"))
        );
    }

    /// senpi#3503 (#7358): a legacy spelling in `disabledProviders` describes the same provider the registry
    /// now holds under its canonical id, because the config normalizes both sides.
    #[test]
    fn a_legacy_spelling_in_disabled_providers_disables_the_canonical_provider() {
        let config = ModelConfig::parse(
            r#"{"providers":{},"disabledProviders":["openai-codex"]}"#,
            "/tmp/models.json",
        );
        assert!(config.get_error().is_none());
        assert!(config.is_provider_disabled("chatgpt-subscription"));
    }
}
