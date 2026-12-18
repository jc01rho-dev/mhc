use crate::types::HistoryEntry;
use serde_json::Value;
use std::{
    collections::{HashMap, HashSet},
    fs, io,
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, Mutex, PoisonError},
    time::SystemTime,
};

const MAX_ENTRIES: usize = 10_000;

struct CachedFile {
    modified: SystemTime,
    len: u64,
    entries: Arc<Vec<HistoryEntry>>,
}

// PERF-DIVERGENCE(packages/coding-agent/src/core/extensions/builtin/history-search/indexer.ts): upstream re-reads and re-parses every session file on each /history open; we keep a process-wide cache of each file's parsed prompts keyed by (path, mtime, len) and only re-read files whose metadata changed.
static FILE_CACHE: LazyLock<Mutex<HashMap<PathBuf, CachedFile>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn directory(path: &Path) -> io::Result<Vec<PathBuf>> {
    match fs::read_dir(path) {
        Ok(entries) => entries
            .map(|entry| entry.map(|entry| entry.path()))
            .collect(),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(error),
    }
}
fn metadata(path: &Path) -> io::Result<Option<fs::Metadata>> {
    match fs::metadata(path) {
        Ok(meta) => Ok(Some(meta)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}
fn files(path: &Path) -> io::Result<Vec<(PathBuf, fs::Metadata)>> {
    let mut files = Vec::new();
    for path in directory(path)? {
        if path.extension().is_some_and(|ext| ext == "jsonl")
            && let Some(meta) = metadata(&path)?.filter(fs::Metadata::is_file)
        {
            files.push((path, meta));
        }
    }
    Ok(files)
}
fn file_entries(path: &Path, meta: &fs::Metadata) -> io::Result<Arc<Vec<HistoryEntry>>> {
    let modified = meta.modified().ok();
    let len = meta.len();
    if let Some(modified) = modified {
        let cache = FILE_CACHE.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(cached) = cache.get(path)
            && cached.modified == modified
            && cached.len == len
        {
            return Ok(Arc::clone(&cached.entries));
        }
    }
    let entries = Arc::new(parse_file(path, &fs::read_to_string(path)?));
    if let Some(modified) = modified {
        FILE_CACHE
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(
                path.to_path_buf(),
                CachedFile {
                    modified,
                    len,
                    entries: Arc::clone(&entries),
                },
            );
    }
    Ok(entries)
}
fn parse_file(path: &Path, text: &str) -> Vec<HistoryEntry> {
    let mut entries = Vec::new();
    let lines: Vec<&str> = text.split('\n').filter(|line| !line.is_empty()).collect();
    let Some(first) = lines.first() else {
        return entries;
    };
    let header: Value = serde_json::from_str(first).unwrap_or(Value::Null);
    let valid_header = header.get("type").and_then(Value::as_str) == Some("session");
    let id = if valid_header {
        header.get("id").and_then(Value::as_str)
    } else {
        None
    }
    .map(str::to_owned)
    .unwrap_or_else(|| {
        path.file_stem()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned()
    });
    let cwd = if valid_header {
        header.get("cwd").and_then(Value::as_str).unwrap_or("")
    } else {
        ""
    };
    for line in lines.iter().skip(1).rev() {
        // Only user messages are indexed; any such line contains the JSON string "user".
        if !line.contains("\"user\"") {
            continue;
        }
        let Ok(parsed) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if parsed.get("type").and_then(Value::as_str) != Some("message") {
            continue;
        }
        let message = &parsed["message"];
        if message.get("role").and_then(Value::as_str) != Some("user") {
            continue;
        }
        let content = &message["content"];
        let text = match content {
            Value::String(text) => text.clone(),
            Value::Array(parts) => parts
                .iter()
                .filter(|part| part.get("type").and_then(Value::as_str) == Some("text"))
                .filter_map(|part| part.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n"),
            _ => continue,
        };
        if text.trim().is_empty()
            || ["[SYSTEM DIRECTIVE", "[system:", "[SYSTEM"]
                .iter()
                .any(|prefix| text.trim_start().starts_with(prefix))
        {
            continue;
        }
        let Some(timestamp) = parsed
            .get("timestamp")
            .and_then(Value::as_str)
            .and_then(|text| chrono::DateTime::parse_from_rfc3339(text).ok())
            .map(|time| time.timestamp_millis())
        else {
            continue;
        };
        entries.push(HistoryEntry {
            text,
            session_id: id.clone(),
            session_file: path.to_string_lossy().into_owned(),
            cwd: cwd.into(),
            timestamp,
        });
        if entries.len() >= MAX_ENTRIES {
            break;
        }
    }
    entries
}
pub fn index_sessions(root: &Path) -> io::Result<Vec<HistoryEntry>> {
    let mut discovered = files(root)?;
    for path in directory(root)? {
        if path.extension().is_some_and(|ext| ext == "jsonl") {
            continue;
        }
        if metadata(&path)?.is_some_and(|meta| meta.is_dir()) {
            discovered.extend(files(&path)?);
        }
    }
    discovered.sort_by(|(left, _), (right, _)| right.file_name().cmp(&left.file_name()));
    let mut entries = Vec::new();
    let mut visited: HashSet<&Path> = HashSet::new();
    for (path, meta) in &discovered {
        let parsed = file_entries(path, meta)?;
        visited.insert(path.as_path());
        entries.extend(parsed.iter().take(MAX_ENTRIES - entries.len()).cloned());
        if entries.len() >= MAX_ENTRIES {
            break;
        }
    }
    // Drop cached files under this root that this scan did not visit: deleted files and files
    // pushed past the MAX_ENTRIES window, so the cache cannot grow without bound.
    FILE_CACHE
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .retain(|path, _| !path.starts_with(root) || visited.contains(path.as_path()));
    let mut unique: Vec<HistoryEntry> = Vec::new();
    let mut positions: HashMap<String, usize> = HashMap::new();
    for entry in entries {
        if let Some(&index) = positions.get(&entry.text) {
            if entry.timestamp > unique[index].timestamp {
                unique[index] = entry;
            }
        } else {
            positions.insert(entry.text.clone(), unique.len());
            unique.push(entry);
        }
    }
    unique.sort_by_key(|entry| std::cmp::Reverse(entry.timestamp));
    Ok(unique)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::time::Duration;

    fn mtime(seconds: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(seconds)
    }
    fn set_modified(path: &Path, modified: SystemTime) {
        fs::File::options()
            .write(true)
            .open(path)
            .expect("open for mtime")
            .set_modified(modified)
            .expect("set mtime");
    }
    fn write_file(root: &Path, name: &str, texts: &[(&str, i64)]) -> PathBuf {
        fs::create_dir_all(root).expect("mkdir");
        let mut lines = vec![json!({"type": "session", "id": name, "cwd": "/repo"}).to_string()];
        for (text, time) in texts {
            lines.push(
                json!({
                    "type": "message",
                    "timestamp": chrono::DateTime::from_timestamp_millis(*time)
                        .expect("timestamp")
                        .to_rfc3339(),
                    "message": {"role": "user", "content": [{"type": "text", "text": text}]}
                })
                .to_string(),
            );
        }
        let path = root.join(name);
        fs::write(&path, lines.join("\n")).expect("fixture");
        path
    }
    fn cached_meta(path: &Path) -> Option<(SystemTime, u64)> {
        FILE_CACHE
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(path)
            .map(|cached| (cached.modified, cached.len))
    }
    fn cached_paths_under(root: &Path) -> Vec<PathBuf> {
        let cache = FILE_CACHE.lock().unwrap_or_else(PoisonError::into_inner);
        let mut paths: Vec<PathBuf> = cache
            .keys()
            .filter(|path| path.starts_with(root))
            .cloned()
            .collect();
        paths.sort();
        paths
    }

    #[test]
    fn reuses_cached_entries_for_unchanged_files() {
        let root = tempfile::tempdir().expect("root");
        let a = write_file(root.path(), "a.jsonl", &[("alpha", 1)]);
        let b = write_file(root.path(), "b.jsonl", &[("beta", 2)]);
        set_modified(&a, mtime(1_700_000_000));
        set_modified(&b, mtime(1_700_000_000));
        let first = file_entries(&a, &fs::metadata(&a).expect("meta")).expect("first read");
        let repeated = file_entries(&a, &fs::metadata(&a).expect("meta")).expect("repeat read");
        assert!(Arc::ptr_eq(&first, &repeated));
        index_sessions(root.path()).expect("first scan");
        let after_scan = file_entries(&a, &fs::metadata(&a).expect("meta")).expect("after scan");
        assert!(Arc::ptr_eq(&first, &after_scan));
        write_file(root.path(), "b.jsonl", &[("beta", 2), ("gamma", 3)]);
        set_modified(&b, mtime(1_700_000_060));
        index_sessions(root.path()).expect("second scan");
        let after_sibling_edit =
            file_entries(&a, &fs::metadata(&a).expect("meta")).expect("after sibling edit");
        assert!(Arc::ptr_eq(&first, &after_sibling_edit));
    }

    #[test]
    fn deleted_file_is_evicted_and_other_roots_survive() {
        let root = tempfile::tempdir().expect("root");
        let other = tempfile::tempdir().expect("other");
        let a = write_file(root.path(), "a.jsonl", &[("alpha", 1)]);
        let b = write_file(root.path(), "b.jsonl", &[("beta", 2)]);
        let c = write_file(other.path(), "c.jsonl", &[("gamma", 3)]);
        index_sessions(root.path()).expect("index root");
        index_sessions(other.path()).expect("index other");
        assert_eq!(cached_paths_under(root.path()), vec![a.clone(), b.clone()]);
        assert_eq!(cached_paths_under(other.path()), vec![c.clone()]);
        fs::remove_file(&b).expect("remove");
        index_sessions(root.path()).expect("reindex root");
        assert_eq!(cached_paths_under(root.path()), vec![a]);
        assert_eq!(cached_paths_under(other.path()), vec![c]);
    }

    #[test]
    fn file_pushed_outside_entry_window_is_evicted_from_cache() {
        let root = tempfile::tempdir().expect("root");
        let stale = write_file(root.path(), "a.jsonl", &[("alpha", 1)]);
        index_sessions(root.path()).expect("index stale");
        assert_eq!(cached_paths_under(root.path()), vec![stale]);
        let prompts: Vec<String> = (0..MAX_ENTRIES)
            .map(|index| format!("bulk {index}"))
            .collect();
        let texts: Vec<(&str, i64)> = prompts
            .iter()
            .enumerate()
            .map(|(index, text)| (text.as_str(), i64::try_from(index).expect("small index")))
            .collect();
        let bulk = write_file(root.path(), "bulk.jsonl", &texts);
        let result = index_sessions(root.path()).expect("index bulk");
        assert_eq!(result.len(), MAX_ENTRIES);
        assert_eq!(cached_paths_under(root.path()), vec![bulk]);
    }

    #[test]
    fn rereads_file_when_only_mtime_changes() {
        let root = tempfile::tempdir().expect("root");
        let path = write_file(root.path(), "a.jsonl", &[("alpha", 1)]);
        let first_modified = mtime(1_700_000_000);
        set_modified(&path, first_modified);
        let first_meta = fs::metadata(&path).expect("first meta");
        assert_eq!(first_meta.modified().expect("mtime"), first_modified);
        let first = file_entries(&path, &first_meta).expect("first read");
        assert_eq!(first.first().expect("first entry").text, "alpha");
        write_file(root.path(), "a.jsonl", &[("omega", 1)]);
        let second_modified = mtime(1_700_000_060);
        set_modified(&path, second_modified);
        let second_meta = fs::metadata(&path).expect("second meta");
        assert_eq!(second_meta.len(), first_meta.len());
        assert_eq!(second_meta.modified().expect("mtime"), second_modified);
        let second = file_entries(&path, &second_meta).expect("second read");
        assert!(!Arc::ptr_eq(&first, &second));
        assert_eq!(second.first().expect("second entry").text, "omega");
        assert_eq!(
            cached_meta(&path),
            Some((second_modified, second_meta.len()))
        );
    }

    #[test]
    fn rereads_file_when_only_len_changes() {
        let root = tempfile::tempdir().expect("root");
        let path = write_file(root.path(), "a.jsonl", &[("alpha", 1)]);
        let modified = mtime(1_700_000_000);
        set_modified(&path, modified);
        let first_meta = fs::metadata(&path).expect("first meta");
        let first = file_entries(&path, &first_meta).expect("first read");
        assert_eq!(first.len(), 1);
        write_file(root.path(), "a.jsonl", &[("alpha", 1), ("beta", 2)]);
        set_modified(&path, modified);
        let second_meta = fs::metadata(&path).expect("second meta");
        assert_eq!(second_meta.modified().expect("mtime"), modified);
        assert_ne!(second_meta.len(), first_meta.len());
        let second = file_entries(&path, &second_meta).expect("second read");
        assert!(!Arc::ptr_eq(&first, &second));
        assert_eq!(second.len(), 2);
        assert_eq!(cached_meta(&path), Some((modified, second_meta.len())));
    }

    #[test]
    fn parse_file_stops_at_max_entries() {
        let count = MAX_ENTRIES + 3;
        let mut lines = vec![json!({"type": "session", "id": "bulk", "cwd": "/repo"}).to_string()];
        for index in 0..count {
            lines.push(
                json!({
                    "type": "message",
                    "timestamp": chrono::DateTime::from_timestamp_millis(
                        i64::try_from(index).expect("small index")
                    )
                    .expect("timestamp")
                    .to_rfc3339(),
                    "message": {
                        "role": "user",
                        "content": [{"type": "text", "text": format!("prompt {index}")}]
                    }
                })
                .to_string(),
            );
        }
        let entries = parse_file(Path::new("bulk.jsonl"), &lines.join("\n"));
        assert_eq!(entries.len(), MAX_ENTRIES);
        assert_eq!(
            entries.first().expect("newest").text,
            format!("prompt {}", count - 1)
        );
        assert_eq!(entries.last().expect("oldest").text, "prompt 3");
    }
}
