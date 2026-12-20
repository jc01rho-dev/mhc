//! Port of `feedback/crash-marker.ts`.
//!
//! One marker file per interactive OmO process under `<stateDir>/feedback/running/<pid>.json`. A clean
//! stop removes it; a marker whose process is gone at the next launch means that run ended abnormally.
//! A launch claims a stale marker by exclusively creating `<stateDir>/feedback/claims/<fingerprint>`
//! (the marker's name and contents) before reporting it, so when launches race for the same marker
//! only the one whose create succeeds reports it and removes it: each abnormal exit is reported at most
//! once. A rename is no claim here: on Windows two launches that opened the same marker can both
//! rename it.

use std::collections::BTreeSet;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

pub type PidProbe = Arc<dyn Fn(u32) -> bool + Send + Sync>;
pub type CrashMarkerClock = Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>;
pub type StateDir = Arc<dyn Fn() -> PathBuf + Send + Sync>;

#[derive(Clone)]
pub struct CrashMarkerIo {
    pub pid: u32,
    pub is_alive: PidProbe,
    pub now: CrashMarkerClock,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AbnormalExit {
    pub started_at: String,
}

/// Only "no such process" proves a pid dead; a process owned by another user still counts as alive.
pub fn is_process_alive(pid: u32) -> bool {
    omo_config_core::migration::default_is_process_alive(pid)
}

/// A claim outlives its marker by a day, so a launch that listed the marker just before it was removed
/// still finds it.
const STALE_CLAIM_MS: i64 = 24 * 60 * 60 * 1000;

pub struct CrashMarker {
    state_dir: StateDir,
    io: CrashMarkerIo,
    own: Mutex<Option<PathBuf>>,
}

pub fn create_crash_marker(state_dir: StateDir, io: CrashMarkerIo) -> CrashMarker {
    CrashMarker {
        state_dir,
        io,
        own: Mutex::new(None),
    }
}

impl CrashMarker {
    fn feedback_dir(&self) -> PathBuf {
        (self.state_dir)().join("feedback")
    }

    fn running_dir(&self) -> PathBuf {
        self.feedback_dir().join("running")
    }

    fn claims_dir(&self) -> PathBuf {
        self.feedback_dir().join("claims")
    }

    fn prefs_path(&self) -> PathBuf {
        self.feedback_dir().join("crash-prompt.json")
    }

    pub fn take_abnormal_exits(&self) -> std::io::Result<Vec<AbnormalExit>> {
        let running = self.running_dir();
        let Ok(entries) = std::fs::read_dir(&running) else {
            return Ok(Vec::new());
        };
        let names: Vec<String> = entries
            .filter_map(Result::ok)
            .filter_map(|entry| entry.file_name().into_string().ok())
            .collect();
        let claims = self.claims_dir();
        create_private_dir(&claims)?;
        let now = (self.io.now)();
        let mut exits = Vec::new();
        let mut live = BTreeSet::new();
        for name in names {
            let Ok(pid) = name.strip_suffix(".json").unwrap_or(&name).parse::<u32>() else {
                continue;
            };
            if pid == self.io.pid || (self.io.is_alive)(pid) {
                continue;
            }
            let path = running.join(&name);
            let Some(contents) = read_marker(&path) else {
                continue;
            };
            let mut hash = Sha256::new();
            hash.update(name.as_bytes());
            hash.update(b"\0");
            hash.update(contents.as_bytes());
            let fingerprint = format!("{:x}", hash.finalize());
            let claim = claims.join(&fingerprint);
            live.insert(fingerprint);
            if !claim_exclusively(&claim)? {
                // Another launch owns this exit. A claim a day old whose marker is still here lost its
                // claimant mid-way.
                if age_ms(&claim, now) > STALE_CLAIM_MS {
                    remove_force(&path)?;
                }
                continue;
            }
            // An unreadable marker is still a run that never stopped cleanly; only its start time is unknown.
            let started_at = serde_json::from_str::<Value>(&contents)
                .ok()
                .and_then(|value| {
                    value
                        .get("startedAt")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                })
                .unwrap_or_else(|| "an unknown time".to_string());
            remove_force(&path)?;
            exits.push(AbnormalExit { started_at });
        }
        prune_claims(&claims, &live, now)?;
        Ok(exits)
    }

    pub fn mark_running(&self) -> std::io::Result<()> {
        let running = self.running_dir();
        create_private_dir(&running)?;
        let own = running.join(format!("{}.json", self.io.pid));
        let started_at = (self.io.now)().to_rfc3339_opts(SecondsFormat::Millis, true);
        write_private(
            &own,
            &json!({"pid": self.io.pid, "startedAt": started_at}).to_string(),
        )?;
        *self.own.lock().unwrap_or_else(PoisonError::into_inner) = Some(own);
        Ok(())
    }

    pub fn mark_stopped(&self) -> std::io::Result<()> {
        let own = self
            .own
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        match own {
            Some(path) => remove_force(&path),
            None => Ok(()),
        }
    }

    pub fn asking_disabled(&self) -> bool {
        std::fs::read_to_string(self.prefs_path())
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
            .and_then(|value| value.get("dontAsk").and_then(Value::as_bool))
            == Some(true)
    }
}

/// The marker's text, "" when it exists but cannot be read, or `None` when another launch already
/// removed it.
fn read_marker(path: &Path) -> Option<String> {
    match std::fs::read_to_string(path) {
        Ok(text) => Some(text),
        Err(error) if error.kind() == ErrorKind::NotFound => None,
        Err(_) => Some(String::new()),
    }
}

/// `create_new` is an atomic exclusive create on every platform: exactly one launch succeeds for a
/// fingerprint.
fn claim_exclusively(path: &Path) -> std::io::Result<bool> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    match options.open(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == ErrorKind::AlreadyExists => Ok(false),
        Err(error) => Err(error),
    }
}

fn age_ms(path: &Path, now: DateTime<Utc>) -> i64 {
    match std::fs::metadata(path).and_then(|metadata| metadata.modified()) {
        Ok(modified) => now.timestamp_millis() - DateTime::<Utc>::from(modified).timestamp_millis(),
        Err(_) => 0,
    }
}

fn prune_claims(dir: &Path, live: &BTreeSet<String>, now: DateTime<Utc>) -> std::io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        let path = dir.join(&name);
        if !live.contains(&name) && age_ms(&path, now) > STALE_CLAIM_MS {
            remove_force(&path)?;
        }
    }
    Ok(())
}

fn remove_force(path: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(path) {
        Err(error) if error.kind() != ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

fn create_private_dir(path: &Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(path)
}

fn write_private(path: &Path, text: &str) -> std::io::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    std::io::Write::write_all(&mut options.open(path)?, text.as_bytes())
}

#[cfg(test)]
#[path = "crash_marker_tests.rs"]
mod tests;
