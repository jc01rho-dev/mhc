//! Port of senpi `websearch/websearch/project-config-trust.ts` (`8e1723e7af`, `29e148b912`).
use super::{config, types::ConfigLoadResult};
use maho_ext_api::ExtensionFailure;
use std::{future::Future, path::Path};

/// senpi `searchableConfig`: the config a search may run on. One loaded from the project's websearch.json (in `cwd`)
/// sends the project's key to the project's endpoint, so the search is a gated action: only then is the trust read
/// fresh (`fresh_trust`), and unless that read says trusted the search runs on the user's own config. A context with
/// no fresh read (`None`) does not keep the project's config either, and a fresh read that fails rejects, so nothing
/// is sent.
pub async fn searchable_config(
    loaded: ConfigLoadResult,
    cwd: &Path,
    home: &Path,
    fresh_trust: Option<impl Future<Output = Result<bool, ExtensionFailure>>>,
) -> Result<ConfigLoadResult, ExtensionFailure> {
    let source = match &loaded {
        ConfigLoadResult::Ok { source, .. } => Some(source.as_str()),
        ConfigLoadResult::Err { source, .. } => source.as_deref(),
    };
    let from_project = source.is_some_and(|source| {
        config::project_websearch_config_paths(cwd)
            .iter()
            .any(|path| path.to_string_lossy() == source)
    });
    if !from_project {
        return Ok(loaded);
    }
    let trusted = match fresh_trust {
        Some(read) => read.await?,
        None => false,
    };
    if trusted {
        return Ok(loaded);
    }
    config::load_websearch_config_for(cwd, home, false)
        .await
        .map_err(|error| ExtensionFailure::new(error.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn project_and_home_configs() -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
        let temp = tempfile::tempdir().expect("tempdir");
        let (cwd, home) = (temp.path().join("project"), temp.path().join("home"));
        let config = serde_json::json!({"provider": "duckduckgo-html"}).to_string();
        std::fs::create_dir_all(cwd.join(".senpi")).expect("mkdir project");
        std::fs::create_dir_all(&home).expect("mkdir home");
        std::fs::write(cwd.join(".senpi/websearch.json"), &config).expect("write project config");
        std::fs::write(home.join("websearch.json"), &config).expect("write home config");
        (temp, cwd, home)
    }

    fn source(loaded: &ConfigLoadResult) -> Option<&str> {
        match loaded {
            ConfigLoadResult::Ok { source, .. } => Some(source.as_str()),
            ConfigLoadResult::Err { .. } => None,
        }
    }

    type FreshTrust = std::future::Ready<Result<bool, ExtensionFailure>>;

    fn read(answer: Result<bool, ExtensionFailure>) -> Option<FreshTrust> {
        Some(std::future::ready(answer))
    }

    #[tokio::test]
    async fn a_search_on_the_projects_config_keeps_it_only_while_a_fresh_read_says_trusted() {
        let (_temp, cwd, home) = project_and_home_configs();
        let project_file = cwd
            .join(".senpi/websearch.json")
            .to_string_lossy()
            .into_owned();
        let home_file = home.join("websearch.json").to_string_lossy().into_owned();
        let loaded = config::load_websearch_config_for(&cwd, &home, true)
            .await
            .expect("load");
        let trusted = searchable_config(loaded.clone(), &cwd, &home, read(Ok(true)))
            .await
            .expect("trusted");
        let withdrawn = searchable_config(loaded.clone(), &cwd, &home, read(Ok(false)))
            .await
            .expect("withdrawn");
        let without_fresh_read = searchable_config(loaded.clone(), &cwd, &home, None::<FreshTrust>)
            .await
            .expect("no fresh read");
        let unreadable = searchable_config(
            loaded,
            &cwd,
            &home,
            read(Err(ExtensionFailure::new("torn trust store"))),
        )
        .await;
        assert_eq!(
            (
                source(&trusted),
                source(&withdrawn),
                source(&without_fresh_read),
                unreadable.is_err(),
            ),
            (
                Some(project_file.as_str()),
                Some(home_file.as_str()),
                Some(home_file.as_str()),
                true,
            )
        );
    }

    #[tokio::test]
    async fn a_search_on_the_users_own_config_never_reads_the_trust() {
        let (_temp, cwd, home) = project_and_home_configs();
        let home_file = home.join("websearch.json").to_string_lossy().into_owned();
        let loaded = config::load_websearch_config_for(&cwd, &home, false)
            .await
            .expect("load");
        let kept = searchable_config(
            loaded,
            &cwd,
            &home,
            read(Err(ExtensionFailure::new("read only when gated"))),
        )
        .await
        .expect("not gated");
        assert_eq!(source(&kept), Some(home_file.as_str()));
    }
}
