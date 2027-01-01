//! RPC move transaction dispatch. File custody stays in the engine ledger.
use crate::session_move_wire::RpcMovePrepareSession;
use crate::session_move_wire::{MOVE_INLINE_MAX_BYTES, MOVE_INLINE_MAX_FILES};
use base64::Engine as _;
use maho_core::session_move::{
    bundle::{self, RepositoryIdentity},
    import::{StatusFile, StatusFileKind},
    inline_bundle::InlineBundleFile,
    landed_file::LandedFile,
    move_ledger::{DeclineReason, MoveLedger, MoveRecord, MoveStatus},
    ownership::{
        RefusedState, SessionOwnership, header_session_id, held_by_move, session_ownership,
    },
    prepare::{PrepareLanding, PrepareMoveOptions, prepare_move},
    repository_check::read_repository_identity,
};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

fn wire(record: MoveRecord) -> Value {
    match record {
        MoveRecord::Ready { expires_at } => json!({"state":"ready","expires_at":expires_at}),
        MoveRecord::Status(status) => status_wire(status),
    }
}

fn status_wire(status: MoveStatus) -> Value {
    match status {
        MoveStatus::Receiving => json!({"state":"receiving"}),
        MoveStatus::AcceptedRevoked => json!({"state":"accepted","revoked":true}),
        MoveStatus::Accepted => json!({"state":"accepted"}),
        MoveStatus::Declined { reason } => json!({"state":"declined","reason":reason.as_str()}),
        MoveStatus::Failed { reason } => {
            json!({"state":"failed","reason":reason.as_str(),"final":true})
        }
    }
}

fn wire_landed(landed: Option<LandedFile>) -> Option<Value> {
    match landed? {
        LandedFile::Gone => Some(json!({"landed_file":"gone"})),
        LandedFile::File {
            session_path,
            session_id,
            cwd,
        } => Some(json!({
            "session_path": session_path,
            "session_id": session_id,
            "cwd": cwd,
        })),
    }
}

fn merge_landed(mut base: Value, landed: Option<Value>) -> Value {
    if let (Some(base_obj), Some(Value::Object(extra))) = (base.as_object_mut(), landed) {
        for (k, v) in extra {
            base_obj.insert(k, v);
        }
    }
    base
}

fn refusal_with_extra(command: &Value, code: &str, detail: &str, extra: Option<Value>) -> Value {
    let error_data = merge_landed(json!({"detail": detail}), extra);
    json!({"id":command["id"],"type":"response","command":"move_session","success":false,"error":code,"errorCode":code,"errorData":error_data})
}

fn is_padded_base64(value: &str) -> bool {
    if !value.len().is_multiple_of(4) {
        return false;
    }
    let bytes = value.as_bytes();
    let pad = bytes
        .iter()
        .rev()
        .take(2)
        .take_while(|&&b| b == b'=')
        .count();
    bytes[..bytes.len() - pad]
        .iter()
        .all(|&b| b.is_ascii_alphanumeric() || b == b'+' || b == b'/')
}

fn well_shaped_repository(value: &Value) -> bool {
    let Some(obj) = value.as_object() else {
        return false;
    };
    let Some(roots) = obj.get("rootCommits").and_then(Value::as_array) else {
        return false;
    };
    if !roots.iter().all(Value::is_string) {
        return false;
    }
    matches!(
        obj.get("originUrl"),
        None | Some(Value::Null) | Some(Value::String(_))
    )
}

fn parse_wire_repository(value: &Value) -> Option<RepositoryIdentity> {
    bundle::parse_repository_identity(value)
}

fn parse_inline_files(value: &Value) -> Result<Vec<InlineBundleFile>, String> {
    let Some(items) = value.as_array() else {
        return Err(format!(
            "files must be a list of at most {MOVE_INLINE_MAX_FILES} {{ path, sha256, base64 }} entries."
        ));
    };
    if items.len() > MOVE_INLINE_MAX_FILES {
        return Err(format!(
            "files must be a list of at most {MOVE_INLINE_MAX_FILES} {{ path, sha256, base64 }} entries."
        ));
    }
    let mut files = Vec::with_capacity(items.len());
    let mut total_bytes = 0usize;
    for item in items {
        let Some(obj) = item.as_object() else {
            return Err("each file must be an object with path, sha256 and base64.".into());
        };
        let (Some(path), Some(sha256), Some(base64_str)) = (
            obj.get("path").and_then(Value::as_str),
            obj.get("sha256").and_then(Value::as_str),
            obj.get("base64").and_then(Value::as_str),
        ) else {
            return Err(
                "each file needs path and sha256 as strings and base64 as padded base64.".into(),
            );
        };
        let pad = base64_str
            .as_bytes()
            .iter()
            .rev()
            .take(2)
            .take_while(|&&b| b == b'=')
            .count();
        let approx_decoded = (base64_str.len() / 4) * 3 - pad.min((base64_str.len() / 4) * 3);
        total_bytes = total_bytes.saturating_add(approx_decoded);
        if total_bytes > MOVE_INLINE_MAX_BYTES {
            return Err(format!(
                "files hold more than the {MOVE_INLINE_MAX_BYTES} bytes an inline import takes; send the bundle folder instead."
            ));
        }
        if !is_padded_base64(base64_str)
            || base64::engine::general_purpose::STANDARD
                .decode(base64_str)
                .is_err()
        {
            return Err(
                "each file needs path and sha256 as strings and base64 as padded base64.".into(),
            );
        }
        files.push(InlineBundleFile {
            path: path.to_owned(),
            sha256: sha256.to_owned(),
            base64: base64_str.to_owned(),
        });
    }
    Ok(files)
}

const OPEN_FIELDS_THE_IMPORT_SETS: &[&str] = &["id", "type", "sessionPath", "cwd", "admissionId"];

pub fn validate_move_request(command: &Value) -> Result<(), String> {
    let op = command["op"].as_str().unwrap_or_default();
    if op == "import" {
        let has_files = command.get("files").is_some();
        let has_dir = command.get("bundleDir").is_some();
        if has_files && has_dir {
            return Err("import takes bundleDir or files, not both.".into());
        }
        if has_files {
            parse_inline_files(&command["files"])?;
            let cwd = text(command, "cwd")?;
            if !Path::new(cwd).has_root() {
                return Err("import with files needs cwd as an absolute path.".into());
            }
        } else {
            let dir = text(command, "bundleDir")?;
            let cwd = text(command, "cwd")?;
            if !Path::new(dir).has_root() || !Path::new(cwd).has_root() {
                return Err("import needs bundleDir and cwd as absolute paths.".into());
            }
        }
        if command.get("from").is_some_and(|value| !value.is_string()) {
            return Err("from must be a string.".into());
        }
        if let Some(sdir) = command.get("sessionDir") {
            let sdir_str = sdir
                .as_str()
                .filter(|s| !s.is_empty())
                .ok_or("sessionDir must be an absolute path.")?;
            if !Path::new(sdir_str).has_root() {
                return Err("sessionDir must be an absolute path.".into());
            }
        }
        if let Some(open) = command.get("open") {
            let valid = open.as_bool() == Some(true)
                || open.as_object().is_some_and(|obj| {
                    OPEN_FIELDS_THE_IMPORT_SETS
                        .iter()
                        .all(|field| !obj.contains_key(*field))
                });
            if !valid {
                return Err(
                    "open must be true or open_session fields other than id, type, sessionPath, cwd and admissionId.".into(),
                );
            }
        }
        return Ok(());
    }
    if op == "identity" {
        let sp = command
            .get("sessionPath")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let cwd = command
            .get("cwd")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        if sp.is_some() && cwd.is_some() {
            return Err(
                "identity takes sessionPath, a session file of this device, or cwd, a folder, never both.".into(),
            );
        }
        if sp.is_some() {
            return Ok(());
        }
        let Some(cwd) = cwd else {
            return Err(
                "identity needs sessionPath, a session file of this device, or cwd, a folder."
                    .into(),
            );
        };
        if !Path::new(cwd).has_root() {
            return Err("identity cwd must be an absolute path.".into());
        }
        return Ok(());
    }
    if op == "copy" {
        return validate_copy(command);
    }
    if !bundle::is_move_id(&command["moveId"]) {
        return Err("moveId must be a plain id.".into());
    }
    match op {
        "prepare" => {
            let cwd = command.get("cwd");
            if let Some(cwd_val) = cwd {
                let cwd_str = cwd_val
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .ok_or("prepare cwd must be a non-empty string.")?;
                if !Path::new(cwd_str).has_root() {
                    return Err("prepare cwd must be an absolute path.".into());
                }
            }
            if let Some(repo) = command.get("repository") {
                if cwd.is_none() {
                    return Err(
                        "prepare needs cwd, the folder the move lands in, together with repository."
                            .into(),
                    );
                }
                if !well_shaped_repository(repo) {
                    return Err(
                        "prepare repository must be { rootCommits: string[], originUrl?: string }, as the identity op answers it.".into(),
                    );
                }
            }
            let _ = parse_prepare_landing(command, cwd)?;
        }
        "cancel" => {}
        "status" => {
            let has_sp = command.get("sessionPath").is_some();
            let has_landing = command.get("landing").is_some();
            if has_sp && has_landing {
                return Err("status takes sessionPath or landing, not both.".into());
            }
            if has_sp {
                text(command, "sessionPath")?;
            }
            if let Some(landing) = command.get("landing") {
                let Some(obj) = landing.as_object() else {
                    return Err(
                        "landing must be an object: cwd, sessionFileName and, if the import named one, sessionDir.".into(),
                    );
                };
                let cwd = obj
                    .get("cwd")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty() && Path::new(s).has_root())
                    .ok_or("landing.cwd must be the absolute folder the import was given.")?;
                let _ = cwd;
                let sfn = obj
                    .get("sessionFileName")
                    .and_then(Value::as_str)
                    .filter(|s| bundle::is_session_file_name(s))
                    .ok_or(
                        "landing.sessionFileName must be the session's plain file name, as the bundle's manifest names it.",
                    )?;
                let _ = sfn;
                if let Some(sdir) = obj.get("sessionDir") {
                    let sdir_str = sdir
                        .as_str()
                        .filter(|s| !s.is_empty() && Path::new(s).has_root())
                        .ok_or("landing.sessionDir must be an absolute path.")?;
                    let _ = sdir_str;
                }
            }
        }
        "export" => {
            text(command, "sessionPath")?;
            text(command, "target")?;
            if command.get("droppedUserMessages").is_some_and(|value| {
                value
                    .as_array()
                    .is_none_or(|items| items.iter().any(|item| !item.is_string()))
            }) {
                return Err("droppedUserMessages must contain strings.".into());
            }
            if let Some(inline) = command.get("inline")
                && inline.as_bool() != Some(true)
            {
                return Err("inline must be true or omitted.".into());
            }
            if let Some(cap) = command.get("inlineMaxBytes")
                && cap.as_u64().is_none()
            {
                return Err("inlineMaxBytes must be a non-negative integer.".into());
            }
        }
        "finish" => {
            text(command, "sessionPath")?;
            let answer = &command["answer"];
            let valid = match answer["state"].as_str() {
                Some("receiving" | "accepted") => true,
                Some("declined") => matches!(
                    answer["reason"].as_str(),
                    Some(
                        "no_record"
                            | "expired"
                            | "cancelled"
                            | "chunk_without_ready"
                            | "repository"
                    )
                ),
                Some("failed") => matches!(
                    answer["reason"].as_str(),
                    Some("bundle_invalid" | "import_failed")
                ),
                _ => false,
            };
            if !valid {
                return Err("finish needs the receiver's answer from status.".into());
            }
        }
        "revoke" => {
            text(command, "sessionPath")?;
        }
        // senpi#6484: `ownership` reads the session file and changes nothing; it needs the file and the move id.
        "ownership" => {
            text(command, "sessionPath")?;
        }
        _ => return Err("invalid move operation".into()),
    }
    Ok(())
}

enum PrepareLandingWire<'a> {
    None,
    Parsed {
        session: RpcMovePrepareSession,
        session_dir: Option<&'a str>,
    },
}

/// The `session` a `prepare` names and the `sessionDir` its import will be given (senpi#6471). A `sessionDir` with
/// no `session` is refused: nothing would be looked at, and the caller would believe something had been.
fn parse_prepare_landing<'a>(
    command: &'a Value,
    cwd: Option<&Value>,
) -> Result<PrepareLandingWire<'a>, String> {
    let session = command.get("session");
    let session_dir = command.get("sessionDir");
    if session.is_none() {
        return if session_dir.is_none() {
            Ok(PrepareLandingWire::None)
        } else {
            Err(
                "prepare needs session, the session the move brings, together with sessionDir."
                    .into(),
            )
        };
    }
    if cwd.is_none() || cwd.and_then(Value::as_str).is_none() {
        return Err(
            "prepare needs cwd to be the folder the move lands in, together with session.".into(),
        );
    }
    let Some(obj) = session.and_then(Value::as_object) else {
        return Err(
            "prepare session must be { id, fileName }: the session's id and its file's name."
                .into(),
        );
    };
    let id = obj
        .get("id")
        .and_then(Value::as_str)
        .filter(|value| bundle::is_plain_id_str(value))
        .ok_or("prepare session id must be a plain id: a letter or digit, then letters, digits, '.', '_' or '-', at most 128 characters.")?;
    let file_name = obj
        .get("fileName")
        .and_then(Value::as_str)
        .filter(|value| bundle::is_session_file_name(value))
        .ok_or(
            "prepare session fileName must be a session file's own name, with no folder in it.",
        )?;
    let session_dir_str = match session_dir {
        None => None,
        Some(value) => Some(
            value
                .as_str()
                .filter(|value| !value.is_empty() && Path::new(value).has_root())
                .ok_or("sessionDir must be an absolute path.")?,
        ),
    };
    Ok(PrepareLandingWire::Parsed {
        session: RpcMovePrepareSession {
            id: id.to_owned(),
            file_name: file_name.to_owned(),
        },
        session_dir: session_dir_str,
    })
}

const PLAIN_ID_RULE: &str =
    "a letter or digit, then letters, digits, '.', '_' or '-', at most 128 characters";

/// senpi `parseCopy` (senpi#5889): the session file to copy, a plain id for the copy and, if given, the absolute
/// folder it lands in.
fn validate_copy(command: &Value) -> Result<(), String> {
    if command["sessionPath"]
        .as_str()
        .is_none_or(|path| path.trim().is_empty())
    {
        return Err("copy needs sessionPath, the session file to copy.".into());
    }
    if !bundle::is_plain_id(&command["sessionId"]) {
        return Err(format!("sessionId must be a plain id: {PLAIN_ID_RULE}."));
    }
    // `fork_from` applies the stricter rule (senpi#5930): an id ending in `.`, `_` or `-` passes the plain-id rule but
    // fails there after the target folder was created. Refused here instead, before anything is written.
    if !command["sessionId"]
        .as_str()
        .is_some_and(maho_core::session_manager::is_valid_session_id)
    {
        return Err("sessionId must end with a letter or digit.".into());
    }
    if command.get("sessionDir").is_some_and(|dir| {
        dir.as_str()
            .is_none_or(|dir| dir.trim().is_empty() || !Path::new(dir).has_root())
    }) {
        return Err("sessionDir must be an absolute path.".into());
    }
    Ok(())
}

async fn session_dir_refusal(session_dir: Option<&str>) -> Option<&'static str> {
    let dir = session_dir?;
    let mut cur = Path::new(dir);
    loop {
        if let Ok(meta) = tokio::fs::metadata(cur).await {
            if !meta.is_dir() {
                return Some("sessionDir must be a folder: a file is in its place or above it.");
            }
            return None;
        }
        cur = cur.parent()?;
    }
}

async fn landed_when_fenced(ledger: &MoveLedger, error: &str) -> Option<Value> {
    let rest = error
        .strip_prefix("move_fenced: ")
        .unwrap_or(error)
        .strip_prefix("Move ")?;
    let move_id = rest.split_whitespace().next()?;
    let record = ledger.current_record(move_id).ok().flatten()?;
    if !matches!(
        record,
        MoveRecord::Status(MoveStatus::Accepted | MoveStatus::AcceptedRevoked)
    ) {
        return None;
    }
    let (status, landed) =
        maho_core::session_move::import::answer_move_status_and_landing(ledger, move_id, None)
            .await
            .ok()?;
    let mut out = wire_landed(landed)?;
    if matches!(status, MoveStatus::AcceptedRevoked)
        && let Some(obj) = out.as_object_mut()
    {
        obj.insert("revoked".into(), Value::Bool(true));
    }
    Some(out)
}

#[derive(Debug)]
struct MoveError {
    message: String,
    data: Option<serde_json::Value>,
}
impl From<String> for MoveError {
    fn from(message: String) -> Self {
        MoveError {
            message,
            data: None,
        }
    }
}
impl From<&str> for MoveError {
    fn from(message: &str) -> Self {
        MoveError {
            message: message.to_owned(),
            data: None,
        }
    }
}

/// One hosted session this host has open, as seen by `move_session` (senpi#8900): its file and who holds it open
/// (`self` = the asking client's attachments, `other` = anyone else's).
#[derive(Clone, Debug)]
pub struct HostedOpenSession {
    pub path: String,
    pub session_id: String,
    pub self_count: u64,
    pub other_count: u64,
}

pub async fn move_session(agent_dir: &str, hosted: &[HostedOpenSession], command: &Value) -> Value {
    if let Err(error) = validate_move_request(command) {
        return refusal_with_extra(command, "invalid_move_request", &error, None);
    }
    let op = command["op"].as_str().unwrap_or_default();
    if !matches!(op, "import" | "identity" | "copy") && !bundle::is_move_id(&command["moveId"]) {
        return refusal_with_extra(
            command,
            "invalid_move_request",
            &format!("moveId must be a plain id: {PLAIN_ID_RULE}."),
            None,
        );
    }
    if (op == "import" || op == "prepare")
        && let Some(not_a_folder) =
            session_dir_refusal(command.get("sessionDir").and_then(Value::as_str)).await
    {
        return refusal_with_extra(command, "invalid_move_request", not_a_folder, None);
    }
    let root = Path::new(agent_dir).join("session-moves");
    let ledger = MoveLedger::new(root.join("ledger"));
    let id = command["moveId"].as_str().unwrap_or_default();
    let result: Result<Value, MoveError> = async {
        match op {
            "prepare" => {
                let cwd = command.get("cwd").and_then(Value::as_str).map(Path::new);
                let repo = command.get("repository").and_then(parse_wire_repository);
                let mut folder_buf: Option<PathBuf> = None;
                let mut session_buf: Option<RpcMovePrepareSession> = None;
                if let PrepareLandingWire::Parsed {
                    session,
                    session_dir,
                } = parse_prepare_landing(command, command.get("cwd"))?
                {
                    session_buf = Some(session);
                    folder_buf = Some(match session_dir {
                        Some(dir) => PathBuf::from(dir),
                        None => {
                            PathBuf::from(maho_core::session_manager::get_default_session_dir_path(
                                cwd.ok_or_else(|| {
                                    "prepare with session was validated to carry cwd".to_string()
                                })?
                                .to_string_lossy()
                                .as_ref(),
                                agent_dir,
                            ))
                        }
                    });
                }
                let sessions_root = Path::new(agent_dir).join("sessions");
                let landing = match (&session_buf, &folder_buf) {
                    (Some(session), Some(folder)) => Some(PrepareLanding {
                        session_id: &session.id,
                        session_file_name: &session.file_name,
                        session_dir: folder,
                        sessions_root: Some(sessions_root.as_path()),
                    }),
                    _ => None,
                };
                prepare_move(PrepareMoveOptions {
                    ledger: &ledger,
                    move_id: id,
                    cwd,
                    repository: repo.as_ref(),
                    landing,
                })
                .await
                .map(wire)
                .map_err(MoveError::from)
            }
            "identity" => {
                let repo = if let Some(cwd) = command.get("cwd").and_then(Value::as_str) {
                    let resolved = maho_core::session_move::session_lock::real_session_path_async(
                        Path::new(cwd),
                    )
                    .await;
                    read_repository_identity(&resolved).await?
                } else {
                    let sp = text(command, "sessionPath")?;
                    let sessions_root = Path::new(agent_dir).join("sessions");
                    maho_core::session_move::identity::read_session_repository_identity(
                        &sessions_root,
                        Path::new(sp),
                    )
                    .await?
                };
                Ok(match repo {
                    None => json!({}),
                    Some(repo) => {
                        let mut r = json!({"rootCommits": repo.root_commits});
                        if let Some(url) = repo.origin_url {
                            r["originUrl"] = Value::String(url);
                        }
                        json!({"repository": r})
                    }
                })
            }
            "cancel" => ledger
                .decline(id, DeclineReason::Cancelled)
                .await
                .map(wire)
                .map_err(|error| MoveError::from(error.to_string())),
            "status" => {
                let asked_buf: Option<(PathBuf, StatusFileKind)> = if let Some(sp) =
                    command.get("sessionPath").and_then(Value::as_str)
                {
                    Some((PathBuf::from(sp), StatusFileKind::Copy))
                } else if let Some(landing) = command.get("landing").and_then(Value::as_object) {
                    let cwd = landing
                        .get("cwd")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let sfn = landing
                        .get("sessionFileName")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let sdir = match landing.get("sessionDir").and_then(Value::as_str) {
                        Some(dir) => PathBuf::from(dir),
                        None => {
                            PathBuf::from(maho_core::session_manager::get_default_session_dir_path(
                                cwd, agent_dir,
                            ))
                        }
                    };
                    Some((sdir.join(sfn), StatusFileKind::Landing))
                } else {
                    None
                };
                let asked = asked_buf.as_ref().map(|(file, kind)| StatusFile {
                    file: file.as_path(),
                    kind: *kind,
                });
                let (status, landed) =
                    maho_core::session_move::import::answer_move_status_and_landing(
                        &ledger, id, asked,
                    )
                    .await?;
                Ok(merge_landed(status_wire(status), wire_landed(landed)))
            }
            "export" => {
                let path = &ordered_real_path(text(command, "sessionPath")?).await;
                closed_with_data(hosted, &path.to_string_lossy())?;
                let entries = load_entries(path).await;
                if !matches!(
                    session_ownership(&entries),
                    SessionOwnership::Refused(ref owner)
                        if owner.state == RefusedState::Moving && owner.move_id == id
                ) {
                    return Err("move_not_released: release the session for this move first".into());
                }
                let destination = root.join("outgoing").join(id);
                let dropped = command["droppedUserMessages"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect::<Vec<_>>();
                let state =
                    maho_core::session_move::extension_state::sealed_outgoing_state_dir(path, id)
                        .await?;
                let guard = || closed(hosted, &path.to_string_lossy());
                let inline_max_bytes =
                    (command.get("inline").and_then(Value::as_bool) == Some(true)).then(|| {
                        command
                            .get("inlineMaxBytes")
                            .and_then(Value::as_u64)
                            .map_or(MOVE_INLINE_MAX_BYTES, |n| {
                                (n as usize).min(MOVE_INLINE_MAX_BYTES)
                            })
                    });
                let (manifest, inline_files) =
                    maho_core::session_move::export::export_session_for_move_and_read(
                        maho_core::session_move::export::ExportSessionForMoveOptions {
                            session_file: path,
                            move_id: id,
                            target: text(command, "target")?,
                            dropped_user_messages: &dropped,
                            bundle_dir: &destination,
                            extension_state_dir: state.as_deref(),
                            resolve_extension_state: None,
                            guard: Some(&guard),
                            locked_guard: Some(&guard),
                        },
                        |written| {
                            let written = written.to_owned();
                            async move {
                                match inline_max_bytes {
                                    Some(max_bytes) => {
                                        maho_core::session_move::inline_bundle::read_inline_bundle(
                                            &written,
                                            max_bytes,
                                            MOVE_INLINE_MAX_FILES,
                                        )
                                        .await
                                    }
                                    None => Ok(None),
                                }
                            }
                        },
                    )
                    .await?;
                let files = 1
                    + manifest.sidecars.len()
                    + manifest
                        .payloads
                        .iter()
                        .map(|payload| payload.files.len())
                        .sum::<usize>();
                let mut out = json!({
                    "move_id": id,
                    "session_id": manifest.session_id,
                    "bundle_dir": destination,
                    "files": files,
                });
                if let Some(inline) = inline_files {
                    out["inline_files"] = serde_json::to_value(inline).unwrap_or(Value::Null);
                }
                Ok(out)
            }
            "finish" => {
                let path = &ordered_real_path(text(command, "sessionPath")?).await;
                closed_with_data(hosted, &path.to_string_lossy())?;
                let guard = || closed(hosted, &path.to_string_lossy());
                let answer =
                    maho_core::session_move::move_ledger::parse_move_status(&command["answer"])
                        .ok_or("invalid_move_request: invalid move answer")?;
                let settled = maho_core::session_move::finish::finish_move(
                    maho_core::session_move::finish::FinishMoveOptions {
                        session_file: path,
                        bundle_dir: &root.join("outgoing").join(id),
                        move_id: id,
                        answer: &answer,
                        guard: Some(&guard),
                    },
                )
                .await?;
                let entries = load_entries(path).await;
                let state = match session_ownership(&entries) {
                    SessionOwnership::Writable => "writable",
                    SessionOwnership::Refused(owner) => {
                        if owner.state == RefusedState::Moved {
                            "moved"
                        } else {
                            "moving"
                        }
                    }
                };
                if state == "writable" {
                    Ok(json!({"ownership":state,"held_this_move":settled.held_this_move}))
                } else {
                    Ok(json!({"ownership":state}))
                }
            }
            "import" => {
                let cwd = Path::new(text(command, "cwd")?);
                let dir = match command.get("sessionDir").and_then(Value::as_str) {
                    Some(sdir) => PathBuf::from(sdir),
                    None => {
                        PathBuf::from(maho_core::session_manager::get_default_session_dir_with(
                            &cwd.to_string_lossy(),
                            agent_dir,
                        ))
                    }
                };
                let from = command["from"].as_str();
                let sessions_root_buf = Path::new(agent_dir).join("sessions");
                let sessions_root = sessions_root_buf.as_path();
                let outcome = if command.get("files").is_some() {
                    let files = parse_inline_files(&command["files"])?;
                    let incoming = root.join("incoming");
                    maho_core::session_move::inline_bundle::with_staged_inline_bundle(
                        &files,
                        &incoming,
                        |bundle_dir, sent| {
                            let ledger_ref = &ledger;
                            let dir_ref = &dir;
                            async move {
                                maho_core::session_move::import::import_moved_session_with_sent(
                                    maho_core::session_move::import::ImportMovedSessionOptions {
                                        bundle_dir: &bundle_dir,
                                        target_cwd: cwd,
                                        ledger: ledger_ref,
                                        session_dir: Some(dir_ref),
                                        sessions_root: Some(sessions_root),
                                        from,
                                        read_identity: None,
                                    },
                                    Some(&sent),
                                )
                                .await
                            }
                        },
                    )
                    .await?
                } else {
                    maho_core::session_move::import::import_moved_session(
                        maho_core::session_move::import::ImportMovedSessionOptions {
                            bundle_dir: Path::new(text(command, "bundleDir")?),
                            target_cwd: cwd,
                            ledger: &ledger,
                            session_dir: Some(&dir),
                            sessions_root: Some(sessions_root),
                            from,
                            read_identity: None,
                        },
                    )
                    .await?
                };
                let entries = load_entries(&outcome).await;
                Ok(json!({
                    "session_id": header_session_id(&entries),
                    "session_path": outcome,
                }))
            }
            "revoke" => {
                let path = &ordered_real_path(text(command, "sessionPath")?).await;
                closed_with_data(hosted, &path.to_string_lossy())?;
                let guard = || closed(hosted, &path.to_string_lossy());
                maho_core::session_move::revoke::revoke_imported_move(
                    maho_core::session_move::revoke::RevokeMoveOptions {
                        session_file: path,
                        move_id: id,
                        ledger: &ledger,
                        guard: Some(&guard),
                    },
                )
                .await?;
                Ok(json!({"ownership":"moved"}))
            }
            "ownership" => {
                // senpi#6484: the sender's read-only question. The file is read once and nothing else is touched: no
                // move lock, no record, no write, and the bundle is never opened.
                let path = &ordered_real_path(text(command, "sessionPath")?).await;
                let entries = load_entries(path).await;
                // A missing file reads as no entries, and no entries must never read as writable: a stale path would
                // look taken back.
                if header_session_id(&entries).is_none() {
                    return Err(format!(
                        "{}: There is no session file at that path: the file is missing or has no session header.",
                        crate::session_move_wire::RPC_ERROR_NOT_A_SESSION_FILE
                    )
                    .into());
                }
                let (ownership, sealed_for_move) =
                    match session_ownership(&entries) {
                        SessionOwnership::Writable => ("writable", false),
                        SessionOwnership::Refused(owner) => (
                            if owner.state == RefusedState::Moved {
                                "moved"
                            } else {
                                "moving"
                            },
                            owner.state == RefusedState::Moving && owner.move_id == id,
                        ),
                    };
                Ok(json!({
                    "ownership": ownership,
                    "sealed_for_move": sealed_for_move,
                    "held_this_move": held_by_move(&entries, id),
                }))
            }
            "copy" => {
                // senpi#5889: the copy lands in `sessionDir`, or in this host's session folder for the source's
                // working directory.
                let source = ordered_real_path(text(command, "sessionPath")?).await;
                let session_dir = command
                    .get("sessionDir")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let copied = maho_core::session_move::copy::copy_session_as(
                    maho_core::session_move::copy::CopySessionOptions {
                        source_file: &source,
                        session_id: command["sessionId"].as_str().unwrap_or_default(),
                        session_dir: &|cwd: &str| -> String {
                            session_dir.clone().unwrap_or_else(|| {
                                maho_core::session_manager::get_default_session_dir_with(
                                    cwd, agent_dir,
                                )
                            })
                        },
                    },
                )
                .await?;
                Ok(json!({"session_id": copied.session_id, "session_path": copied.session_path}))
            }
            _ => Err("invalid_move_request: invalid move operation".into()),
        }
    }
    .await;
    match result {
        Ok(data) => {
            json!({"id":command["id"],"type":"response","command":"move_session","success":true,"data":data})
        }
        Err(error) => {
            let (code, detail) = refusal_for(&error.message, op);
            let extra = if code == "move_fenced" {
                landed_when_fenced(&ledger, &error.message).await
            } else if code == "session_open_here" {
                error.data.or_else(|| {
                    command
                        .get("sessionPath")
                        .and_then(Value::as_str)
                        .and_then(|path| open_here_data(hosted, path))
                })
            } else {
                None
            };
            refusal_with_extra(command, code, detail, extra)
        }
    }
}

/// The `session_held` detail for the ops that take the move lock but make no export (`finish`, `revoke`) when every
/// holder is this host's own process: the lock refusal changed nothing (senpi#8284 review).
pub const HELD_HERE_STILL_STOPPING_NOTHING_CHANGED: &str = "This session has not finished stopping on this host, so nothing was changed. Send the same request again in a moment.";

/// The wire code and detail a failed move step is refused with. The move core's `ESESSIONHELD` is the wire's
/// `session_held` (senpi `RENAMED_CODES`); its detail is the message after the core code, except that the
/// still-stopping detail names what `op` left undone (senpi `refusalDetail(cause, op)`).
fn refusal_for<'a>(error: &'a str, op: &str) -> (&'a str, &'a str) {
    if let Some(detail) = error.strip_prefix("ESESSIONHELD: ") {
        let detail = if op != "export"
            && detail == maho_core::session_move::session_lock::HELD_HERE_STILL_STOPPING
        {
            HELD_HERE_STILL_STOPPING_NOTHING_CHANGED
        } else {
            detail
        };
        return (crate::session_held::RPC_ERROR_SESSION_HELD, detail);
    }
    let code = error
        .split(':')
        .next()
        .filter(|code| {
            matches!(
                *code,
                "invalid_move_request"
                    | "session_open_here"
                    | "move_not_released"
                    | "move_mismatch"
                    | "move_bundle_invalid"
                    | "move_repository_mismatch"
                    | "move_target_occupied"
                    | "move_already_moved"
                    | "move_fenced"
                    | "not_a_session_file"
            )
        })
        .unwrap_or(if error.contains("can no longer be imported") {
            "move_fenced"
        } else if error.contains("could not be verified") {
            "move_bundle_invalid"
        } else {
            "move_failed"
        });
    (code, error)
}

/// senpi `orderedRealPath`: resolves a session file's real path off the async workers, serialized per resolved path so
/// the move steps for one file enter the per-file move lock in the order they were called.
async fn ordered_real_path(path: &str) -> PathBuf {
    static CHAINS: std::sync::OnceLock<
        std::sync::Mutex<
            std::collections::HashMap<PathBuf, std::sync::Arc<tokio::sync::Mutex<()>>>,
        >,
    > = std::sync::OnceLock::new();
    let key = std::path::absolute(path).unwrap_or_else(|_| PathBuf::from(path));
    let chain = std::sync::Arc::clone(
        CHAINS
            .get_or_init(Default::default)
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry(key.clone())
            .or_default(),
    );
    let turn = chain.lock().await;
    let resolved = tokio::fs::canonicalize(path)
        .await
        .unwrap_or_else(|_| PathBuf::from(path));
    drop(turn);
    let mut chains = CHAINS
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if chains.get(&key).is_some_and(|tail| {
        std::sync::Arc::ptr_eq(tail, &chain) && std::sync::Arc::strong_count(tail) == 2
    }) {
        chains.remove(&key);
    }
    resolved
}

fn text<'a>(command: &'a Value, key: &str) -> Result<&'a str, String> {
    command[key]
        .as_str()
        .filter(|value| !value.is_empty())
        .ok_or_else(|| format!("invalid_move_request: missing {key}"))
}

fn closed(hosted: &[HostedOpenSession], session_path: &str) -> Result<(), String> {
    let target = std::fs::canonicalize(session_path).ok();
    if hosted.iter().any(|entry| {
        entry.path == session_path
            || target.as_ref().is_some_and(|target| {
                std::fs::canonicalize(&entry.path).ok().as_ref() == Some(target)
            })
    }) {
        return Err("session_open_here: session is open on this host".into());
    }
    Ok(())
}

fn open_here_data(hosted: &[HostedOpenSession], session_path: &str) -> Option<Value> {
    let target = std::fs::canonicalize(session_path).ok();
    for entry in hosted {
        if entry.path == session_path
            || target.as_ref().is_some_and(|target| {
                std::fs::canonicalize(&entry.path).ok().as_ref() == Some(target)
            })
        {
            let data = crate::session_move_wire::RpcMoveOpenHereData {
                holders: crate::session_move_wire::RpcMoveOpenHereHolders {
                    self_count: entry.self_count,
                    other: entry.other_count,
                },
                session_id: entry.session_id.clone(),
            };
            return Some(serde_json::to_value(data).unwrap_or(serde_json::Value::Null));
        }
    }
    None
}

fn closed_with_data(hosted: &[HostedOpenSession], session_path: &str) -> Result<(), MoveError> {
    if let Some(data) = open_here_data(hosted, session_path) {
        return Err(MoveError {
            message: "session_open_here: session is open on this host".into(),
            data: Some(data),
        });
    }
    Ok(())
}

async fn load_entries(path: &Path) -> Vec<Value> {
    maho_core::session_entry_file::load_entries_from_file_async(path, None).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use maho_core::session_move::session_lock::HELD_HERE_STILL_STOPPING;

    #[tokio::test]
    async fn session_open_here_carries_holders() {
        let hosted = vec![HostedOpenSession {
            path: "/tmp/s.jsonl".to_owned(),
            session_id: "sid-1".to_owned(),
            self_count: 1,
            other_count: 0,
        }];
        let resp = move_session(
            "/tmp/agent",
            &hosted,
            &serde_json::json!({
                "id": "1",
                "op": "export",
                "sessionPath": "/tmp/s.jsonl",
                "moveId": "m-1",
                "target": "device-b",
            }),
        )
        .await;
        assert_eq!(resp["success"], false);
        assert_eq!(resp["error"], "session_open_here");
        assert_eq!(resp["errorData"]["holders"]["self"], 1);
        assert_eq!(resp["errorData"]["holders"]["other"], 0);
        assert_eq!(resp["errorData"]["sessionId"], "sid-1");

        let finish = move_session(
            "/tmp/agent",
            &hosted,
            &serde_json::json!({
                "id": "2",
                "op": "finish",
                "sessionPath": "/tmp/s.jsonl",
                "moveId": "m-1",
                "answer": {"state": "accepted"},
            }),
        )
        .await;
        assert_eq!(finish["success"], false);
        assert_eq!(finish["error"], "session_open_here");
        assert_eq!(finish["errorData"]["holders"]["self"], 1);
        assert_eq!(finish["errorData"]["holders"]["other"], 0);
        assert_eq!(finish["errorData"]["sessionId"], "sid-1");

        let revoke = move_session(
            "/tmp/agent",
            &hosted,
            &serde_json::json!({
                "id": "3",
                "op": "revoke",
                "sessionPath": "/tmp/s.jsonl",
                "moveId": "m-1",
            }),
        )
        .await;
        assert_eq!(revoke["success"], false);
        assert_eq!(revoke["error"], "session_open_here");
        assert_eq!(revoke["errorData"]["holders"]["self"], 1);
        assert_eq!(revoke["errorData"]["holders"]["other"], 0);
        assert_eq!(revoke["errorData"]["sessionId"], "sid-1");
    }

    #[test]
    fn a_failed_move_record_is_answered_final_on_the_wire() {
        let failed = MoveStatus::Failed {
            reason: maho_core::session_move::move_ledger::FailReason::ImportFailed,
        };
        let expected = json!({"state": "failed", "reason": "import_failed", "final": true});
        assert_eq!(status_wire(failed.clone()), expected);
        assert_eq!(wire(MoveRecord::Status(failed)), expected);
        assert!(status_wire(MoveStatus::Receiving).get("final").is_none());
    }

    #[test]
    fn a_session_this_host_still_holds_is_refused_session_held_with_the_still_stopping_detail() {
        let error = format!("ESESSIONHELD: {HELD_HERE_STILL_STOPPING}");
        assert_eq!(
            refusal_for(&error, "export"),
            ("session_held", HELD_HERE_STILL_STOPPING)
        );
    }

    // senpi 6593-export-held-here-stopping.test.ts (#8284 review): `finish` and `revoke` take the same move lock; refused
    // while this host still stops the session, they say nothing was changed, never that an export was not made.
    #[test]
    fn a_refused_finish_or_revoke_while_this_host_still_stops_says_nothing_was_changed() {
        let error = format!("ESESSIONHELD: {HELD_HERE_STILL_STOPPING}");
        for op in ["finish", "revoke"] {
            assert_eq!(
                refusal_for(&error, op),
                ("session_held", HELD_HERE_STILL_STOPPING_NOTHING_CHANGED),
                "{op}"
            );
        }
    }

    #[test]
    fn a_session_another_process_holds_is_refused_session_held_naming_it() {
        for op in ["export", "finish", "revoke"] {
            assert_eq!(
                refusal_for("ESESSIONHELD: /s/a.jsonl is held by 9", op),
                ("session_held", "/s/a.jsonl is held by 9"),
                "{op}"
            );
        }
    }

    #[test]
    fn other_failed_steps_keep_their_code_and_the_whole_message() {
        assert_eq!(
            refusal_for("move_fenced: gone", "import"),
            ("move_fenced", "move_fenced: gone")
        );
        assert_eq!(
            refusal_for("disk exploded", "finish"),
            ("move_failed", "disk exploded")
        );
    }

    #[tokio::test]
    async fn ordered_real_path_preserves_call_order_and_drops_its_chain() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("s.jsonl");
        std::fs::write(&file, "{}\n").unwrap();
        let path = file.to_string_lossy().into_owned();
        let order = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut tasks = Vec::new();
        for index in 0..8 {
            let path = path.clone();
            let order = std::sync::Arc::clone(&order);
            tasks.push(tokio::spawn(async move {
                let resolved = ordered_real_path(&path).await;
                order.lock().unwrap().push(index);
                resolved
            }));
        }
        for task in tasks {
            assert_eq!(task.await.unwrap(), std::fs::canonicalize(&file).unwrap());
        }
        assert_eq!(*order.lock().unwrap(), (0..8).collect::<Vec<_>>());
    }

    #[tokio::test]
    async fn identity_prepare_inline_export_import_and_status_landing_round_trip() {
        let temp = tempfile::tempdir().unwrap();
        let agent_dir = temp.path().join("agent");
        let sessions_dir = agent_dir.join("sessions").join("--repo--");
        std::fs::create_dir_all(&sessions_dir).unwrap();
        let repo_dir = temp.path().join("repo");
        std::fs::create_dir_all(&repo_dir).unwrap();

        let session_file = sessions_dir.join("2026-11-11_s1.jsonl");
        std::fs::write(
            &session_file,
            format!(
                "{}\n{}\n",
                json!({"type":"session","id":"s1","cwd":repo_dir.to_string_lossy()}),
                json!({"type":"custom","customType":"session_released","data":{"reason":"move","move_id":"m-inline","session_id":"s1","target":"dev-b","released_at":"2026-11-11T00:00:00.000Z"}})
            ),
        )
        .unwrap();

        let id_resp = move_session(
            &agent_dir.to_string_lossy(),
            &[],
            &json!({
                "id": "1",
                "op": "identity",
                "sessionPath": session_file.to_string_lossy(),
            }),
        )
        .await;
        assert_eq!(id_resp["success"], true);
        assert_eq!(id_resp["data"], json!({}));

        let outside_resp = move_session(
            &agent_dir.to_string_lossy(),
            &[],
            &json!({
                "id": "2",
                "op": "identity",
                "sessionPath": temp.path().join("outside.jsonl").to_string_lossy(),
            }),
        )
        .await;
        assert_eq!(outside_resp["success"], false);
        assert_eq!(outside_resp["errorCode"], "move_failed");

        let export_resp = move_session(
            &agent_dir.to_string_lossy(),
            &[],
            &json!({
                "id": "3",
                "op": "export",
                "sessionPath": session_file.to_string_lossy(),
                "moveId": "m-inline",
                "target": "dev-b",
                "inline": true,
            }),
        )
        .await;
        assert_eq!(export_resp["success"], true);
        let inline_files = export_resp["data"]["inline_files"]
            .as_array()
            .expect("inline_files")
            .clone();
        assert!(!inline_files.is_empty());
        assert_eq!(inline_files[0]["path"], "manifest.json");

        let receiver_agent = temp.path().join("receiver-agent");
        let target_session_dir = temp.path().join("custom-sessions");
        let prep1 = move_session(
            &receiver_agent.to_string_lossy(),
            &[],
            &json!({
                "id": "4",
                "op": "prepare",
                "moveId": "m-inline",
            }),
        )
        .await;
        assert_eq!(prep1["success"], true);
        assert_eq!(prep1["data"]["state"], "ready");

        let status_landing = move_session(
            &receiver_agent.to_string_lossy(),
            &[],
            &json!({
                "id": "5",
                "op": "status",
                "moveId": "m-inline",
                "landing": {
                    "cwd": repo_dir.to_string_lossy(),
                    "sessionFileName": "2026-11-11_s1.jsonl",
                    "sessionDir": target_session_dir.to_string_lossy(),
                },
            }),
        )
        .await;
        assert_eq!(status_landing["success"], true);
        assert_eq!(status_landing["data"]["state"], "receiving");
    }

    #[test]
    fn validate_move_request_accepts_a_prepare_that_names_its_session_and_refuses_the_rest() {
        let repo = "/repo";
        let named = json!({"op":"prepare","moveId":"m1","cwd":repo,"session":{"id":"s1","fileName":"2026-01-01_s1.jsonl"}});
        assert!(validate_move_request(&named).is_ok());
        let with_dir = json!({"op":"prepare","moveId":"m1","cwd":repo,"sessionDir":"/custom","session":{"id":"s1","fileName":"2026-01-01_s1.jsonl"}});
        assert!(validate_move_request(&with_dir).is_ok());
        for bad in [
            json!({"op":"prepare","moveId":"m1","session":{"id":"s1","fileName":"2026-01-01_s1.jsonl"}}),
            json!({"op":"prepare","moveId":"m1","cwd":null,"session":{"id":"s1","fileName":"2026-01-01_s1.jsonl"}}),
            json!({"op":"prepare","moveId":"m1","cwd":42,"session":{"id":"s1","fileName":"2026-01-01_s1.jsonl"}}),
            json!({"op":"prepare","moveId":"m1","cwd":repo,"session":"plain"}),
            json!({"op":"prepare","moveId":"m1","cwd":repo,"session":{"id":"../escape","fileName":"2026-01-01_s1.jsonl"}}),
            json!({"op":"prepare","moveId":"m1","cwd":repo,"session":{"id":"s1","fileName":"sub/2026-01-01_s1.jsonl"}}),
            json!({"op":"prepare","moveId":"m1","cwd":repo,"sessionDir":"relative","session":{"id":"s1","fileName":"2026-01-01_s1.jsonl"}}),
            json!({"op":"prepare","moveId":"m1","cwd":repo,"sessionDir":"/custom"}),
        ] {
            assert!(validate_move_request(&bad).is_err(), "{bad}");
        }
        let unnamed = json!({"op":"prepare","moveId":"m1","cwd":repo,"repository":{"rootCommits":["a".repeat(40)]}});
        assert!(
            validate_move_request(&unnamed).is_ok(),
            "an unnamed prepare still readies the move"
        );
    }

    /// A real checkout, so a `prepare` can record the root commit `identity` answers for it.
    fn init_checkout(dir: &Path) -> String {
        let git = |args: &[&str]| {
            let output = std::process::Command::new("git")
                .arg("-C")
                .arg(dir)
                .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
                .args(args)
                .output()
                .expect("git");
            assert!(output.status.success(), "git {args:?} failed");
            String::from_utf8_lossy(&output.stdout).trim().to_owned()
        };
        git(&["init", "-q"]);
        git(&["commit", "-q", "--allow-empty", "-m", "root"]);
        git(&["rev-list", "--max-parents=0", "HEAD"])
    }

    #[tokio::test]
    async fn prepare_that_names_its_session_refuses_occupied_and_readies_free_landing_files() {
        let temp = tempfile::tempdir().unwrap();
        let agent_dir = temp.path().join("agent");
        let repo_dir = temp.path().join("repo");
        std::fs::create_dir_all(&repo_dir).unwrap();
        let root = init_checkout(&repo_dir);
        let landing_dir = temp.path().join("custom-sessions");
        std::fs::create_dir_all(&landing_dir).unwrap();
        let landing = landing_dir.join("2026-01-01_s1.jsonl");
        std::fs::write(
            &landing,
            format!(
                "{}\n{}",
                json!({"type":"session","id":"s2","cwd":repo_dir.to_string_lossy()}),
                json!({"type":"message","id":"m1"})
            ),
        )
        .unwrap();
        let prepare = |move_id: &str, recorded_root: &str| json!({"id":move_id,"op":"prepare","moveId":move_id,"cwd":repo_dir.to_string_lossy(),"repository":{"rootCommits":[recorded_root]},"session":{"id":"s1","fileName":"2026-01-01_s1.jsonl"},"sessionDir":landing_dir.to_string_lossy()});

        let occupied =
            move_session(&agent_dir.to_string_lossy(), &[], &prepare("m-occ", &root)).await;
        assert_eq!(occupied["success"], false);
        assert_eq!(occupied["errorCode"], "move_target_occupied");
        assert!(
            !agent_dir.join("session-moves/ledger/m-occ.json").exists()
                && !agent_dir.join("session-moves/ledger").exists(),
            "a refused occupied prepare journals no ledger at all"
        );

        let other_repository = "b".repeat(40);
        let mismatch = move_session(
            &agent_dir.to_string_lossy(),
            &[],
            &prepare("m-other", &other_repository),
        )
        .await;
        assert_eq!(
            mismatch["errorCode"], "move_repository_mismatch",
            "the repository refusal comes first"
        );

        std::fs::remove_file(&landing).unwrap();
        let ready =
            move_session(&agent_dir.to_string_lossy(), &[], &prepare("m-free", &root)).await;
        assert_eq!(ready["success"], true, "{ready}");
        assert_eq!(ready["data"]["state"], "ready");
        assert!(!landing.exists(), "prepare only reads");
    }

    /// A session `s1` in `folder` that moved away (sealed for move `m-1`, then `session_moved`): this host refuses
    /// every write to it.
    fn moved_away_session(folder: &Path, cwd: &Path) -> PathBuf {
        std::fs::create_dir_all(folder).unwrap();
        let path = folder.join("2026-11-11T00-00-00-000Z_s1.jsonl");
        let entries = [
            json!({"type":"session","version":3,"id":"s1","timestamp":"2026-11-11T00:00:00.000Z","cwd":cwd.to_string_lossy()}),
            json!({"type":"message","id":"e1","parentId":null,"timestamp":"2026-11-11T00:00:01.000Z","message":{"role":"user","content":"remember 42","timestamp":1}}),
            json!({"type":"custom","customType":"session_released","id":"e2","parentId":"e1","timestamp":"2026-11-11T00:00:02.000Z","data":{"reason":"move","move_id":"m-1","session_id":"s1","target":"dev-b"}}),
            json!({"type":"custom","customType":"session_moved","id":"e3","parentId":"e2","timestamp":"2026-11-11T00:00:03.000Z","data":{"move_id":"m-1","session_id":"s1","target":"dev-b"}}),
        ];
        let mut text = String::new();
        for entry in entries {
            text.push_str(&entry.to_string());
            text.push('\n');
        }
        std::fs::write(&path, text).unwrap();
        path
    }

    fn entries_of(path: &Path) -> Vec<Value> {
        maho_core::session_manager::load_entries_from_file(&path.to_string_lossy())
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    async fn copy(agent_dir: &Path, mut command: Value) -> Value {
        command["id"] = json!("c");
        command["op"] = json!("copy");
        move_session(&agent_dir.to_string_lossy(), &[], &command).await
    }

    // senpi rpc-move-session-copy.test.ts (senpi#5889): a session that is read-only here copies into a new, writable
    // session under the new id, in this host's folder for the source's cwd; the source is only read.
    #[tokio::test]
    async fn copy_writes_a_writable_session_under_the_new_id_and_leaves_the_source_as_it_was() {
        let temp = tempfile::tempdir().unwrap();
        let (agent_dir, repo) = (temp.path().join("agent"), temp.path().join("repo"));
        std::fs::create_dir_all(&repo).unwrap();
        let source = moved_away_session(&temp.path().join("from"), &repo);
        let before = std::fs::read_to_string(&source).unwrap();

        let reply = copy(
            &agent_dir,
            json!({"sessionPath": source.to_string_lossy(), "sessionId": "copy-5889"}),
        )
        .await;

        assert_eq!(reply["success"], true, "{reply}");
        assert_eq!(reply["data"]["session_id"], "copy-5889");
        let copy_path = PathBuf::from(reply["data"]["session_path"].as_str().unwrap());
        let default_dir = maho_core::session_manager::get_default_session_dir_path(
            &repo.to_string_lossy(),
            &agent_dir.to_string_lossy(),
        );
        assert_eq!(copy_path.parent(), Some(Path::new(&default_dir)));
        let copied = entries_of(&copy_path);
        assert_eq!(
            maho_core::session_move::ownership::header_session_id(&copied),
            Some("copy-5889")
        );
        assert!(
            std::fs::read_to_string(&copy_path)
                .unwrap()
                .contains("remember 42")
        );
        assert_eq!(session_ownership(&copied), SessionOwnership::Writable);
        assert_eq!(std::fs::read_to_string(&source).unwrap(), before);
        assert!(matches!(
            session_ownership(&entries_of(&source)),
            SessionOwnership::Refused(_)
        ));
    }

    #[tokio::test]
    async fn copy_lands_in_the_session_dir_it_names() {
        let temp = tempfile::tempdir().unwrap();
        let (agent_dir, repo) = (temp.path().join("agent"), temp.path().join("repo"));
        std::fs::create_dir_all(&repo).unwrap();
        let source = moved_away_session(&temp.path().join("from"), &repo);
        let session_dir = temp.path().join("chosen");

        let reply = copy(
            &agent_dir,
            json!({"sessionPath": source.to_string_lossy(), "sessionId": "copy-5889", "sessionDir": session_dir.to_string_lossy()}),
        )
        .await;

        assert_eq!(reply["success"], true, "{reply}");
        assert_eq!(
            Path::new(reply["data"]["session_path"].as_str().unwrap()).parent(),
            Some(session_dir.as_path())
        );
    }

    // senpi#5889: an id a session file in that folder already carries is refused `move_target_occupied`; the source's
    // own id or an id that is not plain is refused `invalid_move_request`. Nothing is written.
    #[tokio::test]
    async fn copy_refuses_a_taken_own_or_unplain_id_and_writes_nothing() {
        for (session_id, code) in [
            ("taken", "move_target_occupied"),
            ("s1", "invalid_move_request"),
            ("../escape", "invalid_move_request"),
            ("copy-", "invalid_move_request"),
            ("a.", "invalid_move_request"),
        ] {
            let temp = tempfile::tempdir().unwrap();
            let (agent_dir, repo) = (temp.path().join("agent"), temp.path().join("repo"));
            std::fs::create_dir_all(&repo).unwrap();
            let source = moved_away_session(&temp.path().join("from"), &repo);
            let dir = PathBuf::from(maho_core::session_manager::get_default_session_dir_with(
                &repo.to_string_lossy(),
                &agent_dir.to_string_lossy(),
            ));
            let command = json!({"sessionPath": source.to_string_lossy(), "sessionId": session_id});
            if session_id == "taken" {
                assert_eq!(copy(&agent_dir, command.clone()).await["success"], true);
            }
            let files = names(&dir);

            let reply = copy(&agent_dir, command).await;

            assert_eq!(reply["errorCode"], code, "{session_id}: {reply}");
            assert_eq!(names(&dir), files, "{session_id}");
            assert!(source.exists());
        }
    }

    // senpi#5930: a copy inherits the ownership entries naming the session it was copied from; copied back under
    // that older id it would refuse every write, so the copy is refused `invalid_move_request` and writes nothing.
    #[tokio::test]
    async fn copying_a_copy_back_under_an_id_its_inherited_entries_name_is_refused() {
        let temp = tempfile::tempdir().unwrap();
        let (agent_dir, repo) = (temp.path().join("agent"), temp.path().join("repo"));
        std::fs::create_dir_all(&repo).unwrap();
        let source = moved_away_session(&temp.path().join("from"), &repo);
        let session_dir = temp.path().join("copies");
        let first = copy(
            &agent_dir,
            json!({"sessionPath": source.to_string_lossy(), "sessionId": "copy-5930", "sessionDir": session_dir.to_string_lossy()}),
        )
        .await;
        assert_eq!(first["success"], true, "{first}");
        let files = names(&session_dir);

        let reply = copy(
            &agent_dir,
            json!({"sessionPath": first["data"]["session_path"], "sessionId": "s1", "sessionDir": session_dir.to_string_lossy()}),
        )
        .await;

        assert_eq!(reply["errorCode"], "invalid_move_request", "{reply}");
        assert_eq!(names(&session_dir), files);
    }

    /// A session `s1` in `folder` sealed for `move_id` by a `session_released` entry, and therefore still `moving`.
    fn sealed_session(folder: &Path, cwd: &Path, move_id: &str) -> PathBuf {
        std::fs::create_dir_all(folder).unwrap();
        let path = folder.join("2026-11-11T00-00-00-000Z_s2.jsonl");
        let entries = [
            json!({"type":"session","version":3,"id":"s2","timestamp":"2026-11-11T00:00:00.000Z","cwd":cwd.to_string_lossy()}),
            json!({"type":"message","id":"e1","parentId":null,"timestamp":"2026-11-11T00:00:01.000Z","message":{"role":"user","content":"hi","timestamp":1}}),
            json!({"type":"custom","customType":"session_released","id":"e2","parentId":"e1","timestamp":"2026-11-11T00:00:02.000Z","data":{"reason":"move","move_id":move_id,"session_id":"s2","target":"dev-b"}}),
        ];
        let mut text = String::new();
        for entry in entries {
            text.push_str(&entry.to_string());
            text.push('\n');
        }
        std::fs::write(&path, text).unwrap();
        path
    }

    /// Every file under `root` with its bytes, keyed by its path below `root` (senpi `filesUnder`).
    fn files_under(root: &Path) -> std::collections::BTreeMap<String, Vec<u8>> {
        fn walk(dir: &Path, prefix: &str, out: &mut std::collections::BTreeMap<String, Vec<u8>>) {
            let Ok(entries) = std::fs::read_dir(dir) else {
                return;
            };
            for entry in entries {
                let entry = entry.unwrap();
                let name = entry.file_name().to_string_lossy().into_owned();
                let full = entry.path();
                if full.is_dir() {
                    walk(&full, &format!("{prefix}{name}/"), out);
                } else {
                    out.insert(format!("{prefix}{name}"), std::fs::read(&full).unwrap());
                }
            }
        }
        let mut out = std::collections::BTreeMap::new();
        walk(root, "", &mut out);
        out
    }

    // senpi rpc-move-ownership.test.ts (senpi#6484 part 4): `ownership` answers whether a file is sealed for a move
    // and held by it, reads the file once and changes nothing.
    #[tokio::test]
    async fn ownership_answers_sealed_and_held_for_a_move_and_changes_nothing() {
        let temp = tempfile::tempdir().unwrap();
        let (agent_dir, repo) = (temp.path().join("agent"), temp.path().join("repo"));
        std::fs::create_dir_all(&repo).unwrap();
        let sealed_path = sealed_session(&temp.path().join("sealed"), &repo, "move-x");
        let writable_folder = temp.path().join("writable");
        std::fs::create_dir_all(&writable_folder).unwrap();
        let writable_path = writable_folder.join("2026-11-11T00-00-00-000Z_s3.jsonl");
        std::fs::write(
            &writable_path,
            format!(
                "{}\n",
                json!({"type":"session","version":3,"id":"s3","cwd":repo.to_string_lossy()})
            ),
        )
        .unwrap();
        let moves = agent_dir.join("session-moves");
        std::fs::create_dir_all(moves.join("outgoing").join("move-x")).unwrap();
        std::fs::write(
            moves.join("outgoing").join("move-x").join("manifest.json"),
            "{}",
        )
        .unwrap();
        let before = files_under(&moves);
        let sealed_before = std::fs::read(&sealed_path).unwrap();
        async fn ask(agent_dir: &Path, session_path: &Path, move_id: &str) -> Value {
            let command = json!({"id":format!("ask-{move_id}"),"op":"ownership","sessionPath":session_path.to_string_lossy(),"moveId":move_id});
            move_session(&agent_dir.to_string_lossy(), &[], &command).await
        }

        assert_eq!(
            ask(&agent_dir, &sealed_path, "move-x").await,
            json!({"id":"ask-move-x","type":"response","command":"move_session","success":true,"data":{"ownership":"moving","sealed_for_move":true,"held_this_move":true}})
        );
        assert_eq!(
            ask(&agent_dir, &writable_path, "move-x").await["data"],
            json!({"ownership":"writable","sealed_for_move":false,"held_this_move":false})
        );
        assert_eq!(
            ask(&agent_dir, &sealed_path, "move-y").await["data"],
            json!({"ownership":"moving","sealed_for_move":false,"held_this_move":false})
        );

        assert_eq!(files_under(&moves), before);
        assert_eq!(std::fs::read(&sealed_path).unwrap(), sealed_before);
    }

    // senpi rpc-move-ownership.test.ts (senpi#6484 part 4): a path with no session file is refused `not_a_session_file`,
    // never answered writable, and nothing is created.
    #[tokio::test]
    async fn ownership_refuses_a_missing_or_headerless_file_and_creates_nothing() {
        let temp = tempfile::tempdir().unwrap();
        let agent_dir = temp.path().join("agent");
        let folder = temp.path().join("sessions");
        std::fs::create_dir_all(&folder).unwrap();
        let missing = folder.join("no-such-session.jsonl");
        let headerless = folder.join("not-a-session.jsonl");
        std::fs::write(
            &headerless,
            format!(
                "{}\n",
                json!({"type":"custom","customType":"note","data":{}})
            ),
        )
        .unwrap();
        let transcript_names = || {
            let mut names: Vec<String> = std::fs::read_dir(&folder)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .filter(|name| name.ends_with(".jsonl"))
                .collect();
            names.sort();
            names
        };
        let before = transcript_names();
        let headerless_before = std::fs::read(&headerless).unwrap();

        for session_path in [&missing, &headerless] {
            let command = json!({"id":"ask","op":"ownership","sessionPath":session_path.to_string_lossy(),"moveId":"move-x"});
            let answer = move_session(&agent_dir.to_string_lossy(), &[], &command).await;
            assert_eq!(answer["success"], false, "{answer}");
            assert_eq!(answer["errorCode"], "not_a_session_file", "{answer}");
            assert!(
                !answer.to_string().contains("writable"),
                "never answered writable: {answer}"
            );
        }

        assert!(!missing.exists());
        assert_eq!(transcript_names(), before);
        assert_eq!(std::fs::read(&headerless).unwrap(), headerless_before);
        assert!(!agent_dir.exists(), "nothing is created");
    }

    #[test]
    fn validate_move_request_accepts_ownership_and_requires_its_file_and_move_id() {
        let ok = json!({"op":"ownership","sessionPath":"/s.jsonl","moveId":"m1"});
        assert!(validate_move_request(&ok).is_ok());
        for bad in [
            json!({"op":"ownership","moveId":"m1"}),
            json!({"op":"ownership","sessionPath":"","moveId":"m1"}),
            json!({"op":"ownership","sessionPath":"/s.jsonl"}),
            json!({"op":"ownership","sessionPath":"/s.jsonl","moveId":"bad id"}),
        ] {
            assert!(validate_move_request(&bad).is_err(), "{bad}");
        }
    }

    /// A session file at `folder/name` holding `entries`, one per line.
    fn session_file(folder: &Path, name: &str, entries: &[Value]) -> PathBuf {
        std::fs::create_dir_all(folder).unwrap();
        let path = folder.join(name);
        let text: String = entries.iter().map(|entry| format!("{entry}\n")).collect();
        std::fs::write(&path, text).unwrap();
        path
    }

    // senpi#6484: `sealed_for_move` and `held_this_move` part once the move settles. A file the move carried away is
    // `moved` and one taken back is `writable`: neither is sealed, both were held. A copy that inherited the release
    // under another session id was never held; a release with no `session_id` seals the file but is never counted as
    // held (`held_by_move` NATIVE-DIVERGENCE).
    #[tokio::test]
    async fn ownership_tells_a_sealed_file_from_one_the_move_held() {
        let temp = tempfile::tempdir().unwrap();
        let (agent_dir, repo) = (temp.path().join("agent"), temp.path().join("repo"));
        std::fs::create_dir_all(&repo).unwrap();
        let settled = |custom_type: &str| {
            let path = sealed_session(&temp.path().join(custom_type), &repo, "move-x");
            let entry = json!({"type":"custom","customType":custom_type,"id":"e3","parentId":"e2","timestamp":"2026-11-11T00:00:03.000Z","data":{"move_id":"move-x","session_id":"s2","target":"dev-b"}});
            let mut text = std::fs::read_to_string(&path).unwrap();
            text.push_str(&entry.to_string());
            text.push('\n');
            std::fs::write(&path, text).unwrap();
            path
        };
        let release = |session_id: Option<&str>| {
            let mut data = json!({"reason":"move","move_id":"move-x","target":"dev-b"});
            if let Some(session_id) = session_id {
                data["session_id"] = json!(session_id);
            }
            json!({"type":"custom","customType":"session_released","id":"e2","parentId":null,"timestamp":"2026-11-11T00:00:02.000Z","data":data})
        };
        let header =
            |id: &str| json!({"type":"session","version":3,"id":id,"cwd":repo.to_string_lossy()});
        let copy = session_file(
            &temp.path().join("copy"),
            "2026-11-11T00-00-00-000Z_s9.jsonl",
            &[header("s9"), release(Some("s2"))],
        );
        let unnamed = session_file(
            &temp.path().join("unnamed"),
            "2026-11-11T00-00-00-000Z_s2.jsonl",
            &[header("s2"), release(None)],
        );

        for (session_path, expected) in [
            (
                settled("session_moved"),
                json!({"ownership":"moved","sealed_for_move":false,"held_this_move":true}),
            ),
            (
                settled("session_reclaimed"),
                json!({"ownership":"writable","sealed_for_move":false,"held_this_move":true}),
            ),
            (
                copy,
                json!({"ownership":"writable","sealed_for_move":false,"held_this_move":false}),
            ),
            (
                unnamed,
                json!({"ownership":"moving","sealed_for_move":true,"held_this_move":false}),
            ),
        ] {
            let command = json!({"id":"ask","op":"ownership","sessionPath":session_path.to_string_lossy(),"moveId":"move-x"});
            let answer = move_session(&agent_dir.to_string_lossy(), &[], &command).await;
            assert_eq!(answer["success"], true, "{answer}");
            assert_eq!(answer["data"], expected, "{}", session_path.display());
        }
    }

    #[test]
    fn the_ownership_op_decodes_into_its_wire_command_and_needs_its_move_id() {
        use crate::session_move_wire::RpcMoveSessionCommand;
        let wire = json!({"op":"ownership","sessionPath":"/s.jsonl","moveId":"m1"});
        let command: RpcMoveSessionCommand = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(
            command,
            RpcMoveSessionCommand::Ownership {
                session_path: "/s.jsonl".into(),
                move_id: "m1".into(),
            }
        );
        assert_eq!(serde_json::to_value(&command).unwrap(), wire);
        let without_move = serde_json::from_value::<RpcMoveSessionCommand>(
            json!({"op":"ownership","sessionPath":"/s.jsonl"}),
        );
        assert!(without_move.is_err());
    }
}
