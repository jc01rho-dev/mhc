use super::engine::*;
use crate::definition::AbortSignal;
pub async fn search(
    request: GrepEngineRequest,
    signal: &AbortSignal,
) -> Result<GrepEngineResult, GrepEngineError> {
    if signal.is_aborted() {
        return Err(GrepEngineError::Aborted);
    }
    if request.pcre2 == Some(true) {
        return Err(GrepEngineError::UnsupportedRegex(
            "Native grep does not support PCRE2".into(),
        ));
    }
    let cancel = maho_grep::CancelToken::new(request.timeout_ms);
    let aborted = std::sync::Arc::clone(&cancel.aborted);
    let identities: Vec<String> = maho_machine_ops::identity_files_for_native_search()
        .await
        .map_err(|error| GrepEngineError::EngineUnavailable(error.message))?
        .into_iter()
        .map(|path| path.to_string_lossy().into_owned())
        .collect();
    let mut excluded = Vec::new();
    for path in &request.paths {
        let policy = maho_machine_ops::identity_walk(std::path::Path::new(path))
            .await
            .map_err(|error| GrepEngineError::EngineUnavailable(error.message))?;
        for dir in policy.dirs {
            let dir = dir.to_string_lossy().into_owned();
            if !excluded.contains(&dir) {
                excluded.push(dir);
            }
        }
    }
    let mut operation = tokio::task::spawn_blocking(move || {
        maho_grep::search_guarded(&request, &cancel, &identities, &excluded)
    });
    tokio::select! {
        result = &mut operation => result.map_err(|e| GrepEngineError::EngineUnavailable(e.to_string()))?,
        () = signal.cancelled() => {
            aborted.store(true, std::sync::atomic::Ordering::Release);
            match operation.await.map_err(|e| GrepEngineError::EngineUnavailable(e.to_string()))? {
                Ok(_) | Err(GrepEngineError::Aborted) => {},
                Err(error) => return Err(error),
            }
            Err(GrepEngineError::Aborted)
        }
    }
}
