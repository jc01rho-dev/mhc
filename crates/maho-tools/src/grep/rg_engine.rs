use crate::{definition::AbortSignal, grep::engine::*};
use std::time::{Duration, Instant};

/// senpi `RgEngineOptions`; the process and clock seams are the native `run`/`Instant`.
#[derive(Clone, Copy, Debug, Default)]
pub struct RgEngineOptions {
    /// Batches per-file arguments under this many command-line characters instead of the platform budget.
    pub batch_budget: Option<usize>,
}

/// How many candidates at the head of `ordered` a resume cursor has already covered: every candidate
/// whose display path sorts (bytes) at or before the cursor. Ordinals stay global, so the remaining
/// candidates keep the positions the walk position and counts describe (#7252/#8031).
fn covered_prefix(ordered: &[super::rg::enumerate::Candidate], cursor: &str) -> usize {
    ordered.partition_point(|candidate| {
        super::rg::paths::path_order(&candidate.display, cursor).is_le()
    })
}

/// A recursive rg walk per ordered segment, never a second implementation of ignore rules.
pub async fn search(
    request: GrepEngineRequest,
    signal: &AbortSignal,
) -> Result<GrepEngineResult, GrepEngineError> {
    search_with_options(request, signal, RgEngineOptions::default()).await
}

pub async fn search_with_options(
    request: GrepEngineRequest,
    signal: &AbortSignal,
    options: RgEngineOptions,
) -> Result<GrepEngineResult, GrepEngineError> {
    let started = Instant::now();
    let timeout = request.timeout_ms.unwrap_or(30000);
    let deadline = started + Duration::from_millis(u64::from(timeout));
    let mut result = GrepEngineResult {
        matches: Vec::new(),
        file_counts: Vec::new(),
        counts: maho_grep::GrepCounts {
            matches: if request.mode == Some(GrepMode::Files) {
                None
            } else {
                Some(0)
            },
            files: 0,
            exact: true,
        },
        files_searched: 0,
        files_total: None,
        resume_after: None,
        limit_reached: false,
        per_file_limit_reached: false,
        skipped_binary: 0,
        missing_paths: Vec::new(),
        warnings: Vec::new(),
        timed_out: false,
        elapsed_ms: 0.0,
        effective_pattern: request.pattern.clone(),
        pattern_kind: if request.literal == Some(true) {
            "literal"
        } else {
            "regex"
        }
        .into(),
        regex_engine: if request.pcre2 == Some(true) {
            "pcre2"
        } else {
            "rust"
        }
        .into(),
    };
    let platform = super::rg::argv::platform();
    if let Some(overflow) =
        super::rg::argv::command_line_overflow(std::slice::from_ref(&request.pattern), platform)
    {
        return Err(GrepEngineError::InvalidPattern(format!(
            "Pattern is too long to pass to ripgrep: {overflow}. Shorten it."
        )));
    }
    let mut ordered: Vec<super::rg::enumerate::Candidate> = Vec::new();
    let mut walked = false;
    let mut skipped = 0usize;
    let work = async {
        super::rg::process::check(deadline, signal)?;
        let roots = super::rg::enumerate::resolve_roots(&request, &mut result).await?;
        super::rg::process::check(deadline, signal)?;
        let guard = super::roots::IdentityGuard::load().await?;
        let walk = super::rg::args::walker_flags(&request);
        let matcher = super::rg::args::matcher_flags(&request);
        ordered = super::rg::enumerate::enumerate_candidates(
            &roots,
            std::path::Path::new(&request.cwd),
            &walk,
            &mut result,
            options.batch_budget,
            deadline,
            signal,
            &guard.dirs,
            |canonical, metadata| guard.hides(canonical, metadata),
        )
        .await?;
        // Identities are dropped while the candidates are collected (senpi#7528): before the ordinals, the binary scan
        // and the search name any file, so rg is only ever handed files that survive. The `--files` listing still
        // walks identity directories, reading directory entries and ignore files but no file contents.
        walked = true;
        skipped = request
            .resume_after
            .as_ref()
            .map_or(0, |cursor| covered_prefix(&ordered, cursor));
        // Ordinals stay global, so the walk position and counts cover the prefix an earlier call already searched.
        result.files_searched = u32::try_from(skipped).unwrap_or(u32::MAX);
        result.skipped_binary = u32::try_from(
            ordered[skipped..]
                .iter()
                .filter(|candidate| candidate.binary)
                .count(),
        )
        .unwrap_or(u32::MAX);
        super::rg::segments::search_segments(
            &ordered[skipped..],
            &request,
            &walk,
            &matcher,
            &mut result,
            options.batch_budget,
            deadline,
            signal,
        )
        .await
    }
    .await;
    match work {
        Err(GrepEngineError::EngineUnavailable(message)) if message == "TIMED_OUT" => {
            result.timed_out = true;
            result.warnings.push(maho_grep::GrepWarning {
                path: None,
                code: "TIMED_OUT".into(),
                message: format!(
                    "Timed out after {timeout} ms; showing the completed ordered prefix."
                ),
            });
        }
        Err(error) => return Err(error),
        Ok(()) => {}
    }
    // A timed-out walk returns no candidates, so its total is unknown.
    result.files_total = walked.then(|| u32::try_from(ordered.len()).unwrap_or(u32::MAX));
    if result.files_total != Some(result.files_searched) {
        // Everything up to the cursor is covered; the cursor resumes right after the last covered file.
        result.resume_after = if result.files_searched as usize > skipped {
            ordered
                .get(result.files_searched as usize - 1)
                .map(|candidate| candidate.display.clone())
        } else {
            request.resume_after.clone()
        };
    }
    result.counts.exact =
        !result.limit_reached && !result.per_file_limit_reached && !result.timed_out;
    result.elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
    Ok(result)
}
