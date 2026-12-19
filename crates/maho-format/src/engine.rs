//! One tool result end to end (spec §1-§6).
use crate::MUTATION_TOOLS;
use crate::detect::{FormatterKind, Markers, prettier_or_bun};
use crate::lsp::{LspFormat, NoLsp};
use crate::paths::{collect_paths, display_relative, normalize, resolve};
use crate::run::{Host, RunOutcome, SharedRuns};
use crate::settings::{Mode, Settings, language_of};
use futures::stream::{FuturesUnordered, StreamExt};
use serde_json::Value;
use std::collections::HashSet;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

const GIT_TIMEOUT: Duration = Duration::from_secs(10);
/// Lanes of one call formatted at the same time.
const FORMAT_CONCURRENCY: usize = 4;

/// One successful tool result to format.
#[derive(Clone, Debug)]
pub struct FormatRequest {
    pub tool_name: String,
    pub input: Value,
    /// The tool result's details (the per-file list of `apply_patch`).
    pub details: Option<Value>,
    pub cwd: PathBuf,
    pub session_id: String,
    /// `None` reads `formatOnMutation` from the merged config of `cwd`.
    pub settings: Option<Settings>,
    /// Whether the person trusts the project in `cwd`. Only then are formatters looked up in its
    /// `node_modules/.bin` directories and its LSP settings applied.
    pub project_trusted: bool,
}

/// What to do with the tool result.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FormatReport {
    /// Text blocks to append, in file order.
    pub blocks: Vec<String>,
    /// Mark the tool result as an error (a required formatter is missing).
    pub is_error: bool,
    /// Warnings to log now (each one at most once per session and formatter).
    pub warnings: Vec<String>,
}

/// Shared state across tool results: process host, LSP path, in-flight runs, issued warnings.
pub struct FormatEngine {
    pub host: Arc<Host>,
    lsp: Arc<dyn LspFormat>,
    runs: SharedRuns,
    warned: Mutex<HashSet<(String, String)>>,
}

impl Default for FormatEngine {
    fn default() -> Self {
        Self::new(Arc::new(Host::default()), Arc::new(NoLsp))
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Block appended for a formatted file.
pub fn formatted_block(
    path: &str,
    formatter: &str,
    added: usize,
    removed: usize,
    tool: &str,
) -> String {
    format!(
        "{formatter} reformatted {path} (+{added}/-{removed} lines) after {tool}; the file on disk \
         now differs from what {tool} wrote, so read it again before editing it."
    )
}

/// Text appended when a required formatter is missing.
pub fn missing_block(path: &str, formatter: &str) -> String {
    format!(
        "Formatting is required but the formatter {formatter} was not found, so {path} was not \
         formatted."
    )
}

/// Warning logged once per session when a formatter is missing in best-effort mode.
pub fn missing_warning(formatter: &str) -> String {
    format!("Formatter {formatter} not found; changed files are left unformatted.")
}

/// `git` on the process `PATH`, not on the host's formatter search path or a project's local
/// tool directory. Found once per process; a lookup that finds nothing is repeated.
// PERF-DIVERGENCE(docs/cleanroom/specs/post-edit-format.md §2): the lookup walked `PATH` for every
// file checked; the first hit is kept for the life of the process.
fn git_binary() -> Option<&'static Path> {
    static GIT: OnceLock<PathBuf> = OnceLock::new();
    if let Some(git) = GIT.get() {
        return Some(git.as_path());
    }
    let git = Host::resolve_on_process_path("git")?;
    Some(GIT.get_or_init(|| git).as_path())
}

/// What one batch `git check-ignore` run answered.
enum IgnoreAnswer {
    /// Git answered for the batch: the files among it that git ignores.
    Answered(HashSet<PathBuf>),
    /// Git refused the batch (a file it cannot place, or a path it was not given): asking about
    /// each file alone can still get an answer.
    Refused,
    /// Git gave no answer at all (it could not be spawned, timed out or ended on a signal):
    /// asking again per file would only repeat the failure.
    Unavailable,
}

/// One `git check-ignore --stdin -z` run over `files`, relative to `cwd`.
async fn check_ignore(host: &Host, git: &Path, cwd: &Path, files: &[PathBuf]) -> IgnoreAnswer {
    let args: Vec<OsString> = vec!["check-ignore".into(), "--stdin".into(), "-z".into()];
    let mut input = Vec::new();
    for file in files {
        input.extend_from_slice(file.as_os_str().as_encoded_bytes());
        input.push(0);
    }
    let Some((code, output)) = host
        .run_with_input(git, &args, cwd, input, GIT_TIMEOUT)
        .await
    else {
        return IgnoreAnswer::Unavailable;
    };
    // Exit 0: some file is ignored, 1: none is; anything else is no answer.
    if !matches!(code, 0 | 1) {
        return IgnoreAnswer::Refused;
    }
    let listed: HashSet<&[u8]> = output
        .split(|byte| *byte == 0)
        .filter(|path| !path.is_empty())
        .collect();
    let known: HashSet<&[u8]> = files
        .iter()
        .map(|file| file.as_os_str().as_encoded_bytes())
        .collect();
    // git lists the paths exactly as it was given them; anything else is not an answer either.
    if !listed.is_subset(&known) {
        return IgnoreAnswer::Refused;
    }
    IgnoreAnswer::Answered(
        files
            .iter()
            .filter(|file| listed.contains(file.as_os_str().as_encoded_bytes()))
            .cloned()
            .collect(),
    )
}

/// The files among `files` that git ignores (`git check-ignore` relative to `cwd`); any git
/// failure, or no repository, means "not ignored".
// PERF-DIVERGENCE(docs/cleanroom/specs/post-edit-format.md §2): one `git check-ignore` process per
// file; this port asks about all files of the call in one process.
async fn git_ignored(host: &Host, cwd: &Path, files: &[PathBuf]) -> HashSet<PathBuf> {
    let Some(git) = git_binary() else {
        return HashSet::new();
    };
    // Two spellings of one path are one file to git.
    let mut seen = HashSet::new();
    let files: Vec<PathBuf> = files
        .iter()
        .filter(|file| seen.insert(file.to_path_buf()))
        .cloned()
        .collect();
    match check_ignore(host, git, cwd, &files).await {
        IgnoreAnswer::Answered(ignored) => return ignored,
        IgnoreAnswer::Unavailable => return HashSet::new(),
        IgnoreAnswer::Refused => {}
    }
    // Git refuses a whole batch for one file it cannot place, so with several files each is asked
    // about alone, as before the batching, and keeps its own answer.
    let mut ignored = HashSet::new();
    if files.len() > 1 {
        for file in &files {
            if let IgnoreAnswer::Answered(found) =
                check_ignore(host, git, cwd, std::slice::from_ref(file)).await
            {
                ignored.extend(found);
            }
        }
    }
    ignored
}

/// A file of the call that goes on to the formatter.
struct Job {
    /// The path as the tool reported it.
    shown: String,
    file: PathBuf,
    kind: FormatterKind,
    mode: Mode,
}

/// The reads of a call that come before the ignore check: the settings and, for every reported
/// path, the checks of spec §2 up to the language. `None` when formatting is off.
fn plan(
    request_cwd: &Path,
    cwd: &Path,
    preset: Option<Settings>,
    reported: Vec<String>,
) -> Option<(Settings, Vec<Job>)> {
    let settings = preset.unwrap_or_else(|| Settings::load(request_cwd));
    if settings.mode == Mode::Off {
        return None;
    }
    let mut markers: Option<Markers> = None;
    let mut jobs = Vec::new();
    for shown in reported {
        let file = resolve(cwd, &shown);
        let Ok(meta) = std::fs::metadata(&file) else {
            continue;
        };
        if !meta.is_file() || meta.len() > settings.max_file_bytes {
            continue;
        }
        let Some(kind) = markers
            .get_or_insert_with(|| Markers::scan(cwd))
            .choose(&file)
        else {
            continue;
        };
        let mode = settings.mode_for(&language_of(&file));
        if mode == Mode::Off {
            continue;
        }
        jobs.push(Job {
            shown,
            file,
            kind,
            mode,
        });
    }
    Some((settings, jobs))
}

impl FormatEngine {
    pub fn new(host: Arc<Host>, lsp: Arc<dyn LspFormat>) -> Self {
        Self {
            host,
            lsp,
            runs: SharedRuns::default(),
            warned: Mutex::default(),
        }
    }

    /// Paths with a formatter run in flight.
    pub fn pending_runs(&self) -> usize {
        self.runs.pending()
    }

    async fn format_file(
        &self,
        kind: FormatterKind,
        file: &Path,
        cwd: &Path,
        timeout: Duration,
        project_trusted: bool,
    ) -> RunOutcome {
        self.runs
            .run(file, async {
                if let Some(outcome) = self.lsp.format(cwd, file, project_trusted).await.outcome() {
                    return outcome;
                }
                self.host
                    .format_with_cli(kind, file, cwd, timeout, project_trusted)
                    .await
            })
            .await
    }

    /// Formats the files of one lane one after the other; each outcome with the index of its job.
    async fn format_lane(
        &self,
        jobs: &[Job],
        lane: &[usize],
        cwd: &Path,
        timeout: Duration,
        project_trusted: bool,
    ) -> Vec<(usize, RunOutcome)> {
        let mut outcomes = Vec::with_capacity(lane.len());
        for &index in lane {
            let job = &jobs[index];
            let outcome = self
                .format_file(job.kind, &job.file, cwd, timeout, project_trusted)
                .await;
            outcomes.push((index, outcome));
        }
        outcomes
    }

    /// What `outcome` of formatting `job` adds to `report`.
    fn record(
        &self,
        report: &mut FormatReport,
        request: &FormatRequest,
        cwd: &Path,
        job: &Job,
        outcome: RunOutcome,
    ) {
        match outcome {
            RunOutcome::Unchanged => {}
            RunOutcome::Formatted {
                formatter,
                added,
                removed,
            } => report.blocks.push(formatted_block(
                &display_relative(cwd, &job.file),
                &formatter,
                added,
                removed,
                &request.tool_name,
            )),
            RunOutcome::Missing if job.mode == Mode::Required => {
                report.is_error = true;
                report
                    .blocks
                    .push(missing_block(&job.shown, job.kind.name()));
            }
            RunOutcome::Missing => {
                let key = (request.session_id.clone(), job.kind.name().to_owned());
                if lock(&self.warned).insert(key) {
                    report.warnings.push(missing_warning(job.kind.name()));
                }
            }
        }
    }

    /// Formats every file the tool call changed.
    pub async fn process(&self, request: &FormatRequest) -> FormatReport {
        let mut report = FormatReport::default();
        if !MUTATION_TOOLS.contains(&request.tool_name.as_str()) {
            return report;
        }
        let cwd = normalize(&request.cwd);
        let reported = collect_paths(&request.tool_name, &request.input, request.details.as_ref());
        let Some((settings, mut jobs)) =
            plan(&request.cwd, &cwd, request.settings.clone(), reported)
        else {
            return report;
        };
        if jobs.is_empty() {
            return report;
        }
        let files: Vec<PathBuf> = jobs.iter().map(|job| job.file.clone()).collect();
        let ignored = git_ignored(&self.host, &cwd, &files).await;
        jobs.retain(|job| !ignored.contains(&job.file));
        if jobs.iter().any(|job| job.kind == FormatterKind::Prettier) {
            let chosen = prettier_or_bun(&self.host, &cwd, request.project_trusted).await;
            for job in &mut jobs {
                if job.kind == FormatterKind::Prettier {
                    job.kind = chosen;
                }
            }
        }
        // PERF-DIVERGENCE(docs/cleanroom/specs/post-edit-format.md §5): the files were formatted one
        // after the other; this port keeps up to FORMAT_CONCURRENCY lanes in flight. A lane is one
        // file or, for rustfmt (which also formats the modules a file declares), every rustfmt run;
        // it formats its files in file order, so a run still sees what earlier runs left behind.
        let mut lanes: Vec<(Option<PathBuf>, Vec<usize>)> = Vec::new();
        for (index, job) in jobs.iter().enumerate() {
            let lane = if job.kind == FormatterKind::Rustfmt {
                None
            } else {
                Some(job.file.clone())
            };
            if let Some(existing) = lanes.iter_mut().find(|(key, _)| *key == lane) {
                existing.1.push(index);
            } else {
                lanes.push((lane, vec![index]));
            }
        }
        // Lanes are pushed here and only polled once the loop awaits, so a future holds references
        // whose lifetimes span the whole loop; a stream of borrowed items would not be general
        // enough over lifetimes for the boxed hook future.
        let mut running = FuturesUnordered::new();
        let mut outcomes: Vec<(usize, RunOutcome)> = Vec::new();
        for (_, members) in &lanes {
            running.push(self.format_lane(
                &jobs,
                members,
                &cwd,
                settings.timeout,
                request.project_trusted,
            ));
            if running.len() >= FORMAT_CONCURRENCY
                && let Some(finished) = running.next().await
            {
                outcomes.extend(finished);
            }
        }
        while let Some(finished) = running.next().await {
            outcomes.extend(finished);
        }
        outcomes.sort_by_key(|(index, _)| *index);
        for (index, outcome) in outcomes {
            self.record(&mut report, request, &cwd, &jobs[index], outcome);
        }
        report
    }
}
