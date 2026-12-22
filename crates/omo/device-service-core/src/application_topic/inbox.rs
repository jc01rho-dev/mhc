use std::fs::{File, Metadata};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use serde_json::Value;

const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;

#[derive(Clone, Debug, PartialEq)]
pub struct ApplicationTopicMessage {
    pub seq: u64,
    pub topic: String,
    pub at_ms: f64,
    pub principal: Value,
    pub body: Value,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MalformedInboxLine {
    pub line: String,
    pub reason: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ApplicationTopicInboxRead {
    pub messages: Vec<ApplicationTopicMessage>,
    pub malformed: Vec<MalformedInboxLine>,
    pub next_offset: u64,
    pub file_stat: Option<InboxStat>,
}

pub fn is_application_topic(topic: &str) -> bool {
    let mut bytes = topic.bytes();
    topic.len() <= 64
        && bytes
            .next()
            .is_some_and(|byte| byte.is_ascii_alphanumeric())
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}

pub fn application_topic_inbox_path(state_dir: &Path, topic: &str) -> PathBuf {
    state_dir
        .join("machine")
        .join("inbox")
        .join(format!("{topic}.jsonl"))
}

fn message_of(line: &str) -> Result<ApplicationTopicMessage, &'static str> {
    let parsed: Value = serde_json::from_str(line).map_err(|_| "not JSON")?;
    let object = parsed.as_object().ok_or("not an object")?;
    let seq = object
        .get("seq")
        .and_then(|value| {
            value.as_u64().or_else(|| {
                let number = value.as_f64()?;
                if !(1.0..=9_007_199_254_740_991.0).contains(&number) || number.fract() != 0.0 {
                    return None;
                }
                format!("{number:.0}").parse().ok()
            })
        })
        .filter(|seq| (1..=MAX_SAFE_INTEGER).contains(seq))
        .ok_or("seq is not a positive integer")?;
    let topic = object
        .get("topic")
        .and_then(Value::as_str)
        .ok_or("topic is not a string")?
        .to_owned();
    let at_ms = object
        .get("atMs")
        .and_then(Value::as_f64)
        .ok_or("atMs is not a number")?;
    let principal = object
        .get("principal")
        .ok_or("principal or body is missing")?
        .clone();
    let body = object
        .get("body")
        .ok_or("principal or body is missing")?
        .clone();
    Ok(ApplicationTopicMessage {
        seq,
        topic,
        at_ms,
        principal,
        body,
    })
}

pub fn read_application_topic_inbox(
    path: &Path,
    offset: u64,
) -> io::Result<ApplicationTopicInboxRead> {
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(ApplicationTopicInboxRead {
                next_offset: offset,
                file_stat: None,
                ..ApplicationTopicInboxRead::default()
            });
        }
        Err(error) => return Err(error),
    };
    let file_stat = inbox_stat_of_file(&file)?;
    file.seek(SeekFrom::Start(offset))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    let Some(end) = bytes.iter().rposition(|byte| *byte == b'\n') else {
        return Ok(ApplicationTopicInboxRead {
            next_offset: offset,
            file_stat: Some(file_stat),
            ..ApplicationTopicInboxRead::default()
        });
    };
    let mut result = ApplicationTopicInboxRead {
        next_offset: offset
            .checked_add(u64::try_from(end + 1).map_err(io::Error::other)?)
            .ok_or_else(|| io::Error::other("inbox offset overflow"))?,
        ..ApplicationTopicInboxRead::default()
    };
    let text = String::from_utf8_lossy(&bytes[..end]);
    for line in text.split('\n') {
        let line = line.strip_suffix('\r').unwrap_or(line);
        if line.is_empty() {
            continue;
        }
        match message_of(line) {
            Ok(message) => result.messages.push(message),
            Err(reason) => result.malformed.push(MalformedInboxLine {
                line: line.to_owned(),
                reason: reason.to_owned(),
            }),
        }
    }
    result.file_stat = Some(file_stat);
    Ok(result)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InboxStat {
    pub size: u64,
    pub ino: u64,
    pub dev: u64,
    pub mtime_ns: i128,
    pub ctime_ns: i128,
}

/// The inbox's metadata, so a consumer detects truncation, atomic replacement, and
/// unchanged polling ticks with one `stat` instead of open/fstat/close.
pub fn inbox_stat(path: &Path) -> io::Result<Option<InboxStat>> {
    #[cfg(windows)]
    {
        // Windows: open one metadata-only handle with correct sharing, then use
        // inbox_stat_of_file for the file identity. NotFound => None; other
        // errors propagate.
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        const FILE_SHARE_ALL: u32 = 0x1 | 0x2 | 0x4;
        let Some(file) = not_found_as_none(
            std::fs::OpenOptions::new()
                .access_mode(0)
                .share_mode(FILE_SHARE_ALL)
                .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
                .open(path),
        )?
        else {
            return Ok(None);
        };
        not_found_as_none(inbox_stat_of_file(&file))
    }
    #[cfg(not(windows))]
    {
        let metadata = match std::fs::metadata(path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        Ok(Some(inbox_stat_of(&metadata)))
    }
}

#[cfg(unix)]
fn inbox_stat_of(metadata: &Metadata) -> InboxStat {
    use std::os::unix::fs::MetadataExt;
    InboxStat {
        size: metadata.len(),
        ino: metadata.ino(),
        dev: metadata.dev(),
        mtime_ns: metadata.mtime() as i128 * 1_000_000_000 + metadata.mtime_nsec() as i128,
        ctime_ns: metadata.ctime() as i128 * 1_000_000_000 + metadata.ctime_nsec() as i128,
    }
}

#[cfg(unix)]
fn inbox_stat_of_file(file: &File) -> io::Result<InboxStat> {
    Ok(inbox_stat_of(&file.metadata()?))
}

#[cfg(any(windows, test))]
fn not_found_as_none<T>(result: io::Result<T>) -> io::Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

#[cfg(windows)]
fn inbox_stat_of_file(file: &File) -> io::Result<InboxStat> {
    let metadata = file.metadata()?;
    let info = winapi_util::file::information(file)?;
    Ok(inbox_stat_from_metadata(
        &metadata,
        info.volume_serial_number(),
        info.file_index(),
    ))
}

#[cfg(windows)]
fn inbox_stat_from_metadata(metadata: &Metadata, volume: u64, index: u64) -> InboxStat {
    let mtime_ns = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|duration| i128::try_from(duration.as_nanos()).unwrap_or(0))
        .unwrap_or(0);
    InboxStat {
        size: metadata.len(),
        ino: index,
        dev: volume,
        mtime_ns,
        ctime_ns: 0,
    }
}

#[cfg(not(windows))]
#[cfg(not(unix))]
fn inbox_stat_of_file(file: &File) -> io::Result<InboxStat> {
    Ok(inbox_stat_of(&file.metadata()?))
}

#[cfg(not(windows))]
#[cfg(not(unix))]
fn inbox_stat_of(metadata: &Metadata) -> InboxStat {
    // Without stable inode/device identity or ctime nanoseconds, zero identity disables
    // (dev, ino) rotation detection; size-shrink detection still covers truncation.
    let mtime_ns = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|duration| i128::try_from(duration.as_nanos()).unwrap_or(0))
        .unwrap_or(0);
    InboxStat {
        size: metadata.len(),
        ino: 0,
        dev: 0,
        mtime_ns,
        ctime_ns: 0,
    }
}

#[cfg(test)]
mod tests {
    use std::io;

    use super::not_found_as_none;

    #[test]
    fn identity_lookup_error_classification() {
        assert_eq!(
            not_found_as_none::<(u64, u64)>(Err(io::Error::from(io::ErrorKind::NotFound))).unwrap(),
            None
        );
        assert_eq!(not_found_as_none(Ok((7, 11))).unwrap(), Some((7, 11)));
        let error =
            not_found_as_none::<(u64, u64)>(Err(io::Error::from(io::ErrorKind::PermissionDenied)))
                .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    }
}
