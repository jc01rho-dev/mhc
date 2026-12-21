//! Identity-authorized descriptors for every rg file launch (senpi `rg/pinned-files.ts`, senpi#7528).
//! Only a descriptor already checked by `open_tool_file` supplies content; naming the
//! original paths to rg would let it reopen a different object after admission.

use super::enumerate::Candidate;
use crate::{definition::AbortSignal, grep::engine::*};
use maho_machine_ops::{ToolFileOpen, open_tool_file};
use std::path::Path;
use std::time::Instant;
use tokio::io::AsyncReadExt;

pub(crate) const CHUNK_BYTES: usize = 65536;
pub(crate) const FD_BATCH: usize = 200;

pub(crate) enum PinnedFileError {
    Refused(String),
    Io(String),
    Interrupted(GrepEngineError),
}

fn classify_open_error(error: maho_machine_ops::MachineOpError) -> PinnedFileError {
    if error.code == maho_machine_ops::OpErrorCode::PolicyDenied {
        PinnedFileError::Refused(error.message)
    } else {
        PinnedFileError::Io(error.message)
    }
}

/// Whether the file holds a NUL anywhere, read in bounded chunks through an authorized descriptor.
pub(crate) async fn contains_nul(
    path: &Path,
    deadline: Instant,
    signal: &AbortSignal,
) -> Result<bool, PinnedFileError> {
    super::process::check(deadline, signal).map_err(PinnedFileError::Interrupted)?;
    let operation = async {
        let mut file = open_tool_file(path, ToolFileOpen::read())
            .await
            .map_err(classify_open_error)?;
        let mut buffer = vec![0_u8; CHUNK_BYTES];
        loop {
            let read = file
                .read(&mut buffer)
                .await
                .map_err(|error| PinnedFileError::Io(error.to_string()))?;
            if read == 0 {
                return Ok(false);
            }
            if buffer[..read].contains(&0) {
                return Ok(true);
            }
        }
    };
    tokio::select! {
        result = operation => result,
        () = signal.cancelled() => Err(PinnedFileError::Interrupted(GrepEngineError::Aborted)),
        () = tokio::time::sleep_until(deadline.into()) => Err(PinnedFileError::Interrupted(
            GrepEngineError::EngineUnavailable("TIMED_OUT".into()),
        )),
    }
}

/// The `/dev/fd/<raw_fd>` argument list for each opened descriptor passed to `rg`.
#[cfg(unix)]
pub(crate) fn descriptor_paths(descriptors: &[i32]) -> Vec<String> {
    descriptors
        .iter()
        .map(|fd| format!("/dev/fd/{fd}"))
        .collect()
}

/// Search `candidates` in batches bounded by `RLIMIT_NOFILE` headroom (at most [`FD_BATCH`]) per
/// rg launch, returning rg JSON whose `data.path.text` is each candidate's absolute path and
/// whether at least one rg invocation ran. Identity policy denials abort the search; ordinary file
/// open/read errors become warnings and skip only that candidate.
pub(crate) async fn search_pinned(
    candidates: &[&Candidate],
    args: &[String],
    cwd: &Path,
    warnings: &mut Vec<maho_grep::GrepWarning>,
    deadline: Instant,
    signal: &AbortSignal,
) -> Result<(Vec<u8>, bool), GrepEngineError> {
    let mut combined = Vec::new();
    let mut ran_matcher = false;
    #[cfg(unix)]
    let batch_size = super::process::descriptors::batch_limit(FD_BATCH);
    #[cfg(not(unix))]
    let batch_size = FD_BATCH;
    for batch in candidates.chunks(batch_size) {
        super::process::check(deadline, signal)?;
        let mut opened_candidates = Vec::with_capacity(batch.len());
        let mut files = Vec::with_capacity(batch.len());
        for &candidate in batch {
            super::process::check(deadline, signal)?;
            let opened = tokio::select! {
                result = open_tool_file(&candidate.absolute, ToolFileOpen::read()) => result,
                () = signal.cancelled() => return Err(GrepEngineError::Aborted),
                () = tokio::time::sleep_until(deadline.into()) => {
                    return Err(GrepEngineError::EngineUnavailable("TIMED_OUT".into()));
                }
            };
            match opened {
                Ok(file) => {
                    opened_candidates.push(candidate);
                    files.push(file);
                }
                Err(error) if error.code == maho_machine_ops::OpErrorCode::PolicyDenied => {
                    return Err(GrepEngineError::EngineUnavailable(error.message));
                }
                Err(error) => {
                    warnings.push(maho_grep::GrepWarning {
                        path: Some(candidate.display.clone()),
                        code: "IO_ERROR".into(),
                        message: error.message,
                    });
                }
            }
        }
        if files.is_empty() {
            continue;
        }
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;
            let descriptors: Vec<i32> = files.iter().map(AsRawFd::as_raw_fd).collect();
            let paths = descriptor_paths(&descriptors);
            let mut launch = args.to_vec();
            launch.extend(paths.iter().cloned());
            ran_matcher = true;
            let output = super::process::run_with_descriptors(
                &launch,
                cwd,
                None,
                deadline,
                signal,
                &descriptors,
            )
            .await?;
            rewrite_paths(&mut combined, &output, &opened_candidates, Some(&paths))?;
        }
        #[cfg(not(unix))]
        {
            for (index, mut file) in files.into_iter().enumerate() {
                let mut content = Vec::new();
                let read = tokio::select! {
                    result = file.read_to_end(&mut content) => result,
                    () = signal.cancelled() => return Err(GrepEngineError::Aborted),
                    () = tokio::time::sleep_until(deadline.into()) => {
                        return Err(GrepEngineError::EngineUnavailable("TIMED_OUT".into()));
                    }
                };
                if let Err(error) = read {
                    warnings.push(maho_grep::GrepWarning {
                        path: Some(opened_candidates[index].display.clone()),
                        code: "IO_ERROR".into(),
                        message: error.to_string(),
                    });
                    continue;
                }
                ran_matcher = true;
                let output =
                    super::process::run(args, cwd, Some(content), deadline, signal).await?;
                rewrite_paths(
                    &mut combined,
                    &output,
                    &opened_candidates[index..index + 1],
                    None,
                )?;
            }
        }
    }
    Ok((combined, ran_matcher))
}

fn rewrite_paths(
    combined: &mut Vec<u8>,
    output: &[u8],
    batch: &[&Candidate],
    descriptor_paths: Option<&[String]>,
) -> Result<(), GrepEngineError> {
    for line in String::from_utf8_lossy(output).lines() {
        if line.trim().is_empty() {
            continue;
        }
        let mut event = super::json_rows::parse_rg_event(line)?;
        if event["type"] == "summary" {
            combined.extend_from_slice(line.as_bytes());
            combined.push(b'\n');
            continue;
        }
        let absolute = match descriptor_paths {
            Some(paths) => {
                let reported = event["data"]["path"]["text"].as_str().unwrap_or_default();
                let index = paths
                    .iter()
                    .position(|path| path == reported)
                    .ok_or_else(|| {
                        GrepEngineError::EngineUnavailable(
                            "unexpected file in descriptor-only grep output".into(),
                        )
                    })?;
                batch[index].absolute.to_string_lossy().into_owned()
            }
            None => batch[0].absolute.to_string_lossy().into_owned(),
        };
        if let Some(data) = event
            .get_mut("data")
            .and_then(serde_json::Value::as_object_mut)
        {
            data.insert("path".into(), serde_json::json!({ "text": absolute }));
        }
        combined.extend_from_slice(event.to_string().as_bytes());
        combined.push(b'\n');
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::grep::rg::enumerate::Root;
    use std::path::PathBuf;
    use std::sync::Arc;

    #[tokio::test]
    async fn binary_scan_honors_cancellation_and_expired_deadline() {
        let signal = AbortSignal::default();
        signal.abort();
        let path = Path::new("not-opened");
        assert!(matches!(
            contains_nul(path, Instant::now(), &signal).await,
            Err(PinnedFileError::Interrupted(GrepEngineError::Aborted))
        ));
        assert!(matches!(
            contains_nul(path, Instant::now(), &AbortSignal::default()).await,
            Err(PinnedFileError::Interrupted(
                GrepEngineError::EngineUnavailable(message)
            )) if message == "TIMED_OUT"
        ));
    }

    #[cfg(unix)]
    #[test]
    fn descriptor_paths_format_each_raw_descriptor() {
        assert_eq!(
            descriptor_paths(&[11, 42, 105]),
            vec!["/dev/fd/11", "/dev/fd/42", "/dev/fd/105"]
        );
        let limit = crate::grep::rg::process::descriptors::batch_limit(FD_BATCH);
        assert!((1..=FD_BATCH).contains(&limit), "limit={limit}");
    }

    #[test]
    fn rewrite_paths_maps_descriptors_and_preserves_summary() {
        let root = Arc::new(Root {
            path: PathBuf::from("/tmp/work"),
            alias: PathBuf::from("/tmp/work"),
            cwd: PathBuf::from("/tmp/work"),
            file: false,
        });
        let candidate = Candidate {
            absolute: PathBuf::from("/tmp/work/a.txt"),
            canonical: PathBuf::from("/tmp/work/a.txt"),
            display: "a.txt".into(),
            root,
            size: 7,
            ordinal: 1,
            binary: false,
        };
        let raw = concat!(
            r#"{"type":"match","data":{"path":{"text":"/dev/fd/3"},"lines":{"text":"needle\n"},"line_number":1}}"#,
            "\n",
            r#"{"type":"summary","data":{"stats":{"matched_lines":1}}}"#,
            "\n",
        );
        let mut out = Vec::new();
        rewrite_paths(
            &mut out,
            raw.as_bytes(),
            &[&candidate],
            Some(&["/dev/fd/3".to_owned()]),
        )
        .expect("rewrite");
        let lines: Vec<serde_json::Value> = String::from_utf8(out)
            .expect("utf8")
            .lines()
            .map(|line| serde_json::from_str(line).expect("json"))
            .collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0]["data"]["path"]["text"], "/tmp/work/a.txt");
        assert_eq!(lines[1]["type"], "summary");
    }
}
