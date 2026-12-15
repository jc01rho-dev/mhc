//! Whether a session its host held resident when it ended has work to resume (senpi#7609 / #7776 re-landed),
//! decided from the records already on disk and without opening the session: the tail of its session file, its loop
//! sidecar and the scheduled prompts. Whatever those records cannot prove idle counts as work: the failure direction
//! is one wasted open, never a lost turn.
use maho_core::host_restart_continuation::HOST_DRAIN_HOLD_KEY;
use maho_core::lifecycle_record::read_lifecycle_record;
use maho_core::schedule::store::{list_scheduled_jobs, schedule_dir};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

/// How much of a session file's end the classification reads; a record older than this is not seen.
pub const RESUME_FACT_WINDOW_BYTES: u64 = 4 * 1024 * 1024;

/// Upstream `RESUMING_STATES`: a record in one of these states is a run still to finish.
const RESUMING_STATES: [&str; 3] = ["running", "waiting_children", "waiting_background"];

/// What the classifier reads from the session file's window.
#[derive(Clone, Debug, Default)]
pub struct TailFacts {
    /// The newest readable `session-lifecycle` record of the session in the window.
    pub record: Option<Value>,
    /// The `session-hold` keys the window adds and does not release, with their kind.
    pub holds: BTreeMap<String, String>,
    /// `session-notice` ids the window holds and does not consume.
    pub unconsumed_notices: usize,
}

/// The whole fact set one park is judged by.
#[derive(Clone, Debug, Default)]
pub struct ResumeFacts {
    pub tail: TailFacts,
    pub loop_active: bool,
    pub prompt_scheduled: bool,
}

/// What the classifier made of one park; a park it could not classify resumes, and `error` says why.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ParkClassification {
    Work,
    NoWork,
    Unclassified(String),
}

impl ParkClassification {
    /// Whether the watch reopens the park: it has work, or the records could not prove it has none.
    pub fn resumes(&self) -> bool {
        !matches!(self, Self::NoWork)
    }
}

/// The senpi#7609 "What counts as work" table, first match deciding. `record: None` (no readable lifecycle record,
/// or an unreadable one that names this session) is work: an unproven park resumes.
pub fn lifecycle_needs_resume(facts: &ResumeFacts) -> bool {
    let Some(record) = facts.tail.record.as_ref() else {
        return true;
    };
    if record["runActive"] == true && record["epochSealed"] != true {
        return true;
    }
    if record["interrupted"] == true {
        return true;
    }
    if let Some(waits) = record.get("waitingOn") {
        let human = waits["human"].as_array().into_iter().flatten();
        if human
            .into_iter()
            .any(|wait| wait["kind"] == "interrupted_run")
        {
            return true;
        }
        let children = waits["children"].as_u64().unwrap_or(0);
        if children > 0
            || waits["background"]
                .as_array()
                .is_some_and(|sources| !sources.is_empty())
            || waits["childSources"]
                .as_array()
                .is_some_and(|sources| !sources.is_empty())
            || waits["childReports"]
                .as_array()
                .is_some_and(|reports| !reports.is_empty())
        {
            return true;
        }
    }
    if record["state"]
        .as_str()
        .is_some_and(|state| RESUMING_STATES.contains(&state))
    {
        return true;
    }
    if facts.tail.holds.contains_key(HOST_DRAIN_HOLD_KEY) || facts.tail.unconsumed_notices > 0 {
        return true;
    }
    // The window can miss an older hold: a `held` it does not explain is doubt. Every unattended-kind key but the
    // drain's (an unattended open, a close) explains it.
    if record["state"] == "held" && !facts.tail.holds.values().any(|kind| kind == "unattended") {
        return true;
    }
    facts.loop_active || facts.prompt_scheduled
}

/// The facts of the session file's last [`RESUME_FACT_WINDOW_BYTES`]. An I/O failure is the caller's to turn into
/// an unclassified park; a missing file is that too, as it always was for a park whose transcript is gone. A line of
/// the window that is not JSON is doubt: the window then names no lifecycle record.
pub fn read_tail_facts(session_path: &str, session_id: &str) -> std::io::Result<TailFacts> {
    let mut file = std::fs::File::open(session_path)?;
    let size = file.metadata()?.len();
    let start = size.saturating_sub(RESUME_FACT_WINDOW_BYTES);
    file.seek(SeekFrom::Start(start))?;
    let mut window = Vec::new();
    file.read_to_end(&mut window)?;
    let text = match (start, window.iter().position(|byte| *byte == b'\n')) {
        // A cut window starts mid-line: that partial line is dropped, never parsed.
        (0, _) => String::from_utf8_lossy(&window).into_owned(),
        (_, Some(newline)) => String::from_utf8_lossy(&window[newline + 1..]).into_owned(),
        (_, None) => String::new(),
    };

    let mut unreadable_record = false;
    let mut record: Option<Value> = None;
    let mut holds = BTreeMap::new();
    let mut notices = BTreeSet::new();
    for line in text.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let Ok(entry) = serde_json::from_str::<Value>(line.trim_end()) else {
            // A line that is not JSON (a write a crash cut short) may have been the record that decided this
            // session: it is doubt, never an idle session, as an unreadable lifecycle record is.
            unreadable_record = true;
            continue;
        };
        if entry["type"] != "custom" {
            continue;
        }
        let data = &entry["data"];
        match entry["customType"].as_str().unwrap_or_default() {
            "session-lifecycle" => match read_lifecycle_record(data) {
                Some(parsed) if parsed["sessionId"] == session_id => {
                    let newer = record
                        .as_ref()
                        .map(|current| {
                            parsed["seq"].as_u64().unwrap_or(0)
                                > current["seq"].as_u64().unwrap_or(0)
                        })
                        .unwrap_or(true);
                    if newer {
                        record = Some(parsed);
                    }
                }
                Some(_) => {}
                None => {
                    // A record this session owns but that cannot be read is doubt, not an idle session.
                    let owner = data["sessionId"].as_str();
                    if owner.is_none_or(|owner| owner == session_id) {
                        unreadable_record = true;
                    }
                }
            },
            "session-hold" => match data["op"].as_str() {
                Some("add") => {
                    if let Some(key) = data["key"].as_str() {
                        // The kind as its text: `Value::to_string` keeps a JSON string's quotes, which no kind matches.
                        holds.insert(
                            key.to_owned(),
                            data["kind"].as_str().unwrap_or_default().to_owned(),
                        );
                    }
                }
                Some("release") => {
                    for key in data["keys"].as_array().into_iter().flatten() {
                        if let Some(key) = key.as_str() {
                            holds.remove(key);
                        }
                    }
                }
                _ => {}
            },
            "session-notice" => {
                let held = data["notices"]
                    .as_array()
                    .cloned()
                    .unwrap_or_else(|| vec![data.clone()]);
                for held in held {
                    if let Some(id) = held["noticeId"].as_str() {
                        notices.insert(id.to_owned());
                    }
                }
            }
            "session-notices-consumed" => {
                for id in data["noticeIds"].as_array().into_iter().flatten() {
                    if let Some(id) = id.as_str() {
                        notices.remove(id);
                    }
                }
            }
            _ => {}
        }
    }
    Ok(TailFacts {
        record: if unreadable_record { None } else { record },
        holds,
        unconsumed_notices: notices.len(),
    })
}

/// Whether a `/loop` of the session has not ended. An unreadable sidecar is the caller's unclassified park.
pub fn loop_active(session_path: &str, session_id: &str) -> std::io::Result<bool> {
    let Some(dir) = Path::new(session_path).parent() else {
        return Ok(false);
    };
    Ok(
        loop_entries(dir.join("extensions").join("loop"), session_id)?
            .values()
            .any(|entry| entry["phase"] != "ended"),
    )
}

fn loop_entries(base_dir: PathBuf, session_id: &str) -> std::io::Result<BTreeMap<String, Value>> {
    let file = sidecar_file_path(&base_dir, session_id);
    let text = match std::fs::read_to_string(&file) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(error) => return Err(error),
    };
    let state: Value = serde_json::from_str(&text)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
    // Upstream's `readLoopState` refuses a sidecar whose `entries` is not an object, so a loop that cannot be read is
    // never read as an idle one.
    let Some(entries) = state["entries"].as_object() else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "loop store entries must be an object",
        ));
    };
    Ok(entries
        .iter()
        .map(|(key, entry)| (key.clone(), entry.clone()))
        .collect())
}

/// The sidecar file the loop store writes a session's state to: the store's own spelling, never a copy of it.
fn sidecar_file_path(base_dir: &Path, session_id: &str) -> PathBuf {
    maho_core::session_sidecar_store::sidecar_file_path(
        &maho_core::session_sidecar_store::SidecarStoreRef {
            base_dir: base_dir.to_string_lossy().into_owned(),
            session_id: session_id.to_owned(),
        },
    )
    .into()
}

/// The sessions the pending scheduled prompts belong to. A store with a record it cannot read cannot prove any
/// session has none, so the whole listing is an error then.
pub fn pending_prompt_sessions(agent_dir: &Path) -> Result<BTreeSet<String>, String> {
    let listing =
        list_scheduled_jobs(&schedule_dir(agent_dir)).map_err(|error| format!("{error:?}"))?;
    if let Some(invalid) = listing.invalid.first() {
        return Err(format!(
            "unreadable scheduled prompt {}: {}",
            invalid.file, invalid.error
        ));
    }
    Ok(listing
        .jobs
        .iter()
        .filter(|record| record.state == maho_core::schedule::store::ScheduledJobState::Pending)
        .map(|record| record.job.session_id.clone())
        .collect())
}

/// One watch's classifier: the scheduled-prompt store is listed once per pass ([`Self::begin_pass`]), by the first
/// park the pass classifies, and a verdict is kept for the whole watch.
pub struct ParkClassifier {
    agent_dir: Option<PathBuf>,
    scheduled: Option<Result<BTreeSet<String>, String>>,
    verdicts: BTreeMap<String, ParkClassification>,
}

impl ParkClassifier {
    /// `agent_dir` holds the scheduled prompts. Without one the store cannot be read, so no park is proven idle.
    pub fn new(agent_dir: Option<&Path>) -> Self {
        Self {
            agent_dir: agent_dir.map(Path::to_path_buf),
            scheduled: None,
            verdicts: BTreeMap::new(),
        }
    }

    /// A new watch pass lists the scheduled prompts again: a prompt scheduled since an earlier pass still counts for a
    /// park that arrives later (a draining predecessor parks its sessions over time).
    pub fn begin_pass(&mut self) {
        self.scheduled = None;
    }

    /// The verdict already kept for `identity`, if any.
    pub fn known(&self, identity: &str) -> Option<&ParkClassification> {
        self.verdicts.get(identity)
    }

    /// The verdict for one park, read once per identity: an inherited park has no live writer, so its verdict holds
    /// for the whole watch. A park rewritten for the same path by another writer is a new identity.
    pub fn classify(
        &mut self,
        session_path: &str,
        session_id: Option<&str>,
        identity: &str,
    ) -> ParkClassification {
        if let Some(known) = self.verdicts.get(identity) {
            return known.clone();
        }
        let verdict = self.classify_fresh(session_path, session_id);
        self.verdicts.insert(identity.to_owned(), verdict.clone());
        verdict
    }

    fn classify_fresh(
        &mut self,
        session_path: &str,
        session_id: Option<&str>,
    ) -> ParkClassification {
        let Some(session_id) = session_id else {
            return ParkClassification::Unclassified(format!("no session id for {session_path}"));
        };
        let Some(agent_dir) = self.agent_dir.as_deref() else {
            return ParkClassification::Unclassified(format!(
                "no agent directory to read the scheduled prompts of {session_path} from"
            ));
        };
        let scheduled = self
            .scheduled
            .get_or_insert_with(|| pending_prompt_sessions(agent_dir))
            .clone();
        let scheduled = match scheduled {
            Ok(scheduled) => scheduled,
            Err(error) => return ParkClassification::Unclassified(error),
        };
        let tail = match read_tail_facts(session_path, session_id) {
            Ok(tail) => tail,
            Err(error) => return ParkClassification::Unclassified(error.to_string()),
        };
        let loop_active = match loop_active(session_path, session_id) {
            Ok(active) => active,
            Err(error) => return ParkClassification::Unclassified(error.to_string()),
        };
        let facts = ResumeFacts {
            tail,
            loop_active,
            prompt_scheduled: scheduled.contains(session_id),
        };
        if lifecycle_needs_resume(&facts) {
            ParkClassification::Work
        } else {
            ParkClassification::NoWork
        }
    }
}

#[cfg(test)]
#[path = "host_handover_resume_fact_tests.rs"]
mod tests;
