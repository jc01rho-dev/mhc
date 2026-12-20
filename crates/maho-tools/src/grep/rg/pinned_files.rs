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

fn refused_or(error: maho_machine_ops::MachineOpError) -> GrepEngineError {
    GrepEngineError::EngineUnavailable(error.message)
}

/// Whether the file holds a NUL anywhere, read in bounded chunks through an authorized descriptor.
pub(crate) async fn contains_nul(path: &Path) -> Result<bool, GrepEngineError> {
    let mut file = open_tool_file(path, ToolFileOpen::read())
        .await
        .map_err(refused_or)?;
    let mut buffer = vec![0_u8; CHUNK_BYTES];
    loop {
        let read = file
            .read(&mut buffer)
            .await
            .map_err(|error| GrepEngineError::EngineUnavailable(error.to_string()))?;
        if read == 0 {
            return Ok(false);
        }
        if buffer[..read].contains(&0) {
            return Ok(true);
        }
    }
}

/// The `/dev/fd/N` argument list for a batch of `count` descriptors inherited at fd 3.
#[cfg(unix)]
pub(crate) fn descriptor_paths(count: usize) -> Vec<String> {
    (0..count)
        .map(|index| format!("/dev/fd/{}", index + 3))
        .collect()
}

/// Search `candidates` in batches of at most [`FD_BATCH`] descriptors per rg launch, returning rg JSON
/// whose `data.path.text` is each candidate's absolute path.
pub(crate) async fn search_pinned(
    candidates: &[&Candidate],
    args: &[String],
    cwd: &Path,
    deadline: Instant,
    signal: &AbortSignal,
) -> Result<Vec<u8>, GrepEngineError> {
    let mut combined = Vec::new();
    for batch in candidates.chunks(FD_BATCH) {
        super::process::check(deadline, signal)?;
        let mut files = Vec::with_capacity(batch.len());
        for candidate in batch {
            files.push(
                open_tool_file(&candidate.absolute, ToolFileOpen::read())
                    .await
                    .map_err(refused_or)?,
            );
        }
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;
            let paths = descriptor_paths(batch.len());
            let mut launch = args.to_vec();
            launch.extend(paths.iter().cloned());
            let descriptors: Vec<i32> = files.iter().map(AsRawFd::as_raw_fd).collect();
            let output = super::process::run_with_descriptors(
                &launch,
                cwd,
                None,
                deadline,
                signal,
                &descriptors,
            )
            .await?;
            rewrite_paths(&mut combined, &output, batch, Some(&paths))?;
        }
        #[cfg(not(unix))]
        {
            for (index, mut file) in files.into_iter().enumerate() {
                let mut content = Vec::new();
                file.read_to_end(&mut content)
                    .await
                    .map_err(|error| GrepEngineError::EngineUnavailable(error.to_string()))?;
                let output =
                    super::process::run(args, cwd, Some(content), deadline, signal).await?;
                rewrite_paths(&mut combined, &output, &batch[index..index + 1], None)?;
            }
        }
    }
    Ok(combined)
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

    #[cfg(unix)]
    #[test]
    fn descriptor_paths_are_three_through_batch_plus_two() {
        assert_eq!(
            descriptor_paths(FD_BATCH),
            (0..FD_BATCH)
                .map(|i| format!("/dev/fd/{}", i + 3))
                .collect::<Vec<_>>()
        );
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
