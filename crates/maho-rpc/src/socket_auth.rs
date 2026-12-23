//! Strict POSIX key records and mutual host authentication (`socket-auth.ts`).
use serde_json::Value;
use sha2::{Digest, Sha256};
#[cfg(unix)]
use std::{
    fs::{self, OpenOptions},
    io::Read,
    path::Path,
};
#[derive(Debug, thiserror::Error)]
#[error("{code}:{location}: {detail}")]
pub struct RpcIdentityError {
    pub code: &'static str,
    pub location: String,
    pub detail: String,
    /// Set on `host_overloaded` (senpi#7055): when a new connection may succeed.
    pub retry_after_ms: Option<u64>,
}
fn error(code: &'static str, location: &str, detail: impl Into<String>) -> RpcIdentityError {
    RpcIdentityError {
        code,
        location: location.into(),
        detail: detail.into(),
        retry_after_ms: None,
    }
}
/// A supervisor refuses a public challenge its engine has not answered within the budget (senpi#7055), with
/// `errorData.retry_after_ms`, instead of letting the client's own handshake deadline expire in silence.
pub const RPC_HOST_OVERLOADED: &str = "host_overloaded";
/// A host refuses the challenge because its internal hop was busy before admission (omo 956dd7cd51, senpi#16235),
/// with the delay it named in `errorData.retry_after_ms`.
pub const RPC_HOST_BUSY: &str = "host_busy";

/// The refusals a host answers the challenge with before admitting the connection (senpi-task `host-refusal.ts`
/// `PRE_ADMISSION_REFUSALS`): the auth filter's `auth_required`, a supervisor's `host_overloaded`, a busy internal
/// hop's `host_busy`, or a draining host's `host_unavailable`. Any other `success: false` (an older host's
/// `unknown_command`) is not one and keeps the unchallenged-host path.
pub fn pre_admission_refusal(reply: &Value) -> Option<&'static str> {
    if reply.get("success").and_then(Value::as_bool) != Some(false) {
        return None;
    }
    let code = reply
        .get("errorCode")
        .and_then(Value::as_str)
        .or_else(|| reply.get("error").and_then(Value::as_str))?;
    let code = if code.starts_with("host_unavailable:") {
        RPC_HOST_UNAVAILABLE
    } else {
        code
    };
    match code {
        "auth_required" => Some("auth_required"),
        RPC_HOST_OVERLOADED => Some(RPC_HOST_OVERLOADED),
        RPC_HOST_BUSY => Some(RPC_HOST_BUSY),
        RPC_HOST_UNAVAILABLE => Some(RPC_HOST_UNAVAILABLE),
        _ => None,
    }
}

/// Host admission refuses the handshake of a draining or unserved host (senpi#7388, omo#16510).
pub const RPC_HOST_UNAVAILABLE: &str = "host_unavailable";

/// A pre-admission refusal: the filter's `auth_required`/`auth_failed`, or the supervisor's
/// `host_overloaded` (senpi `authRefusal`).
pub fn auth_refusal(
    request: Option<&serde_json::Map<String, Value>>,
    code: &str,
    retry_after_ms: Option<u64>,
) -> Value {
    let mut response = serde_json::Map::new();
    if let Some(id) = request.and_then(|request| request.get("id")) {
        response.insert("id".into(), id.clone());
    }
    response.insert("type".into(), "response".into());
    response.insert(
        "command".into(),
        request
            .and_then(|request| request.get("command"))
            .cloned()
            .unwrap_or_else(|| "parse".into()),
    );
    response.insert("success".into(), false.into());
    response.insert("error".into(), code.into());
    response.insert("errorCode".into(), code.into());
    if let Some(retry_after_ms) = retry_after_ms {
        response.insert(
            "errorData".into(),
            serde_json::json!({"retry_after_ms": retry_after_ms}),
        );
    }
    Value::Object(response)
}

/// The `host_overloaded` refusal (senpi#7055): the supervisor's challenge budget ran out, with the retry-after
/// named in `errorData.retry_after_ms`.
pub fn host_overloaded_error(endpoint: &str, retry_after_ms: Option<u64>) -> RpcIdentityError {
    RpcIdentityError {
        code: RPC_HOST_OVERLOADED,
        location: endpoint.into(),
        detail: format!(
            "the host did not answer the challenge within its budget; retry after {} ms",
            retry_after_ms.unwrap_or(0)
        ),
        retry_after_ms,
    }
}

/// A host that refused the challenge before admission (omo 956dd7cd51, senpi `RpcHostRefusalError`): a busy
/// internal hop (`host_busy`) or an unavailable one keeps the `retry_after_ms` it named instead of being read as an
/// identity failure, and is never an identity claim.
pub fn host_refusal_error(
    code: &'static str,
    endpoint: &str,
    retry_after_ms: Option<u64>,
) -> RpcIdentityError {
    RpcIdentityError {
        code,
        location: endpoint.into(),
        detail: format!(
            "the host refused the connection before authenticating it ({code}); retry after {} ms",
            retry_after_ms.unwrap_or(0)
        ),
        retry_after_ms,
    }
}

/// The `retry_after_ms` a refusal names (senpi `retryAfter(errorData)`): finite and non-negative, or absent.
pub fn retry_after_ms(error_data: &Value) -> Option<u64> {
    let value = error_data.get("retry_after_ms")?;
    let number = value.as_u64()?;
    Some(number)
}

pub fn auth_required_error(endpoint: &str) -> RpcIdentityError {
    error(
        "auth_required",
        endpoint,
        "the host requires authentication; set SENPI_RPC_KEY_ROOT to the host's agent dir",
    )
}

/// The `host_unavailable` handshake refusal (senpi#7388, omo#16510): the host admission refused the
/// connection before proving an identity.
pub fn host_unavailable_error(endpoint: &str, detail: impl Into<String>) -> RpcIdentityError {
    let detail = detail.into();
    let trimmed = detail
        .strip_prefix("host_unavailable:")
        .map(str::trim)
        .unwrap_or(detail.as_str());
    error(
        RPC_HOST_UNAVAILABLE,
        endpoint,
        if trimmed.is_empty() || trimmed == RPC_HOST_UNAVAILABLE {
            "the host is unavailable"
        } else {
            trimmed
        },
    )
}
fn hex32(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}
#[cfg(unix)]
fn check_directory(path: &Path, exact: Option<u32>) -> Result<(), RpcIdentityError> {
    use std::os::unix::fs::MetadataExt;
    let fail = |detail: String| error("unsafe_key_record", &path.display().to_string(), detail);
    let metadata = fs::symlink_metadata(path).map_err(|e| fail(e.to_string()))?;
    let uid = rustix::process::getuid().as_raw();
    if !metadata.is_dir() || metadata.file_type().is_symlink() || metadata.uid() != uid {
        return Err(fail("not a real directory owned by this user".into()));
    }
    let mode = metadata.mode() & 0o7777;
    if exact.map_or(mode & 0o022 != 0, |exact| mode != exact) {
        return Err(fail(format!("unsafe mode {mode:o}")));
    }
    Ok(())
}
#[cfg(unix)]
pub fn read_key(root: &Path, launch: &str) -> Result<Option<Vec<u8>>, RpcIdentityError> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let path = root.join("rpc/keys").join(launch);
    for (directory, mode) in [
        (root.to_path_buf(), None),
        (root.join("rpc"), None),
        (root.join("rpc/keys"), Some(0o700)),
    ] {
        match fs::symlink_metadata(&directory) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            _ => check_directory(&directory, mode)?,
        }
    }
    let fail = |detail: String| error("unsafe_key_record", &path.display().to_string(), detail);
    let mut file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&path)
    {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(fail(e.to_string())),
    };
    let metadata = file.metadata().map_err(|e| fail(e.to_string()))?;
    if !metadata.is_file()
        || metadata.uid() != rustix::process::getuid().as_raw()
        || metadata.mode() & 0o7777 != 0o600
    {
        return Err(fail("not a 0600 regular file owned by this user".into()));
    }
    let mut text = String::new();
    file.read_to_string(&mut text)
        .map_err(|e| fail(e.to_string()))?;
    let row: Value = serde_json::from_str(&text).map_err(|e| fail(e.to_string()))?;
    let key = row["key"]
        .as_str()
        .filter(|key| hex32(key))
        .ok_or_else(|| fail("invalid key".into()))?;
    if row["version"] != 1 || row["launch_id"] != launch {
        return Err(fail("invalid version or launch".into()));
    }
    Ok(Some(hex::decode(key).map_err(|e| fail(e.to_string()))?))
}
pub fn proof(key: &[u8], label: &str, launch: &str, first: &str, second: &str) -> Vec<u8> {
    let mut block = [0u8; 64];
    if key.len() > 64 {
        block[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let inner = block.map(|byte| byte ^ 0x36);
    let outer = block.map(|byte| byte ^ 0x5c);
    let mut hash = Sha256::new();
    hash.update(inner);
    hash.update(format!("{label}\n{launch}\n{first}\n{second}"));
    let digest = hash.finalize();
    let mut hash = Sha256::new();
    hash.update(outer);
    hash.update(digest);
    hash.finalize().to_vec()
}
pub fn verify_server(
    key: &[u8],
    auth: &Value,
    nonce: &str,
    endpoint: &str,
) -> Result<(), RpcIdentityError> {
    let launch = auth["launch_id"]
        .as_str()
        .ok_or_else(|| error("host_identity_unproven", endpoint, "missing launch"))?;
    let server = auth["server_nonce"]
        .as_str()
        .filter(|v| hex32(v))
        .ok_or_else(|| error("host_identity_unproven", endpoint, "invalid nonce"))?;
    let expected = proof(key, "senpi-rpc-server", launch, nonce, server);
    let actual = auth["server_proof"]
        .as_str()
        .and_then(|v| hex::decode(v).ok())
        .unwrap_or_default();
    use subtle::ConstantTimeEq;
    if !bool::from(expected.as_slice().ct_eq(actual.as_slice())) {
        return Err(error(
            "host_identity_unproven",
            endpoint,
            "wrong server proof",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn server_proof_binds_both_nonces_and_launch() {
        let key = [7u8; 32];
        let launch = "38e99a77-09e9-49d8-80a0-3eae08288cb4";
        let nonce = "a".repeat(64);
        let server = "b".repeat(64);
        let auth = serde_json::json!({"launch_id":launch,"server_nonce":server,"server_proof":hex::encode(proof(&key,"senpi-rpc-server",launch,&nonce,&server))});
        assert!(verify_server(&key, &auth, &nonce, "endpoint").is_ok());
        assert!(verify_server(&key, &auth, &"c".repeat(64), "endpoint").is_err());
    }
    #[test]
    fn pre_admission_refusal_reads_the_codes_and_keeps_the_retry_delay() {
        let busy = serde_json::json!({"success":false,"error":"host_busy: internal connection busy","errorCode":"host_busy","errorData":{"reason":"internal_connection_busy","retry_after_ms":250}});
        assert_eq!(pre_admission_refusal(&busy), Some(RPC_HOST_BUSY));
        let refused =
            host_refusal_error(RPC_HOST_BUSY, "/h.sock", retry_after_ms(&busy["errorData"]));
        assert_eq!(refused.code, "host_busy");
        assert_eq!(refused.retry_after_ms, Some(250));
        assert_eq!(
            pre_admission_refusal(&serde_json::json!({"success":false,"error":"host_unavailable"})),
            Some("host_unavailable")
        );
        assert_eq!(
            pre_admission_refusal(
                &serde_json::json!({"success":false,"errorCode":"host_overloaded"})
            ),
            Some(RPC_HOST_OVERLOADED)
        );
        assert_eq!(
            pre_admission_refusal(
                &serde_json::json!({"success":false,"errorCode":"auth_required"})
            ),
            Some("auth_required")
        );
        // An older host answering `unknown_command` is not a pre-admission refusal.
        assert_eq!(
            pre_admission_refusal(
                &serde_json::json!({"success":false,"errorCode":"unknown_command"})
            ),
            None
        );
        assert_eq!(
            pre_admission_refusal(&serde_json::json!({"success":true})),
            None
        );
    }
    #[cfg(unix)]
    #[test]
    fn unsafe_key_directory_is_refused() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("rpc/keys")).unwrap();
        std::fs::set_permissions(
            dir.path().join("rpc/keys"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        assert_eq!(
            read_key(dir.path(), "launch").unwrap_err().code,
            "unsafe_key_record"
        );
    }
}
