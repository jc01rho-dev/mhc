//! Move-session wire constants and typed command operations.
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const MOVE_SESSION_CAPABILITY: &str = "move_session";
pub const MOVE_SESSION_REVOKE_CAPABILITY: &str = "move_session_revoke";
pub const MOVE_SESSION_COPY_CAPABILITY: &str = "move_session_copy";
/// The host honours `release_session.expectSessionId` (senpi#6484); an engine without it ignores the field.
pub const RELEASE_SESSION_EXPECT_ID_CAPABILITY: &str = "release_session_expect_id";
/// `move_session { op: "ownership" }`: the sender's read-only question about a file and a move (senpi#6484).
/// Answers `{ ownership, sealed_for_move, held_this_move }` from one read of the session file: no lock, no write,
/// no record, and the bundle is never read.
pub const MOVE_SESSION_OWNERSHIP_CAPABILITY: &str = "move_session_ownership";
pub const MOVE_SESSION_EXPORT_INLINE_CAPABILITY: &str = "move_session_export_inline";
pub const MOVE_SESSION_IMPORT_FILES_CAPABILITY: &str = "move_session_import_files";
pub const MOVE_SESSION_IMPORT_SESSION_DIR_CAPABILITY: &str = "move_session_import_session_dir";
pub const MOVE_SESSION_IMPORT_OPEN_CAPABILITY: &str = "move_session_import_open";
pub const MOVE_INLINE_MAX_BYTES: usize = 1024 * 1024;
pub const MOVE_INLINE_MAX_FILES: usize = 1024;
pub const MOVE_SESSION_INLINE_MAX_BYTES_CAPABILITY: &str = "move_session_inline_max_bytes:1048576";
pub const MOVE_SESSION_IDENTITY_CAPABILITY: &str = "move_session_identity";
pub const MOVE_SESSION_PREPARE_REPOSITORY_CAPABILITY: &str = "move_session_prepare_repository";
/// Capability: op `prepare` takes `session` (and `sessionDir`) and refuses `move_target_occupied` when the landing file
/// is already taken, before the sender releases anything (senpi#6471). A host without it readies the move and ignores
/// both fields; its import still refuses.
pub const MOVE_SESSION_PREPARE_OCCUPIED_CAPABILITY: &str = "move_session_prepare_occupied";
pub const MOVE_SESSION_STATUS_LANDED_PATH_CAPABILITY: &str = "move_session_status_landed_path";
pub const MOVE_SESSION_STATUS_LANDING_CAPABILITY: &str = "move_session_status_landing";

pub const RPC_ERROR_INVALID_MOVE_REQUEST: &str = "invalid_move_request";
pub const RPC_ERROR_SESSION_OPEN_HERE: &str = "session_open_here";

/// `session_open_here`'s `errorData` beside `detail` (senpi#8900): how many attachments hold the session open, the
/// asking client's own (`self`) apart from anyone else's (`other`). A caller whose own hold is the only one can
/// release it; any `other` is a session someone may be using, which a caller must never close.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RpcMoveOpenHereData {
    pub holders: RpcMoveOpenHereHolders,
    /// The hosted session's id, which `release_attachment` takes: the caller names its file, so it learns nothing new.
    pub session_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RpcMoveOpenHereHolders {
    #[serde(rename = "self")]
    pub self_count: u64,
    pub other: u64,
}
pub const RPC_ERROR_MOVE_NOT_RELEASED: &str = "move_not_released";
/// `ownership` of a path with no session file (missing, or no session header): never read as a writable session.
pub const RPC_ERROR_NOT_A_SESSION_FILE: &str = "not_a_session_file";
pub const RPC_ERROR_MOVE_FAILED: &str = "move_failed";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RpcRepositoryIdentity {
    pub root_commits: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub origin_url: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RpcMoveInlineFile {
    pub path: String,
    pub sha256: String,
    pub base64: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RpcMoveStatusLanding {
    pub cwd: String,
    pub session_file_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_dir: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RpcMovePrepareSession {
    pub id: String,
    pub file_name: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", rename_all_fields = "camelCase")]
pub enum RpcMoveSessionCommand {
    Prepare {
        move_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cwd: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        repository: Option<RpcRepositoryIdentity>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session: Option<RpcMovePrepareSession>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_dir: Option<String>,
    },
    Identity {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_path: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cwd: Option<String>,
    },
    Cancel {
        move_id: String,
    },
    Status {
        move_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_path: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        landing: Option<RpcMoveStatusLanding>,
    },
    Export {
        session_path: String,
        move_id: String,
        target: String,
        #[serde(default)]
        dropped_user_messages: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        inline: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        inline_max_bytes: Option<usize>,
    },
    Import {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        bundle_dir: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        files: Option<Vec<RpcMoveInlineFile>>,
        cwd: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        from: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_dir: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        open: Option<Value>,
    },
    Finish {
        session_path: String,
        move_id: String,
        answer: Value,
    },
    Revoke {
        session_path: String,
        move_id: String,
    },
    Ownership {
        session_path: String,
        move_id: String,
    },
}
